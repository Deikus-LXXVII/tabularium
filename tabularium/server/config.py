"""Server runtime configuration via TABULARIUM_* environment variables."""

import os
import shutil
from dataclasses import dataclass, field
from pathlib import Path

from tabularium.config import ROOT


def _default_server_data_dir() -> Path:
    env_dir = os.environ.get("TABULARIUM_SERVER_DATA_DIR", "").strip()
    if env_dir:
        return Path(env_dir).expanduser()
    return ROOT / "server"


def _default_chunks_dir() -> Path:
    env_dir = os.environ.get("TABULARIUM_CHUNKS_DIR", "").strip()
    if env_dir:
        return Path(env_dir).expanduser()
    return ROOT / "sync" / "chunks"


def _default_rclone_bin() -> str:
    env_bin = os.environ.get("TABULARIUM_RCLONE_BIN", "").strip()
    if env_bin:
        return env_bin
    return shutil.which("rclone") or "rclone"


@dataclass(frozen=True)
class Settings:
    data_dir: Path = field(default_factory=_default_server_data_dir)
    chunks_dir_override: Path | None = field(
        default_factory=lambda: Path(os.environ["TABULARIUM_CHUNKS_DIR"]).expanduser()
        if os.environ.get("TABULARIUM_CHUNKS_DIR", "").strip()
        else None
    )
    model_name: str = field(default_factory=lambda: os.environ.get("TABULARIUM_MODEL", "google/embeddinggemma-300m"))
    onnx_repo: str = field(
        default_factory=lambda: os.environ.get("TABULARIUM_ONNX_REPO", "onnx-community/embeddinggemma-300m-ONNX")
    )
    onnx_file: str = field(
        default_factory=lambda: os.environ.get("TABULARIUM_ONNX_FILE", "onnx/model_quantized.onnx")
    )
    vector_dim: int = field(default_factory=lambda: int(os.environ.get("TABULARIUM_DIM", "512")))
    bind_host: str = field(default_factory=lambda: os.environ.get("TABULARIUM_HOST", "127.0.0.1"))
    bind_port: int = field(default_factory=lambda: int(os.environ.get("TABULARIUM_PORT", "8742")))
    rclone_bin: str = field(default_factory=_default_rclone_bin)
    rclone_config: str = field(default_factory=lambda: os.environ.get("TABULARIUM_RCLONE_CONFIG", "").strip())
    rclone_remote: str = field(default_factory=lambda: os.environ.get("TABULARIUM_RCLONE_REMOTE", "").strip())
    poll_interval_sec: int = field(default_factory=lambda: int(os.environ.get("TABULARIUM_POLL_SEC", "300")))
    embed_batch_size: int = field(default_factory=lambda: int(os.environ.get("TABULARIUM_BATCH_SIZE", "16")))
    infer_batch_size: int = field(default_factory=lambda: int(os.environ.get("TABULARIUM_INFER_BATCH_SIZE", "2")))
    checkpoint_every: int = field(default_factory=lambda: int(os.environ.get("TABULARIUM_CHECKPOINT_EVERY", "500")))
    ort_threads: int = field(default_factory=lambda: int(os.environ.get("TABULARIUM_ORT_THREADS", "2")))
    max_text_chars: int = field(default_factory=lambda: int(os.environ.get("TABULARIUM_MAX_TEXT_CHARS", "1800")))
    max_tokens: int = field(default_factory=lambda: int(os.environ.get("TABULARIUM_MAX_TOKENS", "512")))

    @property
    def chunks_dir(self) -> Path:
        if self.chunks_dir_override is not None:
            return self.chunks_dir_override
        local_sync = self.data_dir.parent / "sync" / "chunks"
        if local_sync.is_dir():
            return local_sync
        return self.data_dir / "chunks"

    @property
    def model_cache_dir(self) -> Path:
        return self.data_dir / "models"

    @property
    def db_path(self) -> Path:
        return self.data_dir / "memory.sqlite"

    @property
    def index_path(self) -> Path:
        return self.data_dir / "vectors.usearch"
