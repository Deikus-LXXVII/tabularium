"""Unified Tabularium CLI for humans and coding agents."""

import argparse
import fcntl
import json
import os
import shutil
import sys
from pathlib import Path

from tabularium import __version__, catalog, cloud, doctor, mirror, query, service, storage, updater
from tabularium.config import DEFAULT_MEMORY_URL, DEFAULT_REMOTE, PACK_AFTER, ROOT
from tabularium.redact import scan_for_secrets


def cmd_init(args):
    res = doctor.init_workspace(
        root=ROOT,
        server_url=args.url,
        create_token=args.with_token,
    )
    print(json.dumps(res, ensure_ascii=False, indent=2))


def cmd_doctor(args):
    res = doctor.run_doctor(root=ROOT, server_url=args.url)
    print(json.dumps(res, ensure_ascii=False, indent=2))


def cmd_setup_mcp(args):
    snippet = doctor.build_mcp_snippet(server_url=args.url, client=args.client)
    if args.client == "codex" and not args.json:
        print(snippet["toml"], end="")
    else:
        print(json.dumps(snippet, ensure_ascii=False, indent=2))


def cmd_run(args):
    stats = mirror.run(
        ROOT,
        update_catalog=not args.no_index,
        redact_ingest=not args.no_redact,
    )
    print(json.dumps(stats, ensure_ascii=False))


def cmd_status(args):
    query.status(ROOT, exact=args.exact)


