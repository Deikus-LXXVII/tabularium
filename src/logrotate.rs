use crate::config::{self, LOG_ROTATE_BYTES};
use anyhow::Result;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

pub fn default_log_path() -> Option<PathBuf> {
    let custom = config::env_str("TABULARIUM_LOG_FILE");
    if !custom.is_empty() {
        return Some(config::expand_user(&custom));
    }
    if cfg!(target_os = "macos") {
        return Some(config::home().join("Library/Logs/tabularium.log"));
    }
    None
}

pub fn rotate_if_needed(path: &Path, max_bytes: u64) -> Result<bool> {
    let Ok(meta) = fs::metadata(path) else { return Ok(false) };
    if meta.len() <= max_bytes {
        return Ok(false);
    }
    let backup = PathBuf::from(format!("{}.1", path.display()));
    fs::copy(path, &backup)?;
    OpenOptions::new().write(true).open(path)?.set_len(0)?;
    Ok(true)
}

pub fn rotate_default() {
    if let Some(path) = default_log_path() {
        if let Err(err) = rotate_if_needed(&path, LOG_ROTATE_BYTES) {
            eprintln!("log rotation {}: {err}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::rotate_if_needed;

    #[test]
    fn rotates_only_above_limit() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("t.log");
        std::fs::write(&log, vec![b'x'; 20]).unwrap();
        assert!(!rotate_if_needed(&log, 64).unwrap());
        assert!(rotate_if_needed(&log, 10).unwrap());
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 0);
        assert_eq!(std::fs::metadata(dir.path().join("t.log.1")).unwrap().len(), 20);
    }
}
