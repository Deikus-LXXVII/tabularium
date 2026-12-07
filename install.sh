#!/usr/bin/env bash
set -euo pipefail

MODE="base"
WITH_TOKEN=0
INSTALL_SERVICE=0

for arg in "$@"; do
  case "$arg" in
    --server) MODE="server" ;;
    --with-token) WITH_TOKEN=1 ;;
    --install-service) INSTALL_SERVICE=1 ;;
    -h|--help)
      echo "Usage: ./install.sh [--server] [--with-token] [--install-service]"
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      echo "Usage: ./install.sh [--server] [--with-token] [--install-service]" >&2
      exit 2
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
VENV_DIR="${TABULARIUM_VENV:-$HOME/.local/share/tabularium-venv}"
BIN_DIR="$HOME/.local/bin"

mkdir -p "$BIN_DIR"

if command -v uv >/dev/null 2>&1; then
  uv venv --allow-existing "$VENV_DIR"
  if [ "$MODE" = "server" ]; then
    uv pip install --python "$VENV_DIR/bin/python" -e "${SCRIPT_DIR}[server]"
  else
    uv pip install --python "$VENV_DIR/bin/python" -e "${SCRIPT_DIR}"
  fi
else
  PYTHON_BIN="${PYTHON:-python3}"
  "$PYTHON_BIN" -m venv "$VENV_DIR"
  "$VENV_DIR/bin/pip" install --upgrade pip >/dev/null
  if [ "$MODE" = "server" ]; then
    "$VENV_DIR/bin/pip" install -e "${SCRIPT_DIR}[server]"
  else
    "$VENV_DIR/bin/pip" install -e "${SCRIPT_DIR}"
  fi
fi

for cmd in tabularium tabularium-mcp tabularium-server tabularium-audit; do
  if [ -x "$VENV_DIR/bin/$cmd" ]; then
    ln -sf "$VENV_DIR/bin/$cmd" "$BIN_DIR/$cmd"
  fi
done

if [ "$WITH_TOKEN" -eq 1 ]; then
  "$BIN_DIR/tabularium" init --with-token
else
  "$BIN_DIR/tabularium" init
fi

if [ "$INSTALL_SERVICE" -eq 1 ]; then
  "$BIN_DIR/tabularium" install
fi

"$BIN_DIR/tabularium" doctor
