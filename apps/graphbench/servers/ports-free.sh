#!/usr/bin/env bash
# ports-free.sh port...: fail if anything answers on one of them, so that a
# server left running is never timed in place of the one being started.
for port in "$@"; do
  if (exec 3<> "/dev/tcp/127.0.0.1/$port") 2> /dev/null; then
    echo "port $port is in use" >&2
    exit 1
  fi
done
