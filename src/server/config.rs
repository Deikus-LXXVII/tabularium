use crate::cloud::which;
use crate::config::{env_str, expand_user, root};
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Settings {
    pub data_dir: PathBuf,
    pub chunks_dir_override: Option<PathBuf>,
    pub model_name: String,
    pub onnx_repo: String,
    pub onnx_file: String,
    pub vector_dim: usize,
    pub bind_host: String,
    pub bind_port: u16,
    pub rclone_bin: String,
    pub rclone_config: String,
    pub rclone_remote: String,
    pub poll_interval_sec: u64,
    pub embed_batch_size: usize,
    pub infer_batch_size: usize,
    pub checkpoint_every: usize,
    pub ort_threads: usize,
    pub max_text_chars: usize,
    pub max_tokens: usize,
    pub http_threads: usize,
}

fn env_or(key: &str, default: &str) -> String {
    let value = env_str(key);
    if value.is_empty() {
        default.to_string()
    } else {
        value
    }
}

fn env_num<T: std::str::FromStr>(key: &str, default: T) -> T {
    env_str(key).parse().unwrap_or(default)
}

impl Settings {
    pub fn from_env() -> Self {
        let data_dir = match env_str("TABULARIUM_SERVER_DATA_DIR") {
            dir if dir.is_empty() => root().join("server"),
            dir => expand_user(&dir),
        };
        let chunks = env_str("TABULARIUM_CHUNKS_DIR");
        let rclone_bin = match env_str("TABULARIUM_RCLONE_BIN") {
            bin if bin.is_empty() => which("rclone").map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| "rclone".into()),
            bin => bin,
        };
        Self {
            data_dir,
            chunks_dir_override: (!chunks.is_empty()).then(|| expand_user(&chunks)),
            model_name: env_or("TABULARIUM_MODEL", "google/embeddinggemma-300m"),
            onnx_repo: env_or("TABULARIUM_ONNX_REPO", "onnx-community/embeddinggemma-300m-ONNX"),
            onnx_file: env_or("TABULARIUM_ONNX_FILE", "onnx/model_quantized.onnx"),
            vector_dim: env_num("TABULARIUM_DIM", 512),
            bind_host: env_or("TABULARIUM_HOST", "127.0.0.1"),
            bind_port: env_num("TABULARIUM_PORT", 8742),
            rclone_bin,
            rclone_config: env_str("TABULARIUM_RCLONE_CONFIG"),
            rclone_remote: env_str("TABULARIUM_RCLONE_REMOTE"),
            poll_interval_sec: env_num("TABULARIUM_POLL_SEC", 300),
            embed_batch_size: env_num("TABULARIUM_BATCH_SIZE", 16),
            infer_batch_size: env_num("TABULARIUM_INFER_BATCH_SIZE", 2),
            checkpoint_every: env_num("TABULARIUM_CHECKPOINT_EVERY", 500),
            ort_threads: env_num("TABULARIUM_ORT_THREADS", 2),
            max_text_chars: env_num("TABULARIUM_MAX_TEXT_CHARS", 1800),
            max_tokens: env_num("TABULARIUM_MAX_TOKENS", 512),
            http_threads: env_num("TABULARIUM_HTTP_THREADS", 8),
        }
    }

    pub fn chunks_dir(&self) -> PathBuf {
        if let Some(dir) = &self.chunks_dir_override {
            return dir.clone();
        }
        let local_sync = self.data_dir.parent().map(|p| p.join("sync").join("chunks"));
        match local_sync {
            Some(dir) if dir.is_dir() => dir,
            _ => self.data_dir.join("chunks"),
        }
    }

    pub fn model_cache_dir(&self) -> PathBuf {
        self.data_dir.join("models")
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("memory.sqlite")
    }

    pub fn index_path(&self) -> PathBuf {
        self.data_dir.join("vectors.usearch")
    }

    pub fn concurrent_searches(&self) -> usize {
        self.http_threads.max(1) * self.bind_hosts().len() + 1
    }

    pub fn bind_hosts(&self) -> Vec<String> {
        let hosts: Vec<String> =
            self.bind_host.split(',').map(|h| h.trim().to_string()).filter(|h| !h.is_empty()).collect();
        if hosts.is_empty() {
            vec!["127.0.0.1".into()]
        } else {
            hosts
        }
    }
}
