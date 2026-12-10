"""Background service installer for macOS launchd and Linux systemd user units."""

import os
import plistlib
import shutil
import subprocess
import sys
from pathlib import Path

from tabularium.config import DEFAULT_REMOTE, HOME, INTERVAL, LAUNCHD_LABEL, ROOT, UPDATE_LABEL


def plist_path(label: str = LAUNCHD_LABEL) -> Path:
    return HOME / "Library/LaunchAgents" / f"{label}.plist"


def _resolve_cli_argv(subcommand: list[str]) -> list[str]:
    exe = shutil.which("tabularium")
    if exe:
        return [exe, *subcommand]
    return [sys.executable, "-m", "tabularium.cli", *subcommand]


def install_service(
    root: Path = ROOT,
    remote: str = DEFAULT_REMOTE,
    thin_mode: bool = False,
    interval: int = INTERVAL,
) -> Path:
    if sys.platform == "darwin":
        return _install_launchd(root=root, remote=remote, thin_mode=thin_mode, interval=interval)
    return _install_systemd_user(root=root, remote=remote, thin_mode=thin_mode, interval=interval)


def _install_launchd(root: Path, remote: str, thin_mode: bool, interval: int) -> Path:
    log_path = HOME / "Library/Logs/tabularium.log"
    env_vars = {
        "TABULARIUM_DATA_DIR": str(root),
        "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
    }
    if remote:
        env_vars["TABULARIUM_REMOTE"] = remote
    if thin_mode:
        env_vars["TABULARIUM_THIN_MODE"] = "1"
    plist = {
        "Label": LAUNCHD_LABEL,
        "ProgramArguments": _resolve_cli_argv(["run"]),
        "StartInterval": max(60, int(interval)),
        "RunAtLoad": True,
        "Nice": 15,
        "ProcessType": "Background",
        "LowPriorityIO": True,
        "StandardOutPath": str(log_path),
        "StandardErrorPath": str(log_path),
        "EnvironmentVariables": env_vars,
    }
    plist_file = plist_path(LAUNCHD_LABEL)
    plist_file.parent.mkdir(parents=True, exist_ok=True)
    plist_file.write_bytes(plistlib.dumps(plist))
    domain = f"gui/{os.getuid()}"
    subprocess.run(["launchctl", "bootout", f"{domain}/{LAUNCHD_LABEL}"], capture_output=True)
    subprocess.run(["launchctl", "bootstrap", domain, str(plist_file)], check=True)
    return plist_file


def _systemd_escape(value: str) -> str:
    return value.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%").replace("$", "$$")


def _systemd_exec(argv: list[str]) -> str:
    return " ".join(f'"{_systemd_escape(arg)}"' for arg in argv)


def _install_systemd_user(root: Path, remote: str, thin_mode: bool, interval: int) -> Path:
    unit_dir = HOME / ".config/systemd/user"
    unit_dir.mkdir(parents=True, exist_ok=True)
    exec_cmd = _systemd_exec(_resolve_cli_argv(["run"]))
    env_lines = [f'Environment="TABULARIUM_DATA_DIR={_systemd_escape(str(root))}"']
    if remote:
        env_lines.append(f'Environment="TABULARIUM_REMOTE={_systemd_escape(remote)}"')
    if thin_mode:
        env_lines.append('Environment="TABULARIUM_THIN_MODE=1"')
    service_path = unit_dir / "tabularium-archive.service"
    timer_path = unit_dir / "tabularium-archive.timer"
    service_path.write_text(
        "[Unit]\n"
        "Description=Tabularium Session Archive Snapshot\n\n"
        "[Service]\n"
        "Type=oneshot\n"
        + "\n".join(env_lines)
        + f"\nExecStart={exec_cmd}\nNice=15\nIOSchedulingClass=best-effort\nIOSchedulingPriority=7\n",
        encoding="utf-8",
    )
    timer_path.write_text(
        "[Unit]\n"
        "Description=Run Tabularium Archive Periodically\n\n"
        "[Timer]\n"
        f"OnBootSec=1min\nOnUnitActiveSec={max(60, int(interval))}s\nPersistent=true\n\n"
        "[Install]\n"
        "WantedBy=timers.target\n",
        encoding="utf-8",
    )
    subprocess.run(["systemctl", "--user", "daemon-reload"], capture_output=True)
    subprocess.run(["systemctl", "--user", "enable", "--now", "tabularium-archive.timer"], check=True)
    return timer_path


