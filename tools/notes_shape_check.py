"""Hold what `check` says each notes query gives against what it gives.

    python3 tools/notes_shape_check.py http://127.0.0.1:7979 apps/notes/queries.oql

Against an Owl server that holds the notes schema and the seeded notes (the
token is notes-dev-token). Every query is checked, then run inside a
transaction that is rolled back, and each value that comes back is held to
the type that was said for it. It prints each thing said wrongly, and at
the end how many queries have typed rows and how many fields are `Any`.
Standard library only.
"""
import json,re,sys,urllib.request,urllib.error
U=sys.argv[1]; T="notes-dev-token"
def post(path,body):
    r=urllib.request.Request(U+path,data=json.dumps(body).encode(),headers={"Content-Type":"application/json","Authorization":"Bearer "+T})
    try:
        with urllib.request.urlopen(r) as x: return x.status,json.loads(x.read())
    except urllib.error.HTTPError as e: return e.code,json.loads(e.read())
def split(s):
    parts=[];depth=0;start=0
    for i,c in enumerate(s):
        if c in "({": depth+=1
        elif c in ")}": depth-=1
        elif c=="," and depth==0: parts.append(s[start:i]); start=i+1
    if s[start:].strip(): parts.append(s[start:])
    return parts
def fits(v,t):
    t=t.strip()
    if t in("Any","Object"): return True
    if t.startswith("Optional("): return v is None or fits(v,t[9:-1])
    if v is None: return False
    if t=="String": return isinstance(v,str)
    if t=="Integer": return isinstance(v,int) and not isinstance(v,bool)
    if t=="Float": return isinstance(v,(int,float)) and not isinstance(v,bool)
    if t=="Boolean": return isinstance(v,bool)
    if t=="DateTime": return isinstance(v,str) and re.match(r"\d{4}-\d\d-\d\dT",v) is not None
    if t.startswith("Ref("): return isinstance(v,str)
    if t.startswith("Vector("): return isinstance(v,list) and all(isinstance(x,(int,float)) for x in v)
    if t.startswith("List("): return isinstance(v,list) and all(fits(x,t[5:-1]) for x in v)
    if t.startswith("{"):
        if not isinstance(v,dict): return False
        want={}
        for part in split(t[1:-1]):
            n,o=part.split(":",1); want[n.strip()]=o.strip()
        for k,x in v.items():
            if k not in want or not fits(x,want[k]): return False
        return all(k in v or w.startswith("Optional(") or w in("Any",) for k,w in want.items())
    return False
vec=[0.1]*64
def sample(name,t,q,coll):
    by={"limit":5,"offset":0,"k":3,"depth":2,"q":vec,"notebook":"owl","author":"ada","who":"ada","owner":"ada","tag":"database","pinned":None,
        "source":"n01","target":"n02","kind":"probe","note":"n01","what":"probe","text":"probe","place":0,"title":"Probe","body":"probe text","words":2,
        "tags":["probe"],"checklist":[],"embedding":None,"parent":None,"name":"Probe","email":"probe@notes.test","pattern":"vector"}
    if name=="id":
        if "insert" in q or "upsert" in q: return "probe-"+coll
        return {"notes":"n01","notebooks":"owl","users":"ada","links":LINK,"activity":"none"}.get(coll,"n01")
    return by.get(name)
src=open(sys.argv[2]).read()
parts=re.split(r'^-- name: (\w+)\s*$',src,flags=re.M)
LINK=post("/v1/query",{"query":"links.sort { .id }.limit(1).select { id }"})[1]["rows"][0]["id"]
typed=untyped=anyf=fields=bad=0; ran=0
for name,body in zip(parts[1::2],parts[2::2]):
    q='\n'.join(l for l in body.split('\n') if not l.strip().startswith('--')).strip()
    c=post("/v1/check",{"query":q})[1]
    if not c.get("ok"): print("NOT ACCEPTED",name,c["problem"]["message"]); bad+=1; continue
    g=c["gives"]
    if g is None: untyped+=1
    else:
        typed+=1; fields+=len(g); anyf+=sum(f["type"] in("Any","Optional(Any)") for f in g)
    params={t["name"]:sample(t["name"],t["type"],q,c["collection"]) for t in c["takes"]}
    for t in c["takes"]:
        if not fits(params[t["name"]],t["type"]) and params[t["name"]] is not None:
            print("PARAM",name,t["name"],"is",t["type"],"but the sample is",json.dumps(params[t["name"]])[:40])
    tx=post("/v1/transactions",{})[1]["transaction"]
    status,a=post("/v1/query",{"query":q,"params":params,"transaction":tx})
    post("/v1/transactions/%d/rollback"%tx,{})
    if status!=200: print("DID NOT RUN",name,a["error"]["message"][:120]); continue
    rows=a["rows"]; ran+=1
    if c["one"] and len(rows)>1: print("WRONG",name,"said one row, gave",len(rows)); bad+=1
    if g is None: continue
    want={f["name"]:f["type"] for f in g}
    for row in rows:
        for k,v in row.items():
            if k not in want: print("WRONG",name,"gave a field not said:",k); bad+=1; break
            if not fits(v,want[k]): print("WRONG",name,k,"said",want[k],"gave",json.dumps(v)[:60]); bad+=1; break
        for k,w in want.items():
            if k not in row and not w.startswith("Optional(") and w!="Any": print("WRONG",name,"left out",k,":",w); bad+=1; break
    if not rows: print("note:",name,"gave no rows, so nothing was compared")
print("queries with typed rows: %d of %d; fields: %d, of them Any: %d; ran %d; wrong: %d"%(typed,typed+untyped,fields,anyf,ran,bad))
