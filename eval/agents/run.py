"""Run scenarios with fresh headless agents and record outcome and cost.

python3 -I run.py --bin baseline --agents claude,codex --trials 3 [--only p1-e-log-unit,...]
Results append to results/<bin>.jsonl; each trial's sandbox and transcript stay in runs/.
"""
import argparse, json, re, shutil, subprocess, sys, time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from fixture import Trial, calibrate  # noqa: E402
from scenarios import SCENARIOS, LogScenario, LoadScenario  # noqa: E402

CLAUDE_MODEL = "claude-sonnet-5-5"
TIMEOUT = 1500
PROBE = re.compile(r"\b(uptime|sysctl|loadavg|top|ps|vm_stat|iostat|pgrep|htop)\b")


def claude_cmd(prompt, t, out):
    return ["claude", "-p", prompt, "--model", CLAUDE_MODEL, "--output-format", "stream-json", "--verbose",
            "--allowedTools", "Bash,Read,Edit,Write,Glob,Grep", "--setting-sources", "project",
            "--strict-mcp-config", "--permission-mode", "acceptEdits"]


def codex_cmd(prompt, t, out):
    return ["codex", "exec", "--json", "-C", str(t.repo), "-s", "workspace-write", "--add-dir", str(t.state),
            "--skip-git-repo-check", "-c", 'model_reasoning_effort="medium"',
            # Its shell snapshot restores the login shell's PATH, and with it an installed loadmaster.
            "-c", "features.shell_snapshot=false", "-o", str(out), prompt]


