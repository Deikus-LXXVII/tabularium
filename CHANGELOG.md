# Changelog

## 0.1.2

- Accept legacy `MADELTA1` prefix-delta headers when reading and verifying migrated archives while writing `TBDELTA1` for new deltas.

## 0.1.1

- Skip `__pycache__`, `.git`, virtualenvs, bytecode, and binary files in `tabularium scan-secrets` to prevent false positives on compiled `.pyc` artifacts.

## 0.1.0

- Initial public MIT release of **Tabularium**.
- Ingest-time secret scrubbing across DB capture, text file archiving, chunk exports, and server ingestion.
- Multi-agent session archiver with zstd + delta compression and Python 3.11–3.14 compatibility.
- Hybrid vector (ONNX EmbeddingGemma 512d MRL INT8 + USearch HNSW) + SQLite FTS5 memory server supporting both local-directory and remote `rclone` modes.
- Distilled thread cards, project passports, extracted error-to-fix index, model/project benchmark telemetry, and weekly automated audit.
- 7-tool stdio MCP server (`tabularium-mcp`), macOS Keychain / Bearer token auth, `init` / `doctor` / `setup-mcp`, Docker & systemd deploy templates, and safe GitHub Releases self-updater.
