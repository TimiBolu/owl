#!/usr/bin/env bash
# ports-free.sh port...: fail if anything answers on one of them, so that a
# server left running is never timed in place of the one being started. A port
# lent to a client's connection stays taken for a minute after that closes, so
# wait for those.
for port in "$@"; do
  if (exec 3<> "/dev/tcp/127.0.0.1/$port") 2> /dev/null; then
    echo "port $port is in use" >&2
    exit 1
  fi
  for _ in $(seq 70); do
    [ -z "$(ss -Htan "sport = :$port")" ] && continue 2
    sleep 1
  done
  echo "port $port stays taken by a connection" >&2
  exit 1
done
