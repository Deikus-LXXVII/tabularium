use crate::config::{self, SAFETY_SWEEP_SEC};
use crate::logrotate;
use crate::mirror::{self, RunError, RunOptions};
use crate::pyjson;
use anyhow::Result;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

pub struct WatchTarget {
    pub path: PathBuf,
    pub recursive: bool,
    pub name_prefix: Option<String>,
}

pub fn watch_targets(options: &RunOptions) -> Vec<WatchTarget> {
    let mut targets: Vec<WatchTarget> = options
        .file_sources
        .iter()
        .map(|source| WatchTarget {
            path: source.root.clone(),
            recursive: source.prune.iter().all(|p| p != "*"),
            name_prefix: None,
        })
        .collect();
    for source in &options.db_sources {
        if let (Some(parent), Some(name)) = (source.path.parent(), source.path.file_name()) {
            targets.push(WatchTarget {
                path: parent.to_path_buf(),
                recursive: false,
                name_prefix: Some(name.to_string_lossy().to_string()),
            });
        }
    }
    targets
}

fn is_sqlite_shared_memory(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name.to_string_lossy().ends_with("-shm"))
}

pub fn is_relevant(path: &Path, root: &Path, targets: &[WatchTarget]) -> bool {
    if path.starts_with(root) {
        return false;
    }
    targets.iter().any(|target| {
        if !path.starts_with(&target.path) {
            return false;
        }
        match &target.name_prefix {
            Some(prefix) => {
                path.parent() == Some(target.path.as_path())
                    && path.file_name().is_some_and(|n| n.to_string_lossy().starts_with(prefix.as_str()))
            }
            None => target.recursive || path.parent() == Some(target.path.as_path()),
        }
    })
}

const PASS_EVENTS_QUIET: Duration = Duration::from_millis(250);
const PASS_EVENTS_MAX_WAIT: Duration = Duration::from_secs(2);

fn pending_after_pass(rx: &Receiver<Vec<PathBuf>>, root: &Path, targets: &[WatchTarget], quiet: Duration, max_wait: Duration) -> Option<Instant> {
    let pass_end = Instant::now();
    let give_up = pass_end + max_wait;
    while let Some(left) = give_up.checked_duration_since(Instant::now()).filter(|left| !left.is_zero()) {
        let Ok(paths) = rx.recv_timeout(quiet.min(left)) else { break };
        if paths.iter().any(|p| !is_sqlite_shared_memory(p) && is_relevant(p, root, targets)) {
            return Some(pass_end);
        }
    }
    None
}

fn run_once(root: &Path, options: &RunOptions, reason: &str) {
    logrotate::rotate_default();
    let started = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    match mirror::run(root, options) {
        Ok(stats) => println!("{started} watch[{reason}] {}", pyjson::compact(&stats)),
        Err(RunError::Busy) => eprintln!("{started} watch[{reason}] another run is in progress; will retry"),
        Err(err) => eprintln!("{started} watch[{reason}] {err}"),
    }
}

fn attach(watcher: &mut RecommendedWatcher, targets: &[WatchTarget], attached: &mut HashSet<PathBuf>) {
    let mut seen = HashSet::new();
    for target in targets {
        if attached.contains(&target.path) || !target.path.is_dir() || !seen.insert(target.path.clone()) {
            continue;
        }
        let mode = if target.recursive { RecursiveMode::Recursive } else { RecursiveMode::NonRecursive };
        let recursive_twin = targets.iter().any(|t| t.path == target.path && t.recursive);
        let mode = if recursive_twin { RecursiveMode::Recursive } else { mode };
        match watcher.watch(&target.path, mode) {
            Ok(()) => {
                attached.insert(target.path.clone());
            }
            Err(err) => eprintln!("watch {}: {err}", target.path.display()),
        }
    }
}

