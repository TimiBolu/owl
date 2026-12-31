#!/usr/bin/env bash
# neo4j.sh start|stop: Neo4j Community from target/bench, on 127.0.0.1:57687,
# with a new and empty database each time it starts.
# It does not watch its own files, for which the machine may have no watches left.
set -euo pipefail
bench=$(cd "$(dirname "$0")/../../../target/bench" && pwd)
export JAVA_HOME=$bench/java NEO4J_HOME=$bench/neo4j NEO4J_CONF=$bench/neo4j-run/conf
case $1 in
  start)
    "$(dirname "$0")/ports-free.sh" 57687
    rm -rf "$bench/neo4j-run"
    mkdir -p "$bench/neo4j-run/conf"
    cp "$NEO4J_HOME"/conf/* "$NEO4J_CONF"
    sed -i '/^server\.http\.enabled=/d' "$NEO4J_CONF/neo4j.conf"
    cat >> "$NEO4J_CONF/neo4j.conf" <<CONF
server.directories.data=$bench/neo4j-run/data
server.directories.logs=$bench/neo4j-run/logs
server.directories.run=$bench/neo4j-run/run
server.directories.transaction.logs.root=$bench/neo4j-run/data/transactions
server.default_listen_address=127.0.0.1
server.bolt.listen_address=127.0.0.1:57687
server.http.enabled=false
dbms.security.auth_enabled=false
dbms.usage_report.enabled=false
db.filewatcher.enabled=false
server.fleet_discovery.enabled=false
dbms.fleet_manager.enabled=false
server.memory.heap.initial_size=6g
server.memory.heap.max_size=6g
server.memory.pagecache.size=8g
CONF
    "$NEO4J_HOME/bin/neo4j" start > "$bench/neo4j-run/start.log"
    for _ in $(seq 240); do
      (exec 3<> /dev/tcp/127.0.0.1/57687) 2> /dev/null && exit 0
      sleep 0.5
    done
    echo "Neo4j did not come up; see $bench/neo4j-run/logs" >&2
    exit 1 ;;
  stop)
    "$NEO4J_HOME/bin/neo4j" stop > /dev/null
    rm -rf "$bench/neo4j-run" ;;
esac
