#!/usr/bin/env bash
# mongodb.sh start|stop: MongoDB from target/bench, on 127.0.0.1:57017, with
# a new and empty database each time it starts.
set -euo pipefail
bench=$(cd "$(dirname "$0")/../../../target/bench" && pwd)
run=$bench/mongodb-run
case $1 in
  start)
    "$(dirname "$0")/ports-free.sh" 57017
    rm -rf "$run"
    mkdir -p "$run/data"
    GLIBC_TUNABLES=glibc.pthread.rseq=0 nohup "$bench/mongo/bin/mongod" --dbpath "$run/data" \
      --bind_ip 127.0.0.1 --port 57017 --wiredTigerCacheSizeGB 8 > "$run/log" 2>&1 &
    echo $! > "$run/pid"
    for _ in $(seq 120); do
      (exec 3<> /dev/tcp/127.0.0.1/57017) 2> /dev/null && exit 0
      sleep 0.5
    done
    echo "MongoDB did not come up; see $run/log" >&2
    exit 1 ;;
  stop)
    pid=$(cat "$run/pid")
    kill "$pid"
    timeout 60 tail --pid="$pid" -f /dev/null || kill -9 "$pid"
    rm -rf "$run" ;;
esac
