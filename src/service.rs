use crate::cloud::which;
use crate::config::{self, home};
use anyhow::{bail, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScheduleMode {
    Watch,
    Interval,
}

pub struct ServiceSpec {
    pub label: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub log_path: PathBuf,
    pub mode: ScheduleMode,
    pub interval: u64,
    pub run_at_load: bool,
    pub low_priority: bool,
}

pub fn plist_path(label: &str) -> PathBuf {
    home().join("Library/LaunchAgents").join(format!("{label}.plist"))
}

pub fn resolve_cli_argv(subcommand: &[&str]) -> Vec<String> {
    let exe = which("tabularium")
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("tabularium"));
    std::iter::once(exe.to_string_lossy().to_string()).chain(subcommand.iter().map(|s| s.to_string())).collect()
}

fn xml_escape(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

pub fn render_plist(spec: &ServiceSpec) -> String {
    let mut body = String::new();
    let key = |body: &mut String, name: &str| body.push_str(&format!("\t<key>{}</key>\n", xml_escape(name)));
    let string = |body: &mut String, value: &str| body.push_str(&format!("\t<string>{}</string>\n", xml_escape(value)));
    let boolean = |body: &mut String, value: bool| body.push_str(if value { "\t<true/>\n" } else { "\t<false/>\n" });
    key(&mut body, "EnvironmentVariables");
    body.push_str("\t<dict>\n");
    for (name, value) in &spec.env {
        body.push_str(&format!("\t\t<key>{}</key>\n\t\t<string>{}</string>\n", xml_escape(name), xml_escape(value)));
    }
    body.push_str("\t</dict>\n");
    if spec.mode == ScheduleMode::Watch {
        key(&mut body, "KeepAlive");
        body.push_str("\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t</dict>\n");
    }
    key(&mut body, "Label");
    string(&mut body, &spec.label);
    if spec.low_priority {
        key(&mut body, "LowPriorityIO");
        boolean(&mut body, true);
    }
    key(&mut body, "Nice");
    body.push_str("\t<integer>15</integer>\n");
    if spec.low_priority {
        key(&mut body, "ProcessType");
        string(&mut body, "Background");
    }
    key(&mut body, "ProgramArguments");
    body.push_str("\t<array>\n");
    for arg in &spec.argv {
        body.push_str(&format!("\t\t<string>{}</string>\n", xml_escape(arg)));
    }
    body.push_str("\t</array>\n");
    key(&mut body, "RunAtLoad");
    boolean(&mut body, spec.run_at_load);
    key(&mut body, "StandardErrorPath");
    string(&mut body, &spec.log_path.to_string_lossy());
    key(&mut body, "StandardOutPath");
    string(&mut body, &spec.log_path.to_string_lossy());
    if spec.mode == ScheduleMode::Interval {
        key(&mut body, "StartInterval");
        body.push_str(&format!("\t<integer>{}</integer>\n", spec.interval));
    }
    if spec.mode == ScheduleMode::Watch {
        key(&mut body, "ThrottleInterval");
        body.push_str("\t<integer>60</integer>\n");
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n{body}</dict>\n</plist>\n"
    )
}

fn systemd_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$")
}

fn systemd_exec(argv: &[String]) -> String {
    argv.iter().map(|arg| format!("\"{}\"", systemd_escape(arg))).collect::<Vec<_>>().join(" ")
}

pub fn render_systemd_service(description: &str, spec: &ServiceSpec) -> String {
    let env_lines: String = spec
        .env
        .iter()
        .filter(|(name, _)| name != "PATH")
        .map(|(name, value)| format!("Environment=\"{name}={}\"\n", systemd_escape(value)))
        .collect();
    let service_type = match spec.mode {
        ScheduleMode::Watch => "simple",
        ScheduleMode::Interval => "oneshot",
    };
    let restart = if spec.mode == ScheduleMode::Watch { "Restart=on-failure\nRestartSec=60\n" } else { "" };
    let install = if spec.mode == ScheduleMode::Watch { "\n[Install]\nWantedBy=default.target\n" } else { "" };
    format!(
        "[Unit]\nDescription={description}\n\n[Service]\nType={service_type}\n{env_lines}ExecStart={}\n{restart}Nice=15\nIOSchedulingClass=best-effort\nIOSchedulingPriority=7\n{install}",
        systemd_exec(&spec.argv)
    )
}

