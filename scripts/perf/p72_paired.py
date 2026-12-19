import argparse, hashlib, json, os, shutil, signal, subprocess, tempfile, time
from pathlib import Path

def digest(b): return hashlib.sha256(b).hexdigest()
def canonical(o): return json.dumps(o, sort_keys=True, separators=(",",":"), allow_nan=False).encode()
def emit(o): print(canonical(o).decode(), flush=True)

def wait_meter(p, timeout):
    start=time.monotonic_ns()
    deadline=start+int(timeout*1e9)
    while True:
        pid,status,usage=os.wait4(p.pid,os.WNOHANG)
        if pid:
            p.returncode=os.waitstatus_to_exitcode(status)
            elapsed=time.monotonic_ns()-start
            return p.returncode,elapsed,usage.ru_maxrss
        if time.monotonic_ns()>=deadline:
            try: os.killpg(p.pid,signal.SIGKILL)
            except ProcessLookupError: pass
            _,status,_=os.wait4(p.pid,0)
            p.returncode=os.waitstatus_to_exitcode(status)
            return None,time.monotonic_ns()-start,None
        time.sleep(.001)

def run(argv, timeout, directory):
    with tempfile.TemporaryFile(dir=directory) as stdout, tempfile.TemporaryFile(dir=directory) as stderr:
        start=time.monotonic_ns()
        with subprocess.Popen(list(map(str,argv)),stdout=stdout,stderr=stderr,start_new_session=True) as p:
            rc,_,rss=wait_meter(p,timeout)
        elapsed=time.monotonic_ns()-start
        if rc is None: return {"status":"timeout","elapsed_ns":elapsed}
        if rc: return {"status":"child_error","exit":rc,"elapsed_ns":elapsed}
        if rss <= 0: return {"status":"meter_error","elapsed_ns":elapsed}
        stdout.seek(0)
        try: data=json.load(stdout)
        except ValueError: return {"status":"invalid_json","elapsed_ns":elapsed,"max_rss_kib":rss}
        return {"status":"ok","elapsed_ns":elapsed,"max_rss_kib":rss,"data":data}

def compare_pair(rows):
    if any(r["status"]!="ok" for r in rows): return "invalid_pair"
    if rows[0]["readback_digest"]!=rows[1]["readback_digest"]: return "readback_mismatch"
    return "comparable"

def attempt(arm, binaries, verifier, args, project, db, stage, scratch):
    scan=run([binaries[arm],"--project-dir",project,"--project-ref",args.project_ref,
              "--graph-db-path",db,"--build-graph"],args.timeout,scratch)
    row={k:v for k,v in scan.items() if k!="data"}
    if scan["status"]!="ok": return row
    row["scan_digest"]=digest(canonical(scan["data"]))
    result=run([verifier,project,db,stage],args.timeout,scratch)
    proof=result.get("data")
    if result["status"]!="ok" or not isinstance(proof,dict) or proof.get("gold_ok") is not True or "facts" not in proof:
        row["status"]="readback_failed"
        row["readback_status"]=result["status"]
    else:
        row["readback_digest"]=digest(canonical(proof["facts"]))
    return row

def main():
    if os.uname().sysname!="Linux": raise SystemExit("requires Linux wait4 RSS units")
    p=argparse.ArgumentParser()
    for name in ("base","head","verifier","project-seed","db-seed","scratch"):
        p.add_argument("--"+name, required=True,type=Path)
    p.add_argument("--edit",required=True,type=Path)
    p.add_argument("--db-name",default="graph.grafeo")
    p.add_argument("--project-ref",default="m59-p72-fixture")
    p.add_argument("--warmups",default=2,type=int)
    p.add_argument("--pairs",default=30,type=int)
    p.add_argument("--timeout",default=300,type=float)
    a=p.parse_args()
    if a.edit.is_absolute() or ".." in a.edit.parts or Path(a.db_name).name!=a.db_name or a.pairs<1 or a.warmups<0 or a.timeout<=0:
        p.error("invalid relative fixture path or sample settings")
    project_seed=a.project_seed.resolve(strict=True)
    db_seed=a.db_seed.resolve(strict=True)
    executables={k:getattr(a,k).resolve(strict=True) for k in ("base","head","verifier")}
    # cp -a preserves seed mtimes; reject symlinks/special files before copying.
    def manifest(root):
        files=[]
        for f in sorted(root.rglob("*")):
            if f.is_symlink() or not (f.is_dir() or f.is_file()): raise ValueError("unsafe seed entry")
            if f.is_file(): files.append([f.relative_to(root).as_posix(),f.stat().st_mtime_ns,digest(f.read_bytes())])
        return digest(canonical(files))
    fixtures={k:manifest(v) for k,v in (("project",project_seed),("db",db_seed))}
    # Stable absolute scratch location for all arms. Seed DB must be bound to <scratch>/project.
    scratch=a.scratch.resolve()
    if any(scratch.is_relative_to(seed) for seed in (project_seed,db_seed)):
        p.error("scratch must not be under either seed")
    scratch.mkdir(mode=0o700, exist_ok=True)
    project=scratch/"project"
    state=scratch/"state"
    if project.exists() or state.exists() or project.is_symlink() or state.is_symlink():
        p.error("scratch project/state must not already exist")
    db=state/a.db_name
    emit({"schema":1,"kind":"run","binaries":{k:digest(v.read_bytes()) for k,v in executables.items()},"seeds":fixtures})
    failed=False
    for i in range(a.warmups+a.pairs):
        arms=("base","head") if i%2==0 else ("head","base")
        for stage in ("cold","noop","edit"):
            rows=[]
            for arm in arms:
                try:
                    shutil.copytree(project_seed,project)
                    if stage=="cold": state.mkdir()
                    else:
                        shutil.copytree(db_seed,state)
                        if manifest(state)!=fixtures["db"] or not db.exists(): raise ValueError("DB seed mismatch")
                    if manifest(project)!=fixtures["project"]: raise ValueError("project seed mismatch")
                    if stage=="edit":
                        with (project/a.edit).open("ab") as f: f.write(b"\n")
                    sample=attempt(arm,executables,executables["verifier"],a,project,db,stage,scratch)
                    row={**sample,"schema":1,"kind":"sample","rep":i,"warmup":i<a.warmups,"stage":stage,"arm":arm}
                    rows.append(row)
                    emit(row)
                finally:
                    for path in (project,state):
                        if path.is_dir(): shutil.rmtree(path)
            verdict=compare_pair(rows)
            emit({"schema":1,"kind":"pair","rep":i,"warmup":i<a.warmups,"stage":stage,"order":arms,"status":verdict})
            failed|=verdict!="comparable"
    return 2 if failed else 0

if __name__=="__main__": raise SystemExit(main())

