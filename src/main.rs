use anyhow::{anyhow, bail, Result};
use clap::{Args, Parser, Subcommand};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tabularium::config::{self, PACK_AFTER, VERSION};
use tabularium::mirror::{RunError, RunOptions};
use tabularium::pyjson::{self, Style};
use tabularium::service::ScheduleMode;
use tabularium::{catalog, client, cloud, doctor, lock, logrotate, mcp, mirror, query, redact, service, storage, updater, watch};

#[derive(Parser)]
#[command(name = "tabularium", version = VERSION, about = "Secret-scrubbed session archive, hybrid memory server, and MCP client")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Clone)]
struct UrlArg {
    #[arg(long, default_value_t = config::default_memory_url())]
    url: String,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "initialize data directory, optional token, and print MCP config")]
    Init {
        #[command(flatten)]
        url: UrlArg,
        #[arg(long)]
        with_token: bool,
    },
    #[command(about = "run JSON health and dependency diagnostics")]
    Doctor {
        #[command(flatten)]
        url: UrlArg,
    },
    #[command(name = "setup-mcp", about = "print ready-to-paste MCP server config for coding agents")]
    SetupMcp {
        #[arg(long, value_parser = ["generic", "claude", "codex"], default_value = "generic")]
        client: String,
        #[command(flatten)]
        url: UrlArg,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "run incremental secret-scrubbed archive and catalog update")]
    Run {
        #[arg(long)]
        no_index: bool,
        #[arg(long)]
        no_redact: bool,
    },
    #[command(about = "event-driven archiver: debounced file-system events plus a 6-hour safety sweep")]
    Watch {
        #[arg(long)]
        no_index: bool,
    },
    #[command(about = "show local archive status")]
    Status {
        #[arg(long)]
        exact: bool,
    },
    #[command(about = "update local SQLite catalog and export redacted chunks")]
    Index {
        #[arg(long)]
        rebuild: bool,
        #[arg(long)]
        no_export: bool,
    },
    #[command(about = "list indexed local threads")]
    Threads {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: i64,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "show a locally archived thread")]
    Show {
        thread_id: String,
        #[arg(long)]
        no_tools: bool,
        #[arg(long)]
        reasoning: bool,
        #[arg(long)]
        full: bool,
        #[arg(long, value_parser = ["md", "json"], default_value = "md")]
        format: String,
    },
    #[command(about = "local SQLite FTS5 search")]
    Search {
        query: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        thread: Option<String>,
        #[arg(long)]
        tool: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
    #[command(name = "sync-plan", about = "inspect cloud sync footprint")]
    SyncPlan {
        #[arg(long, default_value_t = config::default_remote())]
        remote: String,
    },
    #[command(about = "push redacted segments to remote storage via rclone")]
    Sync {
        #[arg(long, default_value_t = config::default_remote())]
        remote: String,
        #[arg(long)]
        include_db: bool,
        #[arg(long)]
        include_packed: bool,
        #[arg(long)]
        notify_server: bool,
        #[command(flatten)]
        url: UrlArg,
    },
    #[command(about = "upload, verify sizes on remote, and prune local copies")]
    Offload {
        #[arg(long, default_value_t = config::default_remote())]
        remote: String,
        #[arg(long)]
        no_chunks: bool,
        #[arg(long)]
        no_db: bool,
        #[arg(long)]
        include_packed: bool,
        #[arg(long)]
        dry_run: bool,
    },
    #[command(name = "backfill-db-sync", about = "export historical db/*.sqlite rows into zstd sync segments")]
    BackfillDbSync {
        #[arg(long)]
        db: Option<String>,
        #[arg(long, default_value_t = 50000)]
        batch_rows: u64,
    },
    #[command(name = "thin-prune", about = "prune verified local DB blobs and catalog texts")]
    ThinPrune {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_vacuum: bool,
    },
    #[command(about = "hybrid semantic + FTS5 search against memory server")]
    Memory {
        query: String,
        #[command(flatten)]
        url: UrlArg,
        #[arg(long, value_parser = ["hybrid", "vector", "fts"], default_value = "hybrid")]
        mode: String,
        #[arg(long, default_value_t = 10)]
        limit: i64,
        #[arg(long)]
        messages_only: bool,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long = "tool")]
        tool_name: Option<String>,
        #[arg(long = "thread")]
        thread_id: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        until: Option<String>,
    },
    #[command(name = "memory-status", about = "check memory server health and index counts")]
    MemoryStatus {
        #[command(flatten)]
        url: UrlArg,
    },
    #[command(about = "search distilled thread cards or list project passports")]
    Distilled {
        #[arg(default_value = "")]
        query: String,
        #[command(flatten)]
        url: UrlArg,
        #[arg(long, default_value = "")]
        project: String,
        #[arg(long, default_value = "")]
        since: String,
        #[arg(long, default_value_t = 8)]
        limit: i64,
    },
    #[command(about = "search extracted (error -> candidate fix) pairs")]
    Errors {
        #[arg(default_value = "")]
        query: String,
        #[command(flatten)]
        url: UrlArg,
        #[arg(long, default_value = "")]
        project: String,
        #[arg(long, default_value_t = 6)]
        limit: i64,
        #[arg(long, default_value = "", help = "hide fixes weaker than suggested|attempted|verified")]
        min_resolution: String,
    },
    #[command(about = "one-call compact project briefing (distilled cards, error fixes, hits, hot files)")]
    Brief {
        #[arg(default_value = "")]
        query: String,
        #[command(flatten)]
        url: UrlArg,
        #[arg(long, default_value = "")]
        project: String,
        #[arg(long, default_value_t = 1000)]
        max_bytes: i64,
    },
    #[command(about = "show model and project benchmark telemetry")]
    Benchmark {
        #[command(flatten)]
        url: UrlArg,
        #[arg(long, default_value_t = 30)]
        days: i64,
    },
    #[command(about = "show automated compliance and error audit")]
    Audit {
        #[command(flatten)]
        url: UrlArg,
        #[arg(long, default_value_t = 7)]
        days: i64,
    },
    #[command(name = "audit-cli", about = "write the weekly audit report from a local memory.sqlite (server builds)")]
    AuditCli(AuditCliArgs),
    #[command(name = "export-eval-set", about = "export golden eval tasks from distilled archive")]
    ExportEvalSet {
        #[command(flatten)]
        url: UrlArg,
        #[arg(long, default_value_t = 50)]
        limit: i64,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    #[command(name = "scan-secrets", about = "scan a file or directory for unredacted secrets")]
    ScanSecrets { path: PathBuf },
    #[command(about = "start the Tabularium HTTP memory server (requires --features server)")]
    Serve,
    #[command(about = "start the Tabularium stdio MCP server")]
    Mcp,
    #[command(about = "check for or apply updates from GitHub Releases")]
    Update {
        #[arg(long)]
        check: bool,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        enable_auto: bool,
        #[arg(long)]
        disable_auto: bool,
        #[arg(long, default_value_t = 24)]
        interval_hours: u64,
    },
    #[command(about = "compress aged archive files with zstd")]
    Pack {
        #[arg(long, default_value_t = PACK_AFTER / 3600.0)]
        hours: f64,
    },
    #[command(about = "verify compressed archive deltas and digests")]
    Verify {
        #[arg(long)]
        whole: bool,
    },
    #[command(about = "install background archiver (launchd / systemd); event-driven watch by default")]
    Install {
        #[arg(long, default_value_t = config::default_remote())]
        remote: String,
        #[arg(long)]
        thin: bool,
        #[arg(long, default_value_t = 600)]
        interval: u64,
        #[arg(long, help = "use a fixed StartInterval schedule instead of the event-driven watcher")]
        interval_mode: bool,
    },
    #[command(about = "remove background archive schedule")]
    Uninstall,
}

