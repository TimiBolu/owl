#!/usr/bin/env bash
# dgraph.sh start [filesystem|process] | stop: Dgraph from target/bench, one
# Zero and one Alpha, answering gRPC on 127.0.0.1:59080, with a new and empty
# database each time it starts. `filesystem` flushes every write; `process`
# is Dgraph's default and does not.
set -euo pipefail
bench=$(cd "$(dirname "$0")/../../../target/bench" && pwd)
run=$bench/dgraph-run
case $1 in
  start)
    "$(dirname "$0")/ports-free.sh" 55080 56080 57080 59080
    survive=${2:-filesystem}
    rm -rf "$run"
    mkdir -p "$run"
    cd "$run"
    common=(--port_offset 50000 --bindall=false --survive "$survive" --telemetry "reports=false; sentry=false")
    nohup "$bench/dgraph/dgraph" zero "${common[@]}" --my localhost:55080 --wal "$run/zw" > "$run/zero.log" 2>&1 &
    echo $! > "$run/zero.pid"
    nohup "$bench/dgraph/dgraph" alpha "${common[@]}" --my localhost:57080 --zero localhost:55080 \
      --postings "$run/p" --wal "$run/w" --cache "size-mb=8192" > "$run/alpha.log" 2>&1 &
    echo $! > "$run/alpha.pid"
    for _ in $(seq 120); do
      curl -fs http://localhost:58080/health > /dev/null 2>&1 && exit 0
      sleep 0.5
    done
    echo "Dgraph did not come up; see $run" >&2
    exit 1 ;;
  stop)
    for part in alpha zero; do
      pid=$(cat "$run/$part.pid")
      kill "$pid" 2> /dev/null || true
      timeout 30 tail --pid="$pid" -f /dev/null || kill -9 "$pid"
    done
    rm -rf "$run" ;;
esac
