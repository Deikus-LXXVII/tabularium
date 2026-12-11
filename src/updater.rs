use crate::config::{REPO, VERSION};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn parse_version(tag: &str) -> Option<(u64, u64, u64)> {
    let trimmed = tag.trim();
    let core = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn repo() -> String {
    let custom = crate::config::env_str("TABULARIUM_REPO");
    if custom.is_empty() {
        REPO.to_string()
    } else {
        custom
    }
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .http_status_as_error(false)
        .user_agent(format!("tabularium/{VERSION}"))
        .build()
        .into()
}

pub fn fetch_latest_release(repo: &str) -> Result<Value> {
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let mut response = agent()
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|err| anyhow!("GitHub API unreachable: {err}"))?;
    let status = response.status().as_u16();
    if status == 404 {
        return Ok(json!({"tag": null, "status": "no_releases_published"}));
    }
    if status >= 400 {
        bail!("GitHub API HTTP {status}");
    }
    let data: Value = serde_json::from_str(&response.body_mut().read_to_string()?)?;
    let tag = data["tag_name"].as_str().unwrap_or("").trim().to_string();
    Ok(json!({
        "tag": tag,
        "version": tag.trim_start_matches('v'),
        "html_url": data["html_url"].as_str().unwrap_or(""),
        "published_at": data["published_at"].as_str().unwrap_or(""),
        "assets": data["assets"].clone(),
    }))
}

pub fn check_for_update() -> Result<Value> {
    let repo = repo();
    let latest = fetch_latest_release(&repo)?;
    let latest_tag = latest["tag"].as_str().unwrap_or("").to_string();
    let available = match (parse_version(VERSION), parse_version(&latest_tag)) {
        (Some(current), Some(newer)) => newer > current,
        _ => false,
    };
    Ok(json!({
        "repo": repo,
        "current_version": VERSION,
        "latest_tag": latest["tag"],
        "latest_version": latest["version"],
        "update_available": available,
        "html_url": latest["html_url"],
        "published_at": latest["published_at"],
        "asset": asset_name(),
        "status": latest.get("status").cloned().unwrap_or(json!("ok")),
    }))
}

pub fn asset_name() -> String {
    format!("tabularium-{}-{}.tar.gz", std::env::consts::OS, std::env::consts::ARCH)
}

fn download(url: &str) -> Result<Vec<u8>> {
    let mut response = agent().get(url).call().map_err(|err| anyhow!("download failed: {err}"))?;
    if response.status().as_u16() >= 400 {
        bail!("download {url}: HTTP {}", response.status().as_u16());
    }
    Ok(response.body_mut().with_config().limit(512 * 1024 * 1024).read_to_vec()?)
}

fn expected_sha(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let digest = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        (name == asset).then(|| digest.to_lowercase())
    })
}

pub fn is_safe_tar_member(entry: &str) -> bool {
    let trimmed = entry.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.starts_with('\\') || trimmed.contains('\0') {
        return false;
    }
    let mut has_normal = false;
    for component in Path::new(trimmed).components() {
        match component {
            std::path::Component::Normal(_) => has_normal = true,
            std::path::Component::CurDir => {}
            _ => return false,
        }
    }
    has_normal
}

fn find_safe_binary_member(tarball: &Path) -> Result<String> {
    let listed = std::process::Command::new("tar").arg("-tzf").arg(tarball).output()?;
    if !listed.status.success() {
        bail!("tar listing failed");
    }
    let stdout = String::from_utf8_lossy(&listed.stdout);
    let mut candidate: Option<String> = None;
    for raw_line in stdout.lines() {
        let entry = raw_line.trim();
        if entry.is_empty() {
            continue;
        }
        if !is_safe_tar_member(entry) {
            bail!("refusing unsafe tar archive entry: {entry}");
        }
        let is_binary = Path::new(entry).file_name().is_some_and(|n| n == "tabularium");
        if is_binary && candidate.is_none() {
            candidate = Some(entry.to_string());
        }
    }
    candidate.ok_or_else(|| anyhow!("release archive has no tabularium binary"))
}

