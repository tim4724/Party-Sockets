#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
docker build -q -t party-sockets-bench-bun:local .
docker build -q -f Dockerfile.rust -t party-sockets-bench-rust:local .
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
for impl in ${IMPLEMENTATIONS:-bun rust}; do
  server=$(docker run --network none --cpu-period=80000 --cpu-quota="$quota" --memory=256m --memory-swap=256m \
    -e FLY_APP_NAME=bench -e FLY_MACHINE_ID=local -e FLY_REGION=fra \
    --ulimit nofile=8192:8192 -d "party-sockets-bench-$impl:local")
  docker run --rm --network "container:$server" --pid "container:$server" \
    --cap-drop=ALL --ulimit nofile=8192:8192 -e MODE="${MODE:-burst}" -e IMPL="$impl" -e SECONDS_PER_CASE="${SECONDS_PER_CASE:-5}" \
    --entrypoint bun -i party-sockets-bench-bun:local - < bench/load.js
  echo "$impl cgroup high-water bytes (includes final measurement process)"
  docker exec "$server" cat /sys/fs/cgroup/memory.peak
  cleanup
done
