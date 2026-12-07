"""Safe self-updater checking GitHub Releases and upgrading to the verified release tag."""

import json
import re
import shutil
import subprocess
import sys
import urllib.error
import urllib.request
from pathlib import Path

from tabularium import __repo__, __version__

SEMVER_RE = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)(?:[-+].*)?$")


def parse_version(tag: str) -> tuple[int, int, int] | None:
    match = SEMVER_RE.match((tag or "").strip())
    if not match:
        return None
    return (int(match.group(1)), int(match.group(2)), int(match.group(3)))


def fetch_latest_release(repo: str = __repo__, timeout: int = 10) -> dict:
    url = f"https://api.github.com/repos/{repo}/releases/latest"
    req = urllib.request.Request(
        url,
        headers={
            "Accept": "application/vnd.github+json",
            "User-Agent": f"tabularium/{__version__}",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            data = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        if exc.code == 404:
            return {"tag": None, "status": "no_releases_published"}
        raise RuntimeError(f"GitHub API HTTP {exc.code}") from exc
    except urllib.error.URLError as exc:
        raise RuntimeError(f"GitHub API unreachable: {exc.reason}") from exc
    tag = str(data.get("tag_name") or "").strip()
    return {
        "tag": tag,
        "version": tag.lstrip("v"),
        "html_url": data.get("html_url") or "",
        "published_at": data.get("published_at") or "",
    }


def check_for_update(repo: str = __repo__, current_version: str = __version__) -> dict:
    latest = fetch_latest_release(repo=repo)
    latest_tag = latest.get("tag")
    cur_tuple = parse_version(current_version)
    new_tuple = parse_version(latest_tag or "")
    update_available = bool(cur_tuple and new_tuple and new_tuple > cur_tuple)
    return {
        "repo": repo,
        "current_version": current_version,
        "latest_tag": latest_tag,
        "latest_version": latest.get("version"),
        "update_available": update_available,
        "html_url": latest.get("html_url", ""),
        "published_at": latest.get("published_at", ""),
        "status": latest.get("status", "ok"),
    }


def _find_git_checkout() -> Path | None:
    pkg_root = Path(__file__).resolve().parent.parent
    if (pkg_root / ".git").exists():
        return pkg_root
    return None


def _run_pkg_install(args: list[str], timeout: int = 180) -> None:
    has_pip = subprocess.run(
        [sys.executable, "-m", "pip", "--version"],
        capture_output=True,
        timeout=15,
    ).returncode == 0
    if has_pip:
        cmd = [sys.executable, "-m", "pip", "install", "--upgrade", *args]
    else:
        uv_bin = shutil.which("uv")
        if not uv_bin:
            raise RuntimeError("neither pip nor uv is available in this environment")
        cmd = [uv_bin, "pip", "install", "--python", sys.executable, "--upgrade", *args]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    if proc.returncode != 0:
        raise RuntimeError(f"package install failed: {proc.stderr.strip()[:300]}")


def apply_update(
    repo: str = __repo__,
    dry_run: bool = False,
    extras: str = "",
) -> dict:
    info = check_for_update(repo=repo)
    if not info["update_available"] or not info["latest_tag"]:
        return {**info, "action": "up_to_date"}
    if dry_run:
        return {**info, "action": "dry_run_available"}

    tag = info["latest_tag"]
    checkout = _find_git_checkout()
    if checkout is not None:
        status = subprocess.run(
            ["git", "-C", str(checkout), "status", "--porcelain"],
            capture_output=True,
            text=True,
            timeout=15,
        )
        if status.returncode != 0:
            raise RuntimeError(f"git status failed: {status.stderr.strip()}")
        if status.stdout.strip():
            raise RuntimeError("refusing to auto-update dirty git checkout; commit or stash local edits first")
        prev_ref = subprocess.run(
            ["git", "-C", str(checkout), "rev-parse", "HEAD"],
            capture_output=True,
            text=True,
            check=True,
            timeout=15,
        ).stdout.strip()
        fetch = subprocess.run(
            ["git", "-C", str(checkout), "fetch", "--tags", "origin", tag],
            capture_output=True,
            text=True,
            timeout=60,
        )
        if fetch.returncode != 0:
            raise RuntimeError(f"git fetch tag {tag} failed: {fetch.stderr.strip()[:300]}")
        ff = subprocess.run(
            ["git", "-C", str(checkout), "merge", "--ff-only", tag],
            capture_output=True,
            text=True,
            timeout=30,
        )
        if ff.returncode != 0:
            raise RuntimeError(f"git fast-forward to {tag} failed: {ff.stderr.strip()[:300]}")
        spec = f"{checkout}[{extras}]" if extras else str(checkout)
        try:
            _run_pkg_install(["-e", spec], timeout=180)
        except Exception:
            subprocess.run(["git", "-C", str(checkout), "reset", "--hard", prev_ref], capture_output=True, timeout=30)
            raise
        return {**info, "action": "updated_git", "checkout": str(checkout), "tag": tag}

    target = f"tabularium[{extras}] @ git+https://github.com/{repo}.git@{tag}" if extras else f"git+https://github.com/{repo}.git@{tag}"
    _run_pkg_install([target], timeout=180)
    return {**info, "action": "updated_pip", "tag": tag}