fn replace_binary(archive: &[u8]) -> Result<PathBuf> {
    let current = std::env::current_exe()?;
    let current = fs::canonicalize(&current).unwrap_or(current);
    let dir = current.parent().ok_or_else(|| anyhow!("cannot resolve install directory"))?;
    let staging = dir.join(format!(".tabularium-update-{}", std::process::id()));
    fs::create_dir_all(&staging)?;
    let tarball = staging.join("release.tar.gz");
    fs::write(&tarball, archive)?;
    let member = match find_safe_binary_member(&tarball) {
        Ok(member) => member,
        Err(err) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(err);
        }
    };
    let status = std::process::Command::new("tar")
        .arg("-xzf")
        .arg(&tarball)
        .arg("-C")
        .arg(&staging)
        .arg("--")
        .arg(&member)
        .status()?;
    if !status.success() {
        let _ = fs::remove_dir_all(&staging);
        bail!("tar extraction failed");
    }
    let extracted = staging.join(&member);
    let meta = fs::symlink_metadata(&extracted)?;
    if !meta.file_type().is_file() {
        let _ = fs::remove_dir_all(&staging);
        bail!("extracted release target is not a regular file");
    }
    let version = std::process::Command::new(&extracted).arg("--version").output()?;
    if !version.status.success() {
        let _ = fs::remove_dir_all(&staging);
        bail!("downloaded binary does not run on this machine");
    }
    let swap = dir.join(".tabularium.new");
    fs::copy(&extracted, &swap)?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&swap, fs::Permissions::from_mode(0o755))?;
    fs::rename(&swap, &current)?;
    let _ = fs::remove_dir_all(&staging);
    Ok(current)
}

pub fn apply_update(dry_run: bool) -> Result<Value> {
    let info = check_for_update()?;
    if !info["update_available"].as_bool().unwrap_or(false) {
        let mut out = info;
        out["action"] = json!("up_to_date");
        return Ok(out);
    }
    if dry_run {
        let mut out = info;
        out["action"] = json!("dry_run_available");
        return Ok(out);
    }
    let tag = info["latest_tag"].as_str().unwrap_or("").to_string();
    let repo = repo();
    let asset = asset_name();
    let base = format!("https://github.com/{repo}/releases/download/{tag}");
    let sums = String::from_utf8(download(&format!("{base}/sha256sums.txt"))?)?;
    let expected = expected_sha(&sums, &asset).ok_or_else(|| anyhow!("{asset} is not listed in sha256sums.txt"))?;
    let archive = download(&format!("{base}/{asset}"))?;
    let actual = hex::encode(Sha256::digest(&archive));
    if actual != expected {
        bail!("checksum mismatch for {asset}");
    }
    let path = replace_binary(&archive)?;
    let mut out = info;
    out["action"] = json!("updated_binary");
    out["binary"] = json!(path.to_string_lossy());
    out["tag"] = json!(tag);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_matches_python() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert!(parse_version("v0.2.0") > parse_version("0.1.0"));
        assert_eq!(parse_version("1.0.0-rc1"), Some((1, 0, 0)));
        assert_eq!(parse_version("nope"), None);
        assert_eq!(expected_sha("abc  tabularium-macos-aarch64.tar.gz\n", "tabularium-macos-aarch64.tar.gz"), Some("abc".into()));
    }

    #[test]
    fn tar_member_validator_blocks_traversal_and_absolute_paths() {
        assert!(is_safe_tar_member("tabularium"));
        assert!(is_safe_tar_member("./tabularium"));
        assert!(is_safe_tar_member("bin/tabularium"));
        assert!(!is_safe_tar_member("../outside"));
        assert!(!is_safe_tar_member("a/../tabularium"));
        assert!(!is_safe_tar_member("/usr/local/bin/tabularium"));
        assert!(!is_safe_tar_member(""));
    }
}