pub fn watch(root: &Path, options: RunOptions) -> Result<()> {
    let debounce = Duration::from_secs(config::debounce_sec());
    let sweep = Duration::from_secs(SAFETY_SWEEP_SEC);
    let targets = watch_targets(&options);
    let (tx, rx) = mpsc::channel::<Vec<PathBuf>>();
    let mut watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
        if let Ok(event) = result {
            if !matches!(event.kind, EventKind::Access(_)) {
                let _ = tx.send(event.paths);
            }
        }
    })?;
    let mut attached = HashSet::new();
    attach(&mut watcher, &targets, &mut attached);
    eprintln!(
        "tabularium watch: {} paths, debounce {}s, safety sweep {}h",
        attached.len(),
        debounce.as_secs(),
        sweep.as_secs() / 3600
    );
    run_once(root, &options, "start");
    let mut pending = pending_after_pass(&rx, root, &targets, PASS_EVENTS_QUIET, PASS_EVENTS_MAX_WAIT);
    let mut last_run = Instant::now();
    loop {
        let deadline = match pending {
            Some(first) => first + debounce,
            None => last_run + sweep,
        };
        let wait = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(paths) => {
                if pending.is_none() && paths.iter().any(|p| is_relevant(p, root, &targets)) {
                    pending = Some(Instant::now());
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                let reason = if pending.is_some() { "change" } else { "sweep" };
                run_once(root, &options, reason);
                attach(&mut watcher, &targets, &mut attached);
                pending = pending_after_pass(&rx, root, &targets, PASS_EVENTS_QUIET, PASS_EVENTS_MAX_WAIT);
                last_run = Instant::now();
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relevance_filters_data_root_and_db_siblings() {
        let targets = vec![
            WatchTarget { path: PathBuf::from("/src/sessions"), recursive: true, name_prefix: None },
            WatchTarget { path: PathBuf::from("/src/db"), recursive: false, name_prefix: Some("state.sqlite".into()) },
        ];
        let root = Path::new("/src/sessions/archive");
        assert!(is_relevant(Path::new("/src/sessions/a/b.jsonl"), Path::new("/data"), &targets));
        assert!(!is_relevant(Path::new("/src/sessions/archive/x"), root, &targets));
        assert!(is_relevant(Path::new("/src/db/state.sqlite-wal"), Path::new("/data"), &targets));
        assert!(!is_relevant(Path::new("/src/db/other.sqlite"), Path::new("/data"), &targets));
        assert!(is_relevant(Path::new("/src/db/state.sqlite-shm"), Path::new("/data"), &targets));
    }

    fn db_targets() -> Vec<WatchTarget> {
        vec![
            WatchTarget { path: PathBuf::from("/src/sessions"), recursive: true, name_prefix: None },
            WatchTarget { path: PathBuf::from("/src/db"), recursive: false, name_prefix: Some("state.sqlite".into()) },
        ]
    }

    fn queued(paths: &[&str]) -> (mpsc::Sender<Vec<PathBuf>>, Receiver<Vec<PathBuf>>) {
        let (tx, rx) = mpsc::channel();
        for path in paths {
            tx.send(vec![PathBuf::from(path)]).unwrap();
        }
        (tx, rx)
    }

    fn settle(rx: &Receiver<Vec<PathBuf>>, quiet: Duration, max_wait: Duration) -> Option<Instant> {
        pending_after_pass(rx, Path::new("/data"), &db_targets(), quiet, max_wait)
    }

    #[test]
    fn changes_made_during_a_pass_schedule_the_next_pass() {
        let (_tx, rx) = queued(&["/data/catalog.sqlite", "/src/sessions/a/b.jsonl", "/data/index.sqlite"]);
        let started = Instant::now();
        assert!(settle(&rx, Duration::from_secs(5), Duration::from_secs(5)).is_some_and(|at| at >= started));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_pass_waits_for_quiet_before_deciding_nothing_changed() {
        let quiet = Duration::from_millis(50);
        let (_tx, rx) = queued(&["/data/catalog.sqlite", "/src/db/state.sqlite-shm", "/src/sessions/a/cache.db-shm"]);
        let started = Instant::now();
        assert_eq!(settle(&rx, quiet, Duration::from_secs(5)), None);
        assert!(started.elapsed() >= quiet);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_write_ahead_log_change_during_a_pass_still_counts() {
        let (_tx, rx) = queued(&["/src/db/state.sqlite-shm", "/src/db/state.sqlite-wal"]);
        assert!(settle(&rx, Duration::from_millis(50), Duration::from_secs(5)).is_some());
    }

    #[test]
    fn the_settle_cap_holds_while_events_keep_arriving() {
        let (_tx, rx) = queued(&["/src/db/state.sqlite-shm", "/src/db/state.sqlite-shm", "/src/db/state.sqlite-wal"]);
        assert_eq!(settle(&rx, Duration::from_secs(5), Duration::ZERO), None);
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn a_quiet_wait_never_runs_past_the_cap() {
        let (_tx, rx) = queued(&["/src/db/state.sqlite-shm"]);
        let started = Instant::now();
        assert_eq!(settle(&rx, Duration::from_secs(5), Duration::from_millis(50)), None);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