pub fn render_systemd_timer(description: &str, boot_delay: &str, interval: u64) -> String {
    format!(
        "[Unit]\nDescription={description}\n\n[Timer]\nOnBootSec={boot_delay}\nOnUnitActiveSec={interval}s\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n"
    )
}

pub fn archive_spec(root: &Path, remote: &str, thin_mode: bool, interval: u64, mode: ScheduleMode) -> ServiceSpec {
    let mut env = vec![
        ("PATH".to_string(), "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin".to_string()),
        ("TABULARIUM_DATA_DIR".to_string(), root.to_string_lossy().to_string()),
    ];
    if !remote.is_empty() {
        env.push(("TABULARIUM_REMOTE".to_string(), remote.to_string()));
    }
    if thin_mode {
        env.push(("TABULARIUM_THIN_MODE".to_string(), "1".to_string()));
    }
    let subcommand = match mode {
        ScheduleMode::Watch => "watch",
        ScheduleMode::Interval => "run",
    };
    ServiceSpec {
        label: config::launchd_label(),
        argv: resolve_cli_argv(&[subcommand]),
        env,
        log_path: home().join("Library/Logs/tabularium.log"),
        mode,
        interval: interval.max(60),
        run_at_load: true,
        low_priority: true,
    }
}

fn run_quiet(program: &str, args: &[&str]) {
    let _ = Command::new(program).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

fn run_checked(program: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(program).args(args).status()?;
    if !status.success() {
        bail!("{program} {} failed", args.join(" "));
    }
    Ok(())
}

fn uid() -> u32 {
    unsafe { libc::getuid() }
}

fn bootstrap_launchd(label: &str, plist: &str) -> Result<PathBuf> {
    let path = plist_path(label);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, plist)?;
    let domain = format!("gui/{}", uid());
    run_quiet("launchctl", &["bootout", &format!("{domain}/{label}")]);
    run_checked("launchctl", &["bootstrap", &domain, &path.to_string_lossy()])?;
    Ok(path)
}

fn systemd_dir() -> PathBuf {
    home().join(".config/systemd/user")
}

pub fn install_service(root: &Path, remote: &str, thin_mode: bool, interval: u64, mode: ScheduleMode) -> Result<PathBuf> {
    let spec = archive_spec(root, remote, thin_mode, interval, mode);
    if cfg!(target_os = "macos") {
        return bootstrap_launchd(&spec.label, &render_plist(&spec));
    }
    let unit_dir = systemd_dir();
    fs::create_dir_all(&unit_dir)?;
    let service_path = unit_dir.join("tabularium-archive.service");
    let timer_path = unit_dir.join("tabularium-archive.timer");
    fs::write(&service_path, render_systemd_service("Tabularium Session Archive", &spec))?;
    run_quiet("systemctl", &["--user", "daemon-reload"]);
    match mode {
        ScheduleMode::Watch => {
            run_quiet("systemctl", &["--user", "disable", "--now", "tabularium-archive.timer"]);
            let _ = fs::remove_file(&timer_path);
            run_checked("systemctl", &["--user", "enable", "--now", "tabularium-archive.service"])?;
            Ok(service_path)
        }
        ScheduleMode::Interval => {
            fs::write(&timer_path, render_systemd_timer("Run Tabularium Archive Periodically", "1min", spec.interval))?;
            run_quiet("systemctl", &["--user", "daemon-reload"]);
            run_checked("systemctl", &["--user", "enable", "--now", "tabularium-archive.timer"])?;
            Ok(timer_path)
        }
    }
}

