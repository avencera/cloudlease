#!/bin/sh
# Runs the worker-build release matching the workspace's exact `worker` pin, installing it under
# target/ on first use. worker-build rejects a worker crate from an older release, so a global
# install from another release breaks the build; this keeps the two in lockstep from one pin
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
version=$(sed -n 's/^worker = "=\([0-9][0-9.]*\)"$/\1/p' "$root/Cargo.toml")
if [ -z "$version" ]; then
  echo 'error: Cargo.toml has no exact `worker = "=X.Y.Z"` pin to match worker-build to' >&2
  exit 1
fi

tool_root="$root/target/worker-build/$version"
bin="$tool_root/bin/worker-build"
if [ ! -x "$bin" ]; then
  cargo install worker-build --version "$version" --locked --root "$tool_root" >&2
fi
exec "$bin" "$@"
