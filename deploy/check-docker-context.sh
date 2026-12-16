#!/bin/sh
set -eu

repo=$(cd "$(dirname "$0")/.." && pwd)
context=$(mktemp -d)
trap 'rm -rf "$context"' EXIT

awk '/^FROM /{stage++} stage == 1 && /^COPY / && !/--from/ {print}' "$repo/Dockerfile" | while read -r _copy line; do
    set -- $line
    destination=$(eval echo "\${$#}")
    while [ "$#" -gt 1 ]; do
        source=$1
        shift
        case "$destination" in
            */) mkdir -p "$context/$destination" && cp -R "$repo/$source" "$context/$destination" ;;
            *) mkdir -p "$(dirname "$context/$destination")" && cp -R "$repo/$source" "$context/$destination" ;;
        esac
    done
done

echo "build context: $(cd "$context" && ls -A | tr '\n' ' ')"
cd "$context"
cargo check --locked --features server
