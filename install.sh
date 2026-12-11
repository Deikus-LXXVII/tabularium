#!/usr/bin/env bash
set -euo pipefail

REPO="${TABULARIUM_REPO:-Deikus-LXXVII/tabularium}"
MODE="client"
FROM_SOURCE=0
WITH_TOKEN=0
INSTALL_SERVICE=0
BIN_DIR="${TABULARIUM_BIN_DIR:-$HOME/.local/bin}"
VERSION="${TABULARIUM_VERSION:-latest}"

usage() {
  echo "Usage: ./install.sh [--server] [--from-source] [--with-token] [--install-service] [--bin-dir DIR] [--version vX.Y.Z]"
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --server) MODE="server" ;;
    --from-source) FROM_SOURCE=1 ;;
    --with-token) WITH_TOKEN=1 ;;
    --install-service) INSTALL_SERVICE=1 ;;
    --bin-dir) shift; BIN_DIR="$1" ;;
    --version) shift; VERSION="$1" ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
  shift
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
mkdir -p "$BIN_DIR"

detect_asset() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Darwin) os="macos" ;;
    Linux) os="linux" ;;
    *) echo "unsupported OS: $os" >&2; return 1 ;;
  esac
  case "$arch" in
    arm64|aarch64) arch="aarch64" ;;
    x86_64|amd64) arch="x86_64" ;;
    *) echo "unsupported architecture: $arch" >&2; return 1 ;;
  esac
  echo "tabularium-${os}-${arch}.tar.gz"
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

install_binary() {
  local source="$1"
  install -m 0755 "$source" "$BIN_DIR/tabularium"
  for alias in tabularium-mcp tabularium-server tabularium-audit; do
    ln -sf "$BIN_DIR/tabularium" "$BIN_DIR/$alias"
  done
}

build_from_source() {
  if ! command -v cargo >/dev/null 2>&1; then
    echo "cargo not found; install Rust from https://rustup.rs or drop --from-source" >&2
    exit 1
  fi
  local features=()
  if [ "$MODE" = "server" ]; then
    features=(--features server)
  fi
  (cd "$SCRIPT_DIR" && CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-3}" cargo build --release --locked "${features[@]}")
  install_binary "$SCRIPT_DIR/target/release/tabularium"
}

download_release() {
  local asset base tmp expected actual
  asset="$(detect_asset)"
  if [ "$VERSION" = "latest" ]; then
    base="https://github.com/${REPO}/releases/latest/download"
  else
    base="https://github.com/${REPO}/releases/download/${VERSION}"
  fi
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  curl -fsSL "${base}/${asset}" -o "$tmp/$asset"
  curl -fsSL "${base}/sha256sums.txt" -o "$tmp/sha256sums.txt"
  expected="$(awk -v name="$asset" '$2 == name || $2 == "*"name {print $1}' "$tmp/sha256sums.txt")"
  actual="$(sha256_of "$tmp/$asset")"
  if [ -z "$expected" ] || [ "$expected" != "$actual" ]; then
    echo "checksum mismatch for $asset" >&2
    exit 1
  fi
  while IFS= read -r member; do
    case "$member" in
      /*|*../*|*/..|..|\\*)
        echo "refusing unsafe archive entry: $member" >&2
        exit 1
        ;;
    esac
  done < <(tar -tzf "$tmp/$asset")
  tar -xzf "$tmp/$asset" -C "$tmp" -- tabularium
  if [ -L "$tmp/tabularium" ] || [ ! -f "$tmp/tabularium" ]; then
    echo "extracted binary is missing or not a regular file" >&2
    exit 1
  fi
  install_binary "$tmp/tabularium"
}

if [ "$FROM_SOURCE" -eq 1 ] || { [ -f "$SCRIPT_DIR/Cargo.toml" ] && command -v cargo >/dev/null 2>&1; }; then
  build_from_source
else
  download_release
fi

if [ "$MODE" = "server" ] && ! "$BIN_DIR/tabularium" doctor | grep -q '"server_deps_ready": true'; then
  echo "warning: this binary has no memory server; rebuild with --from-source --server on the server host" >&2
fi

if [ "$WITH_TOKEN" -eq 1 ]; then
  "$BIN_DIR/tabularium" init --with-token
else
  "$BIN_DIR/tabularium" init
fi

if [ "$INSTALL_SERVICE" -eq 1 ]; then
  "$BIN_DIR/tabularium" install
fi

"$BIN_DIR/tabularium" doctor