def uninstall_service() -> None:
    if sys.platform == "darwin":
        subprocess.run(["launchctl", "bootout", f"gui/{os.getuid()}/{LAUNCHD_LABEL}"], capture_output=True)
        plist_path(LAUNCHD_LABEL).unlink(missing_ok=True)
        return
    subprocess.run(["systemctl", "--user", "disable", "--now", "tabularium-archive.timer"], capture_output=True)
    unit_dir = HOME / ".config/systemd/user"
    (unit_dir / "tabularium-archive.timer").unlink(missing_ok=True)
    (unit_dir / "tabularium-archive.service").unlink(missing_ok=True)
    subprocess.run(["systemctl", "--user", "daemon-reload"], capture_output=True)


def install_auto_update(interval_hours: int = 24) -> Path:
    interval_sec = max(3600, int(interval_hours) * 3600)
    if sys.platform == "darwin":
        log_path = HOME / "Library/Logs/tabularium-update.log"
        plist = {
            "Label": UPDATE_LABEL,
            "ProgramArguments": _resolve_cli_argv(["update", "--yes"]),
            "StartInterval": interval_sec,
            "RunAtLoad": False,
            "Nice": 15,
            "StandardOutPath": str(log_path),
            "StandardErrorPath": str(log_path),
            "EnvironmentVariables": {"PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"},
        }
        plist_file = plist_path(UPDATE_LABEL)
        plist_file.parent.mkdir(parents=True, exist_ok=True)
        plist_file.write_bytes(plistlib.dumps(plist))
        domain = f"gui/{os.getuid()}"
        subprocess.run(["launchctl", "bootout", f"{domain}/{UPDATE_LABEL}"], capture_output=True)
        subprocess.run(["launchctl", "bootstrap", domain, str(plist_file)], check=True)
        return plist_file
    unit_dir = HOME / ".config/systemd/user"
    unit_dir.mkdir(parents=True, exist_ok=True)
    exec_cmd = _systemd_exec(_resolve_cli_argv(["update", "--yes"]))
    service_path = unit_dir / "tabularium-update.service"
    timer_path = unit_dir / "tabularium-update.timer"
    service_path.write_text(
        "[Unit]\nDescription=Tabularium Auto-Update\n\n[Service]\nType=oneshot\n"
        f"ExecStart={exec_cmd}\nNice=15\n",
        encoding="utf-8",
    )
    timer_path.write_text(
        "[Unit]\nDescription=Run Tabularium Auto-Update Daily\n\n[Timer]\n"
        f"OnBootSec=15min\nOnUnitActiveSec={interval_sec}s\nPersistent=true\n\n"
        "[Install]\nWantedBy=timers.target\n",
        encoding="utf-8",
    )
    subprocess.run(["systemctl", "--user", "daemon-reload"], capture_output=True)
    subprocess.run(["systemctl", "--user", "enable", "--now", "tabularium-update.timer"], check=True)
    return timer_path


def uninstall_auto_update() -> None:
    if sys.platform == "darwin":
        subprocess.run(["launchctl", "bootout", f"gui/{os.getuid()}/{UPDATE_LABEL}"], capture_output=True)
        plist_path(UPDATE_LABEL).unlink(missing_ok=True)
        return
    subprocess.run(["systemctl", "--user", "disable", "--now", "tabularium-update.timer"], capture_output=True)
    unit_dir = HOME / ".config/systemd/user"
    (unit_dir / "tabularium-update.timer").unlink(missing_ok=True)
    (unit_dir / "tabularium-update.service").unlink(missing_ok=True)
    subprocess.run(["systemctl", "--user", "daemon-reload"], capture_output=True)
