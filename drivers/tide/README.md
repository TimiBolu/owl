# OwlDB Tide Driver

Official [Tide](https://github.com/TimiBolu/tide) client for `owl-server`.

## Install (via Tide Package Manager)

```bash
tide add path/to/owl/drivers/tide --allow net
```

## Quickstart

```ts
import "owl";
import "std/json_dyn";
import "std/result";

fn main(): void {
    var db = owl_new("http://127.0.0.1:7878", "");
    if (!owl_health(&db)) {
        println("owl-server is unreachable");
        return;
    }

    let docs = json_array_push_raw("[]", json { id: "u1", name: "Ada" });
    let ins = owl_insert(&mut db, "users", docs);
    match (ins) {
        case Ok(ids) { println("Inserted:", ids); }
        case Err(e)  { println("Insert error:", e.code, e.message); }
    }

    let q = owl_query_readonly(&mut db, "users.where { .id == $id }", json { id: "u1" });
    match (q) {
        case Ok(rows) { println("Rows:", rows); }
        case Err(e)   { println("Query error:", e.code, e.message); }
    }
}
```

## One database of many, and following the writer

A server started with `--databases-dir` holds more databases than one. `owl_use_database` points the client at one of them, and every request after it goes to `/v1/db/{name}/...`.

```ts
var db = owl_new("http://127.0.0.1:7878", "");
owl_use_database(&mut db, "acme");
```

A database kept in an object store has one writer, and a standby takes its place when it stops. `owl_find_writer` asks the server the client talks to who the writer is now, and moves the client there. It returns whether the client moved. Call it when a request fails with the code `lease_lapsed`, and send the request again. A write sent with `owl_query`, `owl_insert` or `owl_tx_commit` carries a key that the server keeps with the write, so the new writer makes it once however many times it arrives.

When the server does not answer at all, point the client at another server of the database by setting `db.base_url`, call `owl_find_writer`, and send the request again. `examples/take_over.tide` does this against a real writer and standby, and `sh examples/take_over.sh` runs it, stopping the writer while it writes.