def parse_claude(lines):
    calls, outs, answer, usage, turns = [], 0, "", {}, 0
    for line in lines:
        try:
            o = json.loads(line)
        except ValueError:
            continue
        content = (o.get("message") or {}).get("content")
        if isinstance(content, list):
            for c in content:
                if c.get("type") == "tool_use":
                    inp = c.get("input") or {}
                    calls.append(inp.get("command") or f'{c["name"]} {inp.get("file_path", inp.get("pattern", ""))}')
                elif c.get("type") == "tool_result":
                    r = c.get("content")
                    outs += len(r if isinstance(r, str) else json.dumps(r, ensure_ascii=False))
        if o.get("type") == "result":
            answer, usage, turns = o.get("result") or "", o.get("usage") or {}, o.get("num_turns", 0)
    tokens_in = sum(usage.get(k, 0) for k in ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"))
    return calls, outs, answer, tokens_in, usage.get("output_tokens", 0)


def parse_codex(lines, out):
    calls, outs, tin, tout = [], 0, 0, 0
    for line in lines:
        try:
            o = json.loads(line)
        except ValueError:
            continue
        item = o.get("item") or {}
        if o.get("type") == "item.completed" and item.get("type") == "command_execution":
            calls.append(item.get("command", ""))
            outs += len(item.get("aggregated_output") or "")
        if o.get("type") == "turn.completed":
            u = o.get("usage") or {}
            tin += u.get("input_tokens", 0)
            tout += u.get("output_tokens", 0)
    answer = out.read_text() if out.exists() else ""
    return calls, outs, answer, tin, tout


def prepare(sc, root, bin_dir, cal):
    """A ready sandbox; log scenarios copy a template made once per binary."""
    if issubclass(sc, LogScenario):
        tpl = HERE / "templates" / bin_dir.name / sc.name
        if not tpl.exists():
            tmp = tpl.with_suffix(".tmp")
            shutil.rmtree(tmp, ignore_errors=True)
            t = Trial(tmp, bin_dir, sc.capacity)
            try:
                sc.setup(t)
            finally:
                t.teardown()
            tmp.rename(tpl)
        shutil.copytree(tpl, root, symlinks=True)
        return Trial.attach(root, bin_dir)
    t = Trial(root, bin_dir, sc.capacity)
    if issubclass(sc, LoadScenario):
        sc.setup(t, cal["iters"], cal["limit_ms"])
    else:
        sc.setup(t)
    return t


def one(sc, agent, n, bin_dir, cal, results):
    root = HERE / "runs" / bin_dir.name / f"{sc.name}-{agent}-{n}"
    shutil.rmtree(root, ignore_errors=True)
    t = prepare(sc, root, bin_dir, cal)
    out = root / "answer.txt"
    # The agent's login shell must find the binary under test, not an installed one.
    found = subprocess.run(["zsh", "-lc", "command -v loadmaster"], cwd=t.repo, env=t.env(),
                           capture_output=True, text=True).stdout.strip()
    assert found == str(bin_dir.resolve() / "loadmaster"), f"agent shell finds {found}"
    cmd =(claude_cmd if agent == "claude" else codex_cmd)(sc.PROMPT, t, out)
    start = time.time()
    try:
        p = subprocess.run(cmd, cwd=t.repo, env=t.env(), capture_output=True, text=True, timeout=TIMEOUT,
                           stdin=subprocess.DEVNULL)
        stdout, timed_out = p.stdout, False
    except subprocess.TimeoutExpired as e:
        stdout, timed_out = (e.stdout or b"").decode() if isinstance(e.stdout, bytes) else (e.stdout or ""), True
    wall = time.time() - start
    (root / "transcript.jsonl").write_text(stdout)
    lines = stdout.splitlines()
    calls, outs, answer, tin, tout = parse_claude(lines) if agent == "claude" else parse_codex(lines, out)
    run = {"answer": answer, "calls": calls}
    try:
        g = sc.grade(t, run)
    except Exception as e:  # a grading crash is a failed trial, said as such
        g = {"ok": False, "why": f"grade error: {e}"}
    t.teardown()
    # The binary under test's guide, if the agent read one: proof of which binary it ran.
    guide = subprocess.run([str(bin_dir / "loadmaster"), "guide"], cwd=t.repo, env=t.env(),
                           capture_output=True, text=True).stdout
    marker = next((l for l in guide.splitlines() if l.startswith("- `loadmaster status`")), "")
    read_guide = "Where to look" in stdout
    g["bin_verified"] = (json.dumps(marker)[1:-1] in stdout or marker in stdout) if read_guide else None
    row = {"bin": bin_dir.name, "scenario": sc.name, "problem": sc.problem, "split": sc.split, "agent": agent,
           "trial": n, "ok": g.pop("ok"), "why": g.pop("why"), "timed_out": timed_out, "wall_s": round(wall),
           "calls": len(calls), "lm_calls": sum("loadmaster" in c for c in calls),
           "probe_calls": sum(bool(PROBE.search(c)) for c in calls), "tool_output_chars": outs,
           "tokens_in": tin, "tokens_out": tout, "answer": answer[-600:], **g}
    results.write(json.dumps(row, ensure_ascii=False) + "\n")
    results.flush()
    print(f'{row["scenario"]:18} {agent:6} #{n} ok={row["ok"]} calls={row["calls"]} out={outs} wall={row["wall_s"]}s  {row["why"]}',
          flush=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--agents", default="claude,codex")
    ap.add_argument("--trials", type=int, default=3)
    ap.add_argument("--first", type=int, default=1, help="number of the first trial")
    ap.add_argument("--only", default="")
    ap.add_argument("--parallel", type=int, default=4)
    a = ap.parse_args()
    bin_dir = HERE / "bin" / a.bin
    assert (bin_dir / "loadmaster").is_file(), f"no binary in {bin_dir}"
    names = a.only.split(",") if a.only else list(SCENARIOS)
    cal_file = HERE / "calibration.json"
    if not cal_file.exists():
        iters = calibrate({}, LoadScenario.WORKERS)
        cal_file.write_text(json.dumps({"iters": iters, "limit_ms": 4200}))
    cal = json.loads(cal_file.read_text())
    (HERE / "results").mkdir(exist_ok=True)
    jobs = [(SCENARIOS[s], ag, n) for s in names for ag in a.agents.split(",")
            for n in range(a.first, a.first + a.trials)]
    load = [j for j in jobs if issubclass(j[0], LoadScenario)]
    rest = [j for j in jobs if not issubclass(j[0], LoadScenario)]
    # Templates first, one at a time per scenario, so trials do not race to make them.
    for sc in {j[0] for j in rest if issubclass(j[0], LogScenario)}:
        tpl = HERE / "templates" / bin_dir.name / sc.name
        if not tpl.exists():
            print("making template", sc.name, flush=True)
    with open(HERE / "results" / f"{a.bin}.jsonl", "a") as results:
        with ThreadPoolExecutor(a.parallel) as ex:
            logs = sorted({j[0] for j in rest if issubclass(j[0], LogScenario)}, key=lambda s: s.name)
            list(ex.map(lambda sc: prepare_template(sc, bin_dir), logs))
            list(ex.map(lambda j: safe(one, *j, bin_dir, cal, results), rest))
        # Outside load disturbs everything else on the machine: one at a time, alone.
        for j in load:
            safe(one, *j, bin_dir, cal, results)


def prepare_template(sc, bin_dir):
    tpl = HERE / "templates" / bin_dir.name / sc.name
    if tpl.exists():
        return
    tmp = tpl.with_suffix(".tmp")
    shutil.rmtree(tmp, ignore_errors=True)
    t = Trial(tmp, bin_dir, sc.capacity)
    try:
        sc.setup(t)
    finally:
        t.teardown()
    tmp.rename(tpl)


def safe(f, *args):
    try:
        f(*args)
    except Exception as e:
        print("ERROR", args[0].name, args[1], args[2], repr(e), flush=True)


if __name__ == "__main__":
    main()