#[derive(Args, Clone)]
struct AuditCliArgs {
    #[arg(long, default_value_t = 7)]
    days: i64,
    #[arg(long, default_value = "")]
    db: String,
    #[arg(long, default_value = "")]
    out_dir: String,
}

#[derive(Parser)]
#[command(name = "tabularium-audit", version = VERSION)]
struct AuditCli {
    #[command(flatten)]
    args: AuditCliArgs,
}

enum Exit {
    Ok,
    Code(u8),
}

fn print_pretty(value: &Value) {
    println!("{}", pyjson::pretty(value));
}

fn with_lock<T>(root: &Path, action: impl FnOnce() -> Result<T>) -> Result<T> {
    storage::create_private_dir(root)?;
    let Some(_guard) = lock::try_lock(&root.join(".lock"))? else {
        bail!("a run is in progress; try again in a minute");
    };
    action()
}

fn filters(entries: &[(&str, &Option<String>)]) -> Map<String, Value> {
    entries
        .iter()
        .filter_map(|(key, value)| value.as_ref().filter(|v| !v.is_empty()).map(|v| (key.to_string(), json!(v))))
        .collect()
}

fn run_archive(root: &Path, options: &RunOptions) -> Result<Value> {
    mirror::run(root, options).map_err(|err| match err {
        RunError::Failed(inner) => inner,
        other => anyhow!("{other}"),
    })
}

