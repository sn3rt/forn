#!/usr/bin/env bash
# Launch only the test compositor, independent from any desktop session.
set -eu
runtime=$(mktemp -d)
trap 'rm -rf -- "$runtime"' EXIT
export XDG_RUNTIME_DIR="$runtime" WLR_BACKENDS=headless WLR_RENDERER=pixman
export FORN_SOFTWARE_VULKAN=1
unset WAYLAND_DISPLAY DISPLAY
timeout 60 cage -- nix develop --offline --command nixVulkan \
  target/debug/forn --noplugin -c config/init.lua -e python3 "$PWD/tests/headless.py"
test -e "$runtime/forn-smoke-ok"
