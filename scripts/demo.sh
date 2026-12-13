#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export RUST_LOG="${RD_LOG:-info}"
profile=${1:-normal}
if [[ $# -gt 0 ]]; then shift; fi
case "$profile" in
  local|normal|netem|outage|reconnect) ;;
  *) echo 'usage: scripts/demo.sh [normal|netem|outage|reconnect|local] [console options]' >&2; exit 2 ;;
esac
if [[ -x bin/cloud ]]; then B=bin; else scripts/build.sh; B=target/release; fi
if [[ ! -s certs/ca.pem ]]; then scripts/certs.sh; fi
dir="logs/demo-$(date -u +%Y%m%d-%H%M%S)-$$"
mkdir -p "$dir"
echo "Logs: $dir"
pids=()
cleanup() {
  for job in "${pids[@]}"; do kill "$job" 2>/dev/null || true; done
  wait || true
}
trap cleanup EXIT
trap 'exit 130' INT TERM
"$B/cloud" configs/cloud.toml >"$dir/cloud.log" 2>&1 & pids+=($!)
link=127.0.0.1:5443
if [[ "$profile" != local ]]; then
  link=127.0.0.1:5543
  "$B/netem" "configs/$profile.toml" >"$dir/netem.log" 2>&1 & pids+=($!)
fi
sleep .25
RD_ADDRESS="$link" "$B/vehicle" configs/vehicle.toml >"$dir/vehicle.log" 2>&1 & pids+=($!)
sleep .65
for job in "${pids[@]}"; do
  if ! kill -0 "$job" 2>/dev/null; then cat "$dir"/*.log >&2; exit 1; fi
done
RD_ADDRESS=127.0.0.1:5443 "$B/console" configs/console.toml "$@" 2>&1 | tee "$dir/console.log"