fn print_threads(rows: &[Value]) {
    for row in rows {
        let text = |key: &str| row[key].as_str().unwrap_or("").to_string();
        let cut = |key: &str, n: usize| tabularium::text::char_prefix(&text(key), n).to_string();
        println!(
            "{}  {:18}  {:20}  {:22}  m={:<4} a={:<4}  {}",
            cut("updated_at", 16),
            cut("thread_id", 18),
            cut("project", 20),
            cut("model", 22),
            row["messages"].as_i64().unwrap_or(0),
            row["actions"].as_i64().unwrap_or(0),
            text("title")
        );
    }
}

fn export_eval_set(root: &Path, url: &str, limit: i64, out: Option<PathBuf>) -> Result<()> {
    let request = limit.clamp(1, 200);
    let data = client::memory_distilled(url, &json!({"query": "", "limit": request, "project": "", "since": ""}))?;
    let mut tasks = Vec::new();
    for item in data["results"].as_array().into_iter().flatten() {
        if !pyjson::truthy(&item["goal"]) || !pyjson::truthy(&item["outcomes"]) {
            continue;
        }
        tasks.push(json!({
            "thread_id": item["thread_id"],
            "project": item["project"],
            "updated_at": item["updated_at"],
            "prompt": item["goal"],
            "reference_outcomes": item["outcomes"],
            "files": item.get("files").cloned().unwrap_or(json!([])),
        }));
        if tasks.len() as i64 >= limit {
            break;
        }
    }
    let out_path = out.unwrap_or_else(|| root.join("eval_set.json"));
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let count = tasks.len();
    std::fs::write(&out_path, pyjson::pretty(&json!({"count": count, "tasks": tasks})) + "\n")?;
    println!("{}", pyjson::spaced(&json!({"out": out_path.to_string_lossy(), "count": count})));
    Ok(())
}

