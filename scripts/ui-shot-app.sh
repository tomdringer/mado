#!/usr/bin/env bash
# Screenshot the real, running Mado (live terminals, your own config), then close it.
# For quick, repeatable shots of the chrome alone, use the offscreen renderer:
#   cargo run --example ui_shot -- --help
#
# Usage: scripts/ui-shot-app.sh [out.png] [WxH] [seconds-to-wait]
# Needs Omarchy's `omarchy agent look app` (Linux, Hyprland).
set -euo pipefail
cd "$(dirname "$0")/.."

out="${1:-target/ui-shots/app.png}"
size="${2:-1400x900}"
after="${3:-3}"

if ! command -v omarchy >/dev/null; then
  echo "ui-shot-app: needs Omarchy. Use 'cargo run --example ui_shot' instead." >&2
  exit 1
fi

cargo build -q --bin mado
mkdir -p "$(dirname "$out")"
omarchy agent look app --size "$size" --after "$after" --out "$out" -- "$PWD/target/debug/mado"
echo "$out"
