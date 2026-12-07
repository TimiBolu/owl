# OwlDB Tide Driver

Official [Tide](https://github.com/TimiBolu/tide) client for `owl-server`.

## Install (via Tide Package Manager)

```bash
tide add /Users/timiadesina/Documents/owl/drivers/tide --allow net
```

## Quickstart

```ts
import "owl";
import "std/json_dyn";
import "std/result";

function main(): void {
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