fn dispatch(command: Command) -> Result<Exit> {
    let root = config::root();
    match command {
        Command::Init { url, with_token } => print_pretty(&doctor::init_workspace(&root, &url.url, with_token)?),
        Command::Doctor { url } => print_pretty(&doctor::run_doctor(&root, &url.url)),
        Command::SetupMcp { client, url, json } => {
            let snippet = doctor::build_mcp_snippet(&url.url, &client);
            match (client.as_str(), json, snippet["toml"].as_str()) {
                ("codex", false, Some(toml)) => print!("{toml}"),
                _ => print_pretty(&snippet),
            }
        }
        Command::Run { no_index, no_redact } => {
            logrotate::rotate_default();
            let options = RunOptions {
                update_catalog: !no_index,
                redact_ingest: !no_redact && config::redact_ingest(),
                ..Default::default()
            };
            println!("{}", pyjson::spaced(&run_archive(&root, &options)?));
        }
        Command::Watch { no_index } => {
            let options = RunOptions { update_catalog: !no_index, ..Default::default() };
            watch::watch(&root, options)?;
        }
        Command::Status { exact } => {
            for line in query::status_lines(&root, exact)? {
                println!("{line}");
            }
        }
        Command::Index { rebuild, no_export } => {
            let stats = with_lock(&root, || catalog::sync_catalog(&root, rebuild, !no_export))?;
            println!("{}", pyjson::spaced(&stats));
        }
        Command::Threads { project, model, provider, limit, json } => {
            let rows = query::list_threads(&root, project.as_deref(), model.as_deref(), provider.as_deref(), limit)?;
            if json {
                print_pretty(&Value::Array(rows));
            } else {
                print_threads(&rows);
            }
        }
        Command::Show { thread_id, no_tools, reasoning, full, format } => {
            let detail = query::load_thread_detail(&root, &thread_id, !no_tools, reasoning)?;
            if format == "json" {
                print_pretty(&detail);
            } else {
                print!("{}", query::render_thread_markdown(&detail, full));
            }
        }
        Command::Search { query: text, kind, thread, tool, limit } => {
            let hits = query::search_archive(&root, &text, kind.as_deref(), thread.as_deref(), tool.as_deref(), limit)?;
            print_pretty(&Value::Array(hits));
        }
        Command::SyncPlan { remote } => print_pretty(&query::build_sync_plan(&root, &remote)),
        Command::Sync { remote, include_db, include_packed, notify_server, url } => {
            let mut stats = cloud::sync_to_remote(&root, &remote, include_db, include_packed, 600)?;
            if notify_server {
                stats["server_sync"] =
                    client::memory_trigger_sync(&url.url).unwrap_or_else(|err| json!({"warning": err.to_string()}));
            }
            print_pretty(&stats);
        }
        Command::Offload { remote, no_chunks, no_db, include_packed, dry_run } => {
            let synced =
                if dry_run { json!({}) } else { cloud::sync_to_remote(&root, &remote, !no_db, include_packed, 600)? };
            let mut stats = with_lock(&root, || {
                cloud::offload_to_remote(&root, &remote, !no_chunks, !no_db, include_packed, dry_run, 1800, true)
            })?;
            stats["synced"] = synced;
            print_pretty(&stats);
        }
        Command::BackfillDbSync { db, batch_rows } => {
            print_pretty(&with_lock(&root, || cloud::backfill_db_sync_segments(&root, db.as_deref(), batch_rows))?);
        }
        Command::ThinPrune { dry_run, no_vacuum } => {
            print_pretty(&with_lock(&root, || cloud::thin_prune_local_data(&root, !no_vacuum, dry_run))?);
        }
        Command::Memory {
            query: text,
            url,
            mode,
            limit,
            messages_only,
            project,
            model,
            provider,
            kind,
            tool_name,
            thread_id,
            since,
            until,
        } => {
            let mut extra = filters(&[
                ("project", &project),
                ("model", &model),
                ("provider", &provider),
                ("kind", &kind),
                ("tool_name", &tool_name),
                ("thread_id", &thread_id),
                ("since", &since),
                ("until", &until),
            ]);
            if messages_only {
                extra.insert("messages_only".into(), json!(true));
            }
            let payload = client::search_payload(&text, limit, &mode, &extra, false);
            print_pretty(&client::memory_search(&url.url, &payload)?);
        }
        Command::MemoryStatus { url } => print_pretty(&client::memory_health(&url.url, 10)?),
        Command::Distilled { query: text, url, project, since, limit } => {
            let data = if text.is_empty() && project.is_empty() && since.is_empty() {
                client::memory_projects(&url.url, "")?
            } else {
                let payload = json!({"query": text, "limit": limit, "project": project, "since": since});
                client::memory_distilled(&url.url, &payload)?
            };
            print_pretty(&data);
        }
        Command::Errors { query: text, url, project, limit, min_resolution } => {
            let mut payload = json!({"query": text, "limit": limit, "project": project});
            if !min_resolution.is_empty() {
                payload["min_resolution"] = json!(min_resolution);
            }
            print_pretty(&client::memory_error_fix(&url.url, &payload)?);
        }
        Command::Brief { query: text, url, project, max_bytes } => {
            let args = json!({"query": text, "project": project, "max_bytes": max_bytes});
            let empty = Map::new();
            let result = mcp::call_tool_at(&url.url, "memory_brief", args.as_object().unwrap_or(&empty))?;
            let text = result["content"][0]["text"].as_str().unwrap_or("{}");
            print_pretty(&pyjson::parse(text).unwrap_or(Value::Null));
        }
        Command::Benchmark { url, days } => print_pretty(&client::memory_analytics(&url.url, days, "")?),
        Command::Audit { url, days } => print_pretty(&client::memory_audit(&url.url, days, "")?),
        Command::AuditCli(args) => audit_cli(args)?,
        Command::ExportEvalSet { url, limit, out } => export_eval_set(&root, &url.url, limit, out)?,
        Command::ScanSecrets { path } => {
            let report = redact::scan_path_for_secrets(&path);
            print_pretty(&report);
            if report["findings"].as_array().is_some_and(|f| !f.is_empty()) {
                return Ok(Exit::Code(1));
            }
        }
        Command::Serve => serve()?,
        Command::Mcp => mcp::serve_stdio()?,
        Command::Update { check, yes, enable_auto, disable_auto, interval_hours } => {
            if enable_auto {
                let path = service::install_auto_update(interval_hours)?;
                println!("{}", pyjson::spaced(&json!({"auto_update": "enabled", "unit": path.to_string_lossy()})));
            } else if disable_auto {
                service::uninstall_auto_update()?;
                println!("{}", pyjson::spaced(&json!({"auto_update": "disabled"})));
            } else if check || !yes {
                print_pretty(&updater::check_for_update()?);
            } else {
                print_pretty(&updater::apply_update(false)?);
            }
        }
        Command::Pack { hours } => {
            let stats = with_lock(&root, || Ok(storage::pack(&root, hours * 3600.0, None)))?;
            println!("{}", pyjson::dumps(&stats.to_json(), Style::Spaced, true));
            if stats.errors > 0 {
                return Ok(Exit::Code(1));
            }
        }
        Command::Verify { whole } => {
            let stats = storage::verify(&root, whole, &mut |line| println!("{line}"));
            println!("{}", pyjson::dumps(&stats.to_json(), Style::Spaced, true));
            if stats.bad > 0 {
                return Ok(Exit::Code(1));
            }
        }
        Command::Install { remote, thin, interval, interval_mode } => {
            let mode = if interval_mode { ScheduleMode::Interval } else { ScheduleMode::Watch };
            let unit = service::install_service(&root, &remote, thin, interval, mode)?;
            let mode_name = if interval_mode { "interval" } else { "watch" };
            let report = json!({"installed": unit.to_string_lossy(), "thin_mode": thin, "mode": mode_name});
            println!("{}", pyjson::spaced(&report));
        }
        Command::Uninstall => {
            service::uninstall_service()?;
            println!("{}", pyjson::spaced(&json!({"uninstalled": true})));
        }
    }
    Ok(Exit::Ok)
}

