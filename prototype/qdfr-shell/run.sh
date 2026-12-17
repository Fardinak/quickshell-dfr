#!/usr/bin/env bash
set -euo pipefail

prototype_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
repo_dir="$(cd -- "$prototype_dir/../.." && pwd)"
build_dir="$repo_dir/target/qdfr-shell-prototype"

cmake -S "$prototype_dir" -B "$build_dir" -DCMAKE_BUILD_TYPE=RelWithDebInfo
cmake --build "$build_dir" --parallel
exec "$build_dir/qdfr-shell-prototype" "$@"
