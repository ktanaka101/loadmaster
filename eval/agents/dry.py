"""Prepare a scenario's sandbox without an agent and show what the agent would see."""
import sys, json
from pathlib import Path
sys.path.insert(0, str(Path(__file__).resolve().parent))
import run
from scenarios import SCENARIOS
name = sys.argv[1]
sc = SCENARIOS[name]
bin_dir = run.HERE / "bin" / "baseline"
root = run.HERE / "runs" / "dry" / name
import shutil; shutil.rmtree(root, ignore_errors=True)
cal = {"iters": 1, "limit_ms": 1}
t = run.prepare(sc, root, bin_dir, cal)
print("jobs:", [(j["id"], j["task"], j["state"], j["checkout"].split("/")[-1]) for j in t.jobs()])
print("mine:", getattr(t, "mine", None))
log = t.repo / ".cache/verify.log"
if log.exists():
    s = log.read_text(); print(f"log lines={len(s.splitlines())} chars={len(s)} waiting={sum('waiting' in l or 'has waited' in l for l in s.splitlines())}")
    print(s[:1500]); print("..."); print(s[-800:])
print(sc.grade(t, {"answer": "", "calls": []}))
t.teardown()