#[cfg(feature = "server")]
fn serve() -> Result<()> {
    tabularium::server::http::run_server()
}

#[cfg(not(feature = "server"))]
fn serve() -> Result<()> {
    bail!("this tabularium binary was built without the memory server; rebuild with `cargo build --release --features server`")
}

#[cfg(feature = "server")]
fn audit_cli(args: AuditCliArgs) -> Result<()> {
    tabularium::server::audit::run(args.days, &args.db, &args.out_dir)
}

#[cfg(not(feature = "server"))]
fn audit_cli(_args: AuditCliArgs) -> Result<()> {
    bail!("audit-cli needs a server build; rebuild with `cargo build --release --features server`")
}

fn finish(result: Result<Exit>) -> ExitCode {
    match result {
        Ok(Exit::Ok) => ExitCode::SUCCESS,
        Ok(Exit::Code(code)) => ExitCode::from(code),
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}

fn main() -> ExitCode {
    let invoked = std::env::args_os()
        .next()
        .map(PathBuf::from)
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_default();
    match invoked.as_str() {
        "tabularium-mcp" => finish(mcp::serve_stdio().map(|_| Exit::Ok)),
        "tabularium-server" => finish(serve().map(|_| Exit::Ok)),
        "tabularium-audit" => finish(audit_cli(AuditCli::parse().args).map(|_| Exit::Ok)),
        _ => finish(dispatch(Cli::parse().command)),
    }
}
