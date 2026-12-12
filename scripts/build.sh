#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
if ! command -v cargo >/dev/null && [[ -r "$HOME/.cargo/env" ]]; then
  source "$HOME/.cargo/env"
fi
# Also support Linux images with the SDL2 runtime but no development symlink.
if [[ $(uname -s) == Linux ]] && command -v ldconfig >/dev/null; then
  lib=$(ldconfig -p | awk '/libSDL2-2.0.so.0 / && !found {print $NF; found=1}')
  if [[ -n "$lib" ]]; then
    mkdir -p target/native
    ln -sf "$lib" target/native/libSDL2.so
    export LIBRARY_PATH="$PWD/target/native:${LIBRARY_PATH:-}"
  fi
fi
if [[ $# -eq 0 ]]; then set -- build; fi
exec cargo "$@" --release --workspace --locked
