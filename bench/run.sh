#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
docker build -q -t party-sockets-bench:local .
# Only the server is CPU/memory capped. Share its isolated loopback and
# PID namespaces so the driver can sample /proc/1 without polling /metrics.
server=
cleanup() {
  if [ -n "$server" ]; then docker rm -f "$server" >/dev/null; server=; fi
}
trap cleanup EXIT
trap 'exit 1' INT TERM
case "${MODE:-burst}" in
  burst|churn|controllers|four) quota=80000 ;;
  baseline|four-baseline) quota=5000 ;;
  *) echo "Use MODE=baseline, burst, controllers, four, four-baseline or churn" >&2; exit 1 ;;
esac
server=$(docker run --network none --cpu-period=80000 --cpu-quota="$quota" --memory=256m --memory-swap=256m \
  -e FLY_APP_NAME=bench -e FLY_MACHINE_ID=local -e FLY_REGION=fra \
  --ulimit nofile=8192:8192 -d party-sockets-bench:local)
docker run --rm --network "container:$server" --pid "container:$server" \
  --cap-drop=ALL --ulimit nofile=8192:8192 -e MODE="${MODE:-burst}" -e SECONDS_PER_CASE="${SECONDS_PER_CASE:-5}" \
  --entrypoint bun -i oven/bun:1-alpine - < bench/load.js
echo "cgroup high-water bytes (includes final measurement process)"
docker exec "$server" cat /sys/fs/cgroup/memory.peak