def cmd_index(args):
    ROOT.mkdir(parents=True, mode=0o700, exist_ok=True)
    with open(ROOT / ".lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit("a run is in progress; try again in a minute")
        stats = catalog.sync_catalog(ROOT, rebuild=args.rebuild, export_segments=not args.no_export)
    print(json.dumps(stats, ensure_ascii=False))


def cmd_threads(args):
    rows = query.list_threads(
        ROOT,
        project=args.project,
        model=args.model,
        provider=args.provider,
        limit=args.limit,
    )
    if args.json:
        print(json.dumps(rows, ensure_ascii=False, indent=2))
        return
    for row in rows:
        print(
            f"{row['updated_at'][:16]}  {row['thread_id'][:18]:18s}  "
            f"{row['project'][:20]:20s}  {row['model'][:22]:22s}  "
            f"m={row['messages']:<4d} a={row['actions']:<4d}  {row['title']}"
        )


def cmd_show(args):
    detail = query.load_thread_detail(
        ROOT,
        args.thread_id,
        include_tools=not args.no_tools,
        include_reasoning=args.reasoning,
    )
    if args.format == "json":
        print(json.dumps(detail, ensure_ascii=False, indent=2))
    else:
        print(query.render_thread_markdown(detail, full=args.full), end="")


def cmd_search(args):
    hits = query.search_archive(
        ROOT,
        args.query,
        kind=args.kind,
        thread_id=args.thread,
        tool_name=args.tool,
        limit=args.limit,
    )
    print(json.dumps(hits, ensure_ascii=False, indent=2))


def cmd_sync_plan(args):
    print(json.dumps(query.build_sync_plan(ROOT, remote=args.remote), ensure_ascii=False, indent=2))


def cmd_sync(args):
    stats = cloud.sync_to_remote(
        ROOT,
        remote=args.remote,
        include_db=args.include_db,
        include_packed=args.include_packed,
    )
    if args.notify_server:
        try:
            stats["server_sync"] = cloud.memory_trigger_sync(args.url)
        except Exception as exc:
            stats["server_sync"] = {"warning": str(exc)}
    print(json.dumps(stats, ensure_ascii=False, indent=2))


def cmd_offload(args):
    sync_stats = {}
    if not args.dry_run:
        sync_stats = cloud.sync_to_remote(
            ROOT,
            remote=args.remote,
            include_db=not args.no_db,
            include_packed=args.include_packed,
        )
    with open(ROOT / ".lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit("a run is in progress; try again in a minute")
        stats = cloud.offload_to_remote(
            ROOT,
            remote=args.remote,
            include_chunks=not args.no_chunks,
            include_db=not args.no_db,
            include_packed=args.include_packed,
            dry_run=args.dry_run,
            skip_upload=True,
        )
    stats["synced"] = sync_stats
    print(json.dumps(stats, ensure_ascii=False, indent=2))


def cmd_backfill_db_sync(args):
    with open(ROOT / ".lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit("a run is in progress; try again in a minute")
        stats = cloud.backfill_db_sync_segments(ROOT, db_name=args.db, batch_rows=args.batch_rows)
    print(json.dumps(stats, ensure_ascii=False, indent=2))


def cmd_thin_prune(args):
    with open(ROOT / ".lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit("a run is in progress; try again in a minute")
        stats = cloud.thin_prune_local_data(ROOT, vacuum=not args.no_vacuum, dry_run=args.dry_run)
    print(json.dumps(stats, ensure_ascii=False, indent=2))


def cmd_memory(args):
    filters = {
        k: getattr(args, k)
        for k in ("project", "model", "provider", "kind", "tool_name", "thread_id", "since", "until")
        if getattr(args, k)
    }
    if args.messages_only:
        filters["messages_only"] = True
    data = cloud.memory_search(args.query, base_url=args.url, limit=args.limit, mode=args.mode, filters=filters)
    print(json.dumps(data, ensure_ascii=False, indent=2))


def cmd_memory_status(args):
    print(json.dumps(cloud.memory_health(args.url), ensure_ascii=False, indent=2))


def cmd_distilled(args):
    if not args.query and not args.project and not args.since:
        data = cloud.memory_projects(args.url)
    else:
        data = cloud.memory_distilled(
            args.query or "",
            base_url=args.url,
            limit=args.limit,
            project=args.project or "",
            since=args.since or "",
        )
    print(json.dumps(data, ensure_ascii=False, indent=2))


def cmd_errors(args):
    data = cloud.memory_error_fix(args.query or "", base_url=args.url, limit=args.limit, project=args.project or "")
    print(json.dumps(data, ensure_ascii=False, indent=2))


def cmd_benchmark(args):
    print(json.dumps(cloud.memory_analytics(args.url, days=args.days), ensure_ascii=False, indent=2))


def cmd_audit(args):
    print(json.dumps(cloud.memory_audit(args.url, days=args.days), ensure_ascii=False, indent=2))


def cmd_export_eval_set(args):
    req_limit = max(1, min(int(args.limit), 200))
    data = cloud.memory_distilled("", base_url=args.url, limit=req_limit)
    tasks = []
    for item in data.get("results", []):
        if not item.get("goal") or not item.get("outcomes"):
            continue
        tasks.append(
            {
                "thread_id": item["thread_id"],
                "project": item["project"],
                "updated_at": item["updated_at"],
                "prompt": item["goal"],
                "reference_outcomes": item["outcomes"],
                "files": item.get("files", []),
            }
        )
        if len(tasks) >= args.limit:
            break
    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps({"count": len(tasks), "tasks": tasks}, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({"out": str(out_path), "count": len(tasks)}, ensure_ascii=False))


def cmd_scan_secrets(args):
    target = Path(args.path)
    findings = []
    files = [target] if target.is_file() else [p for p in target.rglob("*") if p.is_file()]
    for fp in files:
        try:
            text = fp.read_text(encoding="utf-8", errors="ignore")
        except OSError:
            continue
        rules = scan_for_secrets(text)
        if rules:
            findings.append({"path": str(fp), "rules": rules})
    print(json.dumps({"scanned_files": len(files), "findings": findings}, ensure_ascii=False, indent=2))
    sys.exit(1 if findings else 0)


def cmd_serve(args):
    from tabularium.server.http_server import run_server

    run_server()


def cmd_mcp(args):
    from tabularium.mcp_server import main as run_mcp

    run_mcp()


def cmd_update(args):
    if args.enable_auto:
        path = service.install_auto_update(interval_hours=args.interval_hours)
        print(json.dumps({"auto_update": "enabled", "unit": str(path)}, ensure_ascii=False))
        return
    if args.disable_auto:
        service.uninstall_auto_update()
        print(json.dumps({"auto_update": "disabled"}, ensure_ascii=False))
        return
    if args.check or not args.yes:
        info = updater.check_for_update()
        print(json.dumps(info, ensure_ascii=False, indent=2))
        return
    res = updater.apply_update(extras=args.extras)
    print(json.dumps(res, ensure_ascii=False, indent=2))


def cmd_pack(args):
    with open(ROOT / ".lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit("a run is in progress; try again in a minute")
        stats = storage.pack(ROOT, args.hours * 3600)
    print(json.dumps(stats))
    sys.exit(1 if stats["errors"] else 0)


def cmd_verify(args):
    stats = storage.verify(ROOT, args.whole)
    print(json.dumps(stats))
    sys.exit(1 if stats["bad"] else 0)


def cmd_install(args):
    unit = service.install_service(root=ROOT, remote=args.remote, thin_mode=args.thin, interval=args.interval)
    print(json.dumps({"installed": str(unit), "thin_mode": args.thin}, ensure_ascii=False))


def cmd_uninstall(args):
    service.uninstall_service()
    print(json.dumps({"uninstalled": True}, ensure_ascii=False))


def main():
    parser = argparse.ArgumentParser(prog="tabularium")
    parser.add_argument("--version", action="version", version=f"tabularium {__version__}")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_init = sub.add_parser("init", help="initialize data directory, optional token, and print MCP config")
    p_init.add_argument("--url", default=DEFAULT_MEMORY_URL)
    p_init.add_argument("--with-token", action="store_true")
    p_init.set_defaults(fn=cmd_init)

    p_doc = sub.add_parser("doctor", help="run JSON health and dependency diagnostics")
    p_doc.add_argument("--url", default=DEFAULT_MEMORY_URL)
    p_doc.set_defaults(fn=cmd_doctor)

    p_mcp_cfg = sub.add_parser("setup-mcp", help="print ready-to-paste MCP server config for coding agents")
    p_mcp_cfg.add_argument("--client", choices=("generic", "claude", "codex"), default="generic")
    p_mcp_cfg.add_argument("--url", default=DEFAULT_MEMORY_URL)
    p_mcp_cfg.add_argument("--json", action="store_true")
    p_mcp_cfg.set_defaults(fn=cmd_setup_mcp)

    p_run = sub.add_parser("run", help="run incremental secret-scrubbed archive and catalog update")
    p_run.add_argument("--no-index", action="store_true")
    p_run.add_argument("--no-redact", action="store_true")
    p_run.set_defaults(fn=cmd_run)

    p_status = sub.add_parser("status", help="show local archive status")
    p_status.add_argument("--exact", action="store_true")
    p_status.set_defaults(fn=cmd_status)

    p_index = sub.add_parser("index", help="update local SQLite catalog and export redacted chunks")
    p_index.add_argument("--rebuild", action="store_true")
    p_index.add_argument("--no-export", action="store_true")
    p_index.set_defaults(fn=cmd_index)

    p_threads = sub.add_parser("threads", help="list indexed local threads")
    p_threads.add_argument("--project")
    p_threads.add_argument("--model")
    p_threads.add_argument("--provider")
    p_threads.add_argument("--limit", type=int, default=30)
    p_threads.add_argument("--json", action="store_true")
    p_threads.set_defaults(fn=cmd_threads)

    p_show = sub.add_parser("show", help="show a locally archived thread")
    p_show.add_argument("thread_id")
    p_show.add_argument("--no-tools", action="store_true")
    p_show.add_argument("--reasoning", action="store_true")
    p_show.add_argument("--full", action="store_true")
    p_show.add_argument("--format", choices=("md", "json"), default="md")
    p_show.set_defaults(fn=cmd_show)

    p_search = sub.add_parser("search", help="local SQLite FTS5 search")
    p_search.add_argument("query")
    p_search.add_argument("--kind")
    p_search.add_argument("--thread")
    p_search.add_argument("--tool")
    p_search.add_argument("--limit", type=int, default=20)
    p_search.set_defaults(fn=cmd_search)

    p_plan = sub.add_parser("sync-plan", help="inspect cloud sync footprint")
    p_plan.add_argument("--remote", default=DEFAULT_REMOTE)
    p_plan.set_defaults(fn=cmd_sync_plan)

    p_sync = sub.add_parser("sync", help="push redacted segments to remote storage via rclone")
    p_sync.add_argument("--remote", default=DEFAULT_REMOTE)
    p_sync.add_argument("--include-db", action="store_true")
    p_sync.add_argument("--include-packed", action="store_true")
    p_sync.add_argument("--notify-server", action="store_true")
    p_sync.add_argument("--url", default=DEFAULT_MEMORY_URL)
    p_sync.set_defaults(fn=cmd_sync)

    p_off = sub.add_parser("offload", help="upload, verify sizes on remote, and prune local copies")
    p_off.add_argument("--remote", default=DEFAULT_REMOTE)
    p_off.add_argument("--no-chunks", action="store_true")
    p_off.add_argument("--no-db", action="store_true")
    p_off.add_argument("--include-packed", action="store_true")
    p_off.add_argument("--dry-run", action="store_true")
    p_off.set_defaults(fn=cmd_offload)

    p_bf = sub.add_parser("backfill-db-sync", help="export historical db/*.sqlite rows into zstd sync segments")
    p_bf.add_argument("--db")
    p_bf.add_argument("--batch-rows", type=int, default=50000)
    p_bf.set_defaults(fn=cmd_backfill_db_sync)

    p_thin = sub.add_parser("thin-prune", help="prune verified local DB blobs and catalog texts")
    p_thin.add_argument("--dry-run", action="store_true")
    p_thin.add_argument("--no-vacuum", action="store_true")
    p_thin.set_defaults(fn=cmd_thin_prune)

    p_mem = sub.add_parser("memory", help="hybrid semantic + FTS5 search against memory server")
    p_mem.add_argument("query")
    p_mem.add_argument("--url", default=DEFAULT_MEMORY_URL)
    p_mem.add_argument("--mode", choices=("hybrid", "vector", "fts"), default="hybrid")
    p_mem.add_argument("--limit", type=int, default=10)
    p_mem.add_argument("--messages-only", action="store_true")
    p_mem.add_argument("--project")
    p_mem.add_argument("--model")
    p_mem.add_argument("--provider")
    p_mem.add_argument("--kind")
    p_mem.add_argument("--tool", dest="tool_name")
    p_mem.add_argument("--thread", dest="thread_id")
    p_mem.add_argument("--since")
    p_mem.add_argument("--until")
    p_mem.set_defaults(fn=cmd_memory)

    p_mstat = sub.add_parser("memory-status", help="check memory server health and index counts")
    p_mstat.add_argument("--url", default=DEFAULT_MEMORY_URL)
    p_mstat.set_defaults(fn=cmd_memory_status)

    p_dist = sub.add_parser("distilled", help="search distilled thread cards or list project passports")
    p_dist.add_argument("query", nargs="?", default="")
    p_dist.add_argument("--url", default=DEFAULT_MEMORY_URL)
    p_dist.add_argument("--project", default="")
    p_dist.add_argument("--since", default="")
    p_dist.add_argument("--limit", type=int, default=8)
    p_dist.set_defaults(fn=cmd_distilled)

    p_err = sub.add_parser("errors", help="search extracted (error -> candidate fix) pairs")
    p_err.add_argument("query", nargs="?", default="")
    p_err.add_argument("--url", default=DEFAULT_MEMORY_URL)
    p_err.add_argument("--project", default="")
    p_err.add_argument("--limit", type=int, default=6)
    p_err.set_defaults(fn=cmd_errors)

    p_bench = sub.add_parser("benchmark", help="show model and project benchmark telemetry")
    p_bench.add_argument("--url", default=DEFAULT_MEMORY_URL)
    p_bench.add_argument("--days", type=int, default=30)
    p_bench.set_defaults(fn=cmd_benchmark)

    p_aud = sub.add_parser("audit", help="show automated compliance and error audit")
    p_aud.add_argument("--url", default=DEFAULT_MEMORY_URL)
    p_aud.add_argument("--days", type=int, default=7)
    p_aud.set_defaults(fn=cmd_audit)

    p_eval = sub.add_parser("export-eval-set", help="export golden eval tasks from distilled archive")
    p_eval.add_argument("--url", default=DEFAULT_MEMORY_URL)
    p_eval.add_argument("--limit", type=int, default=50)
    p_eval.add_argument("--out", default=str(ROOT / "eval_set.json"))
    p_eval.set_defaults(fn=cmd_export_eval_set)

    p_scan = sub.add_parser("scan-secrets", help="scan a file or directory for unredacted secrets")
    p_scan.add_argument("path")
    p_scan.set_defaults(fn=cmd_scan_secrets)

    sub.add_parser("serve", help="start the Tabularium HTTP memory server").set_defaults(fn=cmd_serve)
    sub.add_parser("mcp", help="start the Tabularium stdio MCP server").set_defaults(fn=cmd_mcp)

    p_upd = sub.add_parser("update", help="check for or apply updates from GitHub Releases")
    p_upd.add_argument("--check", action="store_true")
    p_upd.add_argument("--yes", action="store_true", help="apply available update")
    p_upd.add_argument("--extras", default="", help="optional pip extras (e.g. server)")
    p_upd.add_argument("--enable-auto", action="store_true", help="install scheduled daily auto-updater")
    p_upd.add_argument("--disable-auto", action="store_true", help="remove scheduled auto-updater")
    p_upd.add_argument("--interval-hours", type=int, default=24)
    p_upd.set_defaults(fn=cmd_update)

    p_pack = sub.add_parser("pack", help="compress aged archive files with zstd")
    p_pack.add_argument("--hours", type=float, default=PACK_AFTER / 3600)
    p_pack.set_defaults(fn=cmd_pack)

    p_ver = sub.add_parser("verify", help="verify compressed archive deltas and digests")
    p_ver.add_argument("--whole", action="store_true")
    p_ver.set_defaults(fn=cmd_verify)

    p_inst = sub.add_parser("install", help="install background archive schedule (launchd / systemd)")
    p_inst.add_argument("--remote", default=DEFAULT_REMOTE)
    p_inst.add_argument("--thin", action="store_true")
    p_inst.add_argument("--interval", type=int, default=600)
    p_inst.set_defaults(fn=cmd_install)

    sub.add_parser("uninstall", help="remove background archive schedule").set_defaults(fn=cmd_uninstall)

    args = parser.parse_args()
    args.fn(args)


if __name__ == "__main__":
    main()
