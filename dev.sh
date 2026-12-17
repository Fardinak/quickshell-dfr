#!/usr/bin/env bash
# Legacy: runs the old tiny-dfr daemon (src/) on the Touch Bar.
# Stop waystripd.service first.
set -euo pipefail

# Resolve the checkout before matching the systemd service's working
# directory.  With no WorkingDirectory= set, a system service starts in /.
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
binary="$script_dir/target/release/tiny-dfr"

if [[ ! -x "$binary" ]]; then
    printf 'Release binary not found or not executable: %s\n' "$binary" >&2
    printf 'Build it first with: cargo build --release\n' >&2
    exit 1
fi

# RuntimeDirectory=qdfr RuntimeDirectoryMode=0755 from tiny-dfr.service.
if (( EUID != 0 )); then
    exec sudo -- "$0" "$@"
fi

install -d -m 0755 /run/qdfr

# Match the service: display configuration while the daemon runs, firmware
# keys again however it exits (the daemon drops root, so it can't do this).
mode="$script_dir/scripts/waystrip-touchbar-mode"
"$mode" display
trap '"$mode" keyboard' EXIT
cd /
"$binary" "$@"
