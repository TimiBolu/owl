#!/bin/sh
# Runs examples/take_over.tide against a real writer and standby, and
# stops the writer while it is writing. From drivers/tide:
#
#   sh examples/take_over.sh
#
# OWL_SERVER_BIN names the server; by default the repository's debug build.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
server=${OWL_SERVER_BIN:-$here/../../target/debug/owl-server}
work=$(mktemp -d)
trap 'kill $writer $standby 2>/dev/null; rm -rf "$work"' EXIT

serve() {
    "$server" --data "$work/$1/db.owl" --objects-dir "$work/objects" --replicate-wal \
        --lease-seconds 1 --advertise "http://127.0.0.1:$2" --listen "127.0.0.1:$2" \
        --max-gib 1 $3 >"$work/$1.log" 2>&1 &
}
ready() {
    for _ in $(seq 100); do
        curl -fs -m 1 "http://127.0.0.1:$1/v1/health" >/dev/null && return 0
        sleep 0.1
    done
    echo "the server at :$1 did not come up" >&2
    cat "$work"/*.log >&2
    exit 1
}

serve a 7897 ""
writer=$!
ready 7897
serve b 7898 "--standby --refresh-seconds 1"
standby=$!
ready 7898

tide build "$here/examples/take_over.tide" -o "$work/take_over"
"$work/take_over" &
program=$!
sleep 1.5
kill -9 $writer
wait $program
