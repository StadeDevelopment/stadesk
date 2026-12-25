#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
output="${1:?usage: $0 OUTPUT_DIR}"
mkdir -p "$output"
cd "$root/app"
[ -d node_modules ] || npm ci
npm run build >/dev/null
cd "$root"
target="${CARGO_TARGET_DIR:-$root/target}"
cargo build --release -p stadesk-lab
TAURI_CONFIG='{"identifier":"dev.stade.stadesk.lab"}' \
  cargo build --release -p stadesk-app --features lab,tauri/custom-protocol
install_binary() {
  cp "$1" "$2.new"
  mv -f "$2.new" "$2"
}
install_binary "$target/release/stadesk-lab" "$output/stadesk-lab"
install_binary "$target/release/stadesk-app" "$output/stadesk-lab-app"
echo "$output"