pub fn uninstall_service() -> Result<()> {
    let label = config::launchd_label();
    if cfg!(target_os = "macos") {
        run_quiet("launchctl", &["bootout", &format!("gui/{}/{label}", uid())]);
        let _ = fs::remove_file(plist_path(&label));
        return Ok(());
    }
    run_quiet("systemctl", &["--user", "disable", "--now", "tabularium-archive.timer"]);
    run_quiet("systemctl", &["--user", "disable", "--now", "tabularium-archive.service"]);
    let _ = fs::remove_file(systemd_dir().join("tabularium-archive.timer"));
    let _ = fs::remove_file(systemd_dir().join("tabularium-archive.service"));
    run_quiet("systemctl", &["--user", "daemon-reload"]);
    Ok(())
}

pub fn install_auto_update(interval_hours: u64) -> Result<PathBuf> {
    let interval = (interval_hours * 3600).max(3600);
    let spec = ServiceSpec {
        label: config::update_label(),
        argv: resolve_cli_argv(&["update", "--yes"]),
        env: vec![("PATH".to_string(), "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin".to_string())],
        log_path: home().join("Library/Logs/tabularium-update.log"),
        mode: ScheduleMode::Interval,
        interval,
        run_at_load: false,
        low_priority: false,
    };
    if cfg!(target_os = "macos") {
        return bootstrap_launchd(&spec.label, &render_plist(&spec));
    }
    let unit_dir = systemd_dir();
    fs::create_dir_all(&unit_dir)?;
    let timer_path = unit_dir.join("tabularium-update.timer");
    fs::write(unit_dir.join("tabularium-update.service"), render_systemd_service("Tabularium Auto-Update", &spec))?;
    fs::write(&timer_path, render_systemd_timer("Run Tabularium Auto-Update Daily", "15min", interval))?;
    run_quiet("systemctl", &["--user", "daemon-reload"]);
    run_checked("systemctl", &["--user", "enable", "--now", "tabularium-update.timer"])?;
    Ok(timer_path)
}

pub fn uninstall_auto_update() -> Result<()> {
    let label = config::update_label();
    if cfg!(target_os = "macos") {
        run_quiet("launchctl", &["bootout", &format!("gui/{}/{label}", uid())]);
        let _ = fs::remove_file(plist_path(&label));
        return Ok(());
    }
    run_quiet("systemctl", &["--user", "disable", "--now", "tabularium-update.timer"]);
    let _ = fs::remove_file(systemd_dir().join("tabularium-update.timer"));
    let _ = fs::remove_file(systemd_dir().join("tabularium-update.service"));
    run_quiet("systemctl", &["--user", "daemon-reload"]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_plist_runs_in_background_with_low_priority_io() {
        let spec = archive_spec(Path::new("/data"), "remote:x", true, 600, ScheduleMode::Watch);
        let plist = render_plist(&spec);
        assert!(plist.contains("<string>watch</string>"));
        assert!(plist.contains("<key>ProcessType</key>\n\t<string>Background</string>"));
        assert!(plist.contains("<key>LowPriorityIO</key>\n\t<true/>"));
        assert!(plist.contains("<key>Nice</key>\n\t<integer>15</integer>"));
        assert!(plist.contains("<key>KeepAlive</key>"));
        assert!(!plist.contains("StartInterval"));
        let unit = render_systemd_service("Archive", &spec);
        assert!(unit.contains("Type=simple"));
        assert!(unit.contains("IOSchedulingClass=best-effort\nIOSchedulingPriority=7"));
    }

    #[test]
    fn interval_plist_keeps_start_interval() {
        let spec = archive_spec(Path::new("/data"), "", false, 900, ScheduleMode::Interval);
        let plist = render_plist(&spec);
        assert!(plist.contains("<key>StartInterval</key>\n\t<integer>900</integer>"));
        assert!(plist.contains("<string>run</string>"));
    }
}
