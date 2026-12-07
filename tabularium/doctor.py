"""Agent-friendly init, diagnostics (doctor), and MCP client config helpers."""

import json
import os
import secrets
import shutil
import subprocess
import sys
from pathlib import Path

from tabularium import __version__, cloud
from tabularium.config import DB_SOURCES, DEFAULT_MEMORY_URL, FILE_SOURCES, KEYCHAIN_SERVICE, REDACT_INGEST, ROOT


def detect_sources() -> dict:
    found_files = [{"name": s.name, "path": str(s.root)} for s in FILE_SOURCES if s.root.is_dir()]
    found_dbs = [{"name": s.name, "path": str(s.path)} for s in DB_SOURCES if s.path.is_file()]
    return {"file_sources": found_files, "db_sources": found_dbs}


def _check_server_deps() -> dict[str, bool]:
    deps = {}
    for mod in ("numpy", "usearch", "onnxruntime", "tokenizers", "huggingface_hub"):
        try:
            __import__(mod)
            deps[mod] = True
        except ImportError:
            deps[mod] = False
    return deps


def run_doctor(root: Path = ROOT, server_url: str = DEFAULT_MEMORY_URL) -> dict:
    sources = detect_sources()
    server_deps = _check_server_deps()
    rclone_path = shutil.which("rclone")
    token_configured = bool(cloud.resolve_memory_token())
    health = None
    health_error = None
    try:
        health = cloud.memory_health(base_url=server_url, timeout=3)
    except Exception as exc:
        health_error = str(exc)

    return {
        "version": __version__,
        "python": sys.version.split()[0],
        "platform": sys.platform,
        "data_dir": str(root),
        "data_dir_exists": root.is_dir(),
        "redact_ingest": REDACT_INGEST,
        "server_url": server_url,
        "server_reachable": health is not None,
        "server_health": health,
        "server_error": health_error,
        "token_configured": token_configured,
        "rclone": rclone_path,
        "server_deps_ready": all(server_deps.values()),
        "server_deps": server_deps,
        "detected_sources": {
            "files": len(sources["file_sources"]),
            "dbs": len(sources["db_sources"]),
            "names": [s["name"] for s in sources["db_sources"]] + [s["name"] for s in sources["file_sources"]],
        },
    }


def generate_token(store_keychain: bool = True, env_file: Path | None = None, force: bool = False) -> dict:
    if env_file is not None and env_file.exists() and not force:
        return {"generated": False, "stored": [str(env_file)], "note": "existing server.env preserved"}
    token = secrets.token_urlsafe(32)
    stored_locations: list[str] = []
    if store_keychain and sys.platform == "darwin":
        subprocess.run(
            ["security", "add-generic-password", "-U", "-s", KEYCHAIN_SERVICE, "-a", os.environ.get("USER", "tabularium"), "-w", token],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        stored_locations.append(f"macos-keychain:{KEYCHAIN_SERVICE}")
    if env_file is not None:
        env_file.parent.mkdir(parents=True, exist_ok=True)
        fd = os.open(str(env_file), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(f"TABULARIUM_TOKEN={token}\n")
        os.chmod(env_file, 0o600)
        stored_locations.append(str(env_file))
    return {"generated": True, "stored": stored_locations}


def build_mcp_snippet(server_url: str = DEFAULT_MEMORY_URL, client: str = "generic") -> dict:
    mcp_bin = shutil.which("tabularium-mcp")
    if mcp_bin:
        command = mcp_bin
        args: list[str] = []
    else:
        command = sys.executable
        args = ["-m", "tabularium.mcp_server"]
    entry = {
        "command": command,
        "args": args,
        "env": {"TABULARIUM_SERVER_URL": server_url},
    }
    if client == "claude":
        return {"mcpServers": {"tabularium": entry}}
    if client == "codex":
        toml_args = json.dumps(args)
        return {
            "toml": (
                "[mcp_servers.tabularium]\n"
                f"command = {json.dumps(command)}\n"
                f"args = {toml_args}\n"
                f"env = {{ TABULARIUM_SERVER_URL = {json.dumps(server_url)} }}\n"
            ),
            "entry": entry,
        }
    return {"mcpServers": {"tabularium": entry}}


def init_workspace(
    root: Path = ROOT,
    server_url: str = DEFAULT_MEMORY_URL,
    create_token: bool = False,
) -> dict:
    root.mkdir(parents=True, mode=0o700, exist_ok=True)
    token_info = None
    if create_token:
        env_path = root / "server.env"
        token_info = generate_token(store_keychain=(sys.platform == "darwin"), env_file=env_path)
    sources = detect_sources()
    return {
        "initialized": True,
        "data_dir": str(root),
        "redact_ingest": REDACT_INGEST,
        "token": token_info,
        "detected_db_sources": len(sources["db_sources"]),
        "detected_file_sources": len(sources["file_sources"]),
        "mcp_config": build_mcp_snippet(server_url=server_url),
        "next_steps": [
            "tabularium run",
            "tabularium serve",
            "tabularium doctor --json",
        ],
    }
