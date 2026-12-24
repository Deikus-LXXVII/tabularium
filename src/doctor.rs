use crate::client;
use crate::cloud::which;
use crate::config::{self, VERSION};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub fn detect_sources() -> Value {
    let files: Vec<Value> = config::file_sources()
        .into_iter()
        .filter(|s| s.root.is_dir())
        .map(|s| json!({"name": s.name, "path": s.root.to_string_lossy()}))
        .collect();
    let dbs: Vec<Value> = config::db_sources()
        .into_iter()
        .filter(|s| s.path.is_file())
        .map(|s| json!({"name": s.name, "path": s.path.to_string_lossy()}))
        .collect();
    json!({"file_sources": files, "db_sources": dbs})
}

fn names(value: &Value, key: &str) -> Vec<Value> {
    value[key].as_array().map(|items| items.iter().map(|i| i["name"].clone()).collect()).unwrap_or_default()
}

pub fn server_features() -> Value {
    json!({
        "onnx_runtime": cfg!(feature = "server"),
        "usearch": cfg!(feature = "server"),
        "tokenizers": cfg!(feature = "server"),
        "sqlite_fts5": true,
    })
}

pub fn run_doctor(root: &Path, server_url: &str) -> Value {
    let sources = detect_sources();
    let (health, health_error) = match client::memory_health(server_url, 3) {
        Ok(value) => (value, Value::Null),
        Err(err) => (Value::Null, json!(err.to_string())),
    };
    let mut all_names = names(&sources, "db_sources");
    all_names.extend(names(&sources, "file_sources"));
    json!({
        "version": VERSION,
        "runtime": "rust",
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "data_dir": root.to_string_lossy(),
        "data_dir_exists": root.is_dir(),
        "redact_ingest": config::redact_ingest(),
        "fsync": *config::FSYNC_FILES,
        "server_url": server_url,
        "server_reachable": !health.is_null(),
        "server_health": health,
        "server_error": health_error,
        "token_configured": !client::resolve_memory_token(false).is_empty(),
        "rclone": which("rclone").map(|p| p.to_string_lossy().to_string()),
        "server_deps_ready": cfg!(feature = "server"),
        "server_deps": server_features(),
        "detected_sources": {
            "files": sources["file_sources"].as_array().map(Vec::len).unwrap_or(0),
            "dbs": sources["db_sources"].as_array().map(Vec::len).unwrap_or(0),
            "names": all_names,
        },
    })
}

fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(base64_url(&bytes))
}

fn base64_url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        let symbols = chunk.len() + 1;
        for i in 0..symbols {
            out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

pub fn generate_token(store_keychain: bool, env_file: Option<&Path>, force: bool) -> Result<Value> {
    if let Some(path) = env_file {
        if path.exists() && !force {
            return Ok(json!({"generated": false, "stored": [path.to_string_lossy()], "note": "existing server.env preserved"}));
        }
    }
    let generated_credential = random_token()?;
    let mut stored = Vec::new();
    if store_keychain && cfg!(target_os = "macos") {
        let account = std::env::var("USER").unwrap_or_else(|_| "tabularium".into());
        let status = std::process::Command::new("security")
            .args(["add-generic-password", "-U", "-s", &config::keychain_service(), "-a", &account, "-w", &generated_credential])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .status()?;
        if !status.success() {
            bail!("security add-generic-password failed");
        }
        stored.push(json!(format!("macos-keychain:{}", config::keychain_service())));
    }
    if let Some(path) = env_file {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        writeln!(file, "TABULARIUM_TOKEN={generated_credential}")?;
        stored.push(json!(path.to_string_lossy()));
    }
    Ok(json!({"generated": true, "stored": stored}))
}

pub fn mcp_binary() -> PathBuf {
    if let Some(found) = which("tabularium-mcp") {
        return found;
    }
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("tabularium"))
}

pub fn build_mcp_snippet(server_url: &str, client: &str) -> Value {
    let binary = mcp_binary();
    let is_mcp_alias = binary.file_name().is_some_and(|n| n == "tabularium-mcp");
    let args: Vec<&str> = if is_mcp_alias { vec![] } else { vec!["mcp"] };
    let entry = json!({
        "command": binary.to_string_lossy(),
        "args": args,
        "env": {"TABULARIUM_SERVER_URL": server_url},
    });
    if client == "codex" {
        let toml = format!(
            "[mcp_servers.tabularium]\ncommand = {}\nargs = {}\nenv = {{ TABULARIUM_SERVER_URL = {} }}\n",
            crate::pyjson::ascii_str(&binary.to_string_lossy()),
            crate::pyjson::spaced(&json!(args)),
            crate::pyjson::ascii_str(server_url)
        );
        return json!({"toml": toml, "entry": entry});
    }
    json!({"mcpServers": {"tabularium": entry}})
}

pub fn init_workspace(root: &Path, server_url: &str, create_token: bool) -> Result<Value> {
    crate::storage::create_private_dir(root)?;
    let token = if create_token {
        generate_token(cfg!(target_os = "macos"), Some(&root.join("server.env")), false)?
    } else {
        Value::Null
    };
    let sources = detect_sources();
    Ok(json!({
        "initialized": true,
        "data_dir": root.to_string_lossy(),
        "redact_ingest": config::redact_ingest(),
        "token": token,
        "detected_db_sources": sources["db_sources"].as_array().map(Vec::len).unwrap_or(0),
        "detected_file_sources": sources["file_sources"].as_array().map(Vec::len).unwrap_or(0),
        "mcp_config": build_mcp_snippet(server_url, "generic"),
        "next_steps": ["tabularium run", "tabularium install", "tabularium doctor"],
    }))
}

#[cfg(test)]
mod tests {
    use super::base64_url;

    #[test]
    fn base64_url_matches_reference() {
        assert_eq!(base64_url(b"\xfb\xff"), "-_8");
        assert_eq!(base64_url(b"hello"), "aGVsbG8");
    }
}
