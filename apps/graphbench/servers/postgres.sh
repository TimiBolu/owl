#!/usr/bin/env bash
# postgres.sh start|stop: PostgreSQL 18 as installed on this machine, with a
# cluster of its own in target/bench, on 127.0.0.1:55432.
set -euo pipefail
bench=$(cd "$(dirname "$0")/../../../target/bench" && pwd)
bin=/usr/lib/postgresql/18/bin
case $1 in
  start)
    "$(dirname "$0")/ports-free.sh" 55432
    rm -rf "$bench/postgres-run"
    "$bin/initdb" -D "$bench/postgres-run" -U postgres --locale=C --encoding=UTF8 -A trust > /dev/null
    "$bin/pg_ctl" -D "$bench/postgres-run" -l "$bench/postgres-run/log" -w start -o "-p 55432 \
      -c listen_addresses=127.0.0.1 -c unix_socket_directories= -c shared_buffers=8GB \
      -c effective_cache_size=20GB -c work_mem=64MB -c random_page_cost=1.1 \
      -c max_parallel_workers_per_gather=4 -c jit=off" > /dev/null ;;
  stop)
    "$bin/pg_ctl" -D "$bench/postgres-run" -w stop > /dev/null
    rm -rf "$bench/postgres-run" ;;
esac
