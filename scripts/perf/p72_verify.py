"""Sanitized #72 independent oracle. Requires an approved read-only exporter.
Usage: P72_EXPORTER=/absolute/exporter P72_SIZE=4096 python3 verify.py PROJECT DB STAGE
Exporter positional args PROJECT DB STAGE; JSON contract in verify().
"""
import hashlib,json,os,subprocess,sys
from pathlib import Path

def canon(x):
    return json.dumps(x,sort_keys=True,separators=(",",":"),allow_nan=False).encode()

def sha(x): return hashlib.sha256(x).hexdigest()

def golden(stage,n,size):
    if stage not in {"cold","noop","edit"} or n<1 or size not in {0,4096}: raise ValueError("invalid fixture design inputs")
    remark="x"*size
    rows={}
    for i in range(n):
        stem=f"m{i:05}"
        path=f"tables/{stem}.tbl"
        rows[path]={
          "path":path,
          # Exporter emits semantic labels independent of storage-local internal IDs.
          # Each array preserves duplicates. Edge kind is normalized to its schema role.
          "nodes":[["model",stem,remark],["field",stem,"value",remark]],
          "edges":[["model_owns_field",stem,"value"]],
        }
    return rows

def normalize(rows):
    if not isinstance(rows,list): raise ValueError("rows must be a list")
    result={}
    for row in rows:
        if set(row)!={"path","nodes","edges"}: raise ValueError("wrong row shape")
        path=row["path"]
        if not isinstance(path,str) or "/" not in path or path.startswith("/") or path in result:
            raise ValueError("invalid or repeated owner path")
        if not isinstance(row["nodes"],list) or not isinstance(row["edges"],list): raise ValueError("facts must preserve occurrences")
        result[path]={**row,"nodes":sorted(row["nodes"],key=canon),"edges":sorted(row["edges"],key=canon)}
    return result

def verify(obj,stage,n,size):
    gold=normalize(list(golden(stage,n,size).values()))
    if not isinstance(obj,dict) or set(obj)!={"schema","graph","ledger","file_states","diagnostics"} or obj["schema"]!=1:
        raise ValueError("unsupported exporter schema")
    if obj["diagnostics"]!=[]: raise ValueError("unexpected scan diagnostics")
    graph,ledger=(normalize(obj[key]) for key in ("graph","ledger"))
    if not isinstance(obj["file_states"],dict) or set(obj["file_states"])!=set(gold):
        raise ValueError("missing or extra durable file state")
    # The exporter must derive this from persisted revision compared against independently
    # generated source bytes using the pinned scanner fingerprint algorithm, not from
    # reading current project files alone. Never relabel native fingerprints as SHA-256.
    expected_states={p:"matches_edited" if stage=="edit" and p=="tables/m00000.tbl" else "matches_seed" for p in gold}
    if obj["file_states"]!=expected_states: raise ValueError("durable file revision mismatch")
    if graph!=gold: raise ValueError("raw graph scope/payload/occurrence mismatch")
    if ledger!=gold: raise ValueError("stored ownership scope/payload/occurrence mismatch")
    # Do not return raw contents. These three streams must be extracted independently.
    return {"gold_ok":True,"facts":{"file_count":n,"node_count":2*n,"edge_count":n,
            "graph_sha256":sha(canon(graph)),"ledger_sha256":sha(canon(ledger)),
            "file_states_sha256":sha(canon(obj["file_states"]))}}

def main():
    project,db,stage=sys.argv[1:]
    path=Path(os.environ["P72_EXPORTER"])
    if not path.is_absolute(): raise ValueError("approved exporter must have an absolute path")
    r=subprocess.run([path,project,db,stage],capture_output=True,check=True)
    print(canon(verify(json.loads(r.stdout),stage,515,int(os.environ["P72_SIZE"]))).decode())

if __name__=="__main__": main()

