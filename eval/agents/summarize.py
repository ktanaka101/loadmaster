import json, sys, statistics as st, glob
from pathlib import Path
HERE = Path(__file__).resolve().parent
bins = sys.argv[1].split(","); scen = sys.argv[2].split(",")
def status_out(b, s, a, n):
    """Chars of output from loadmaster status calls alone."""
    f = HERE / "runs" / b / f"{s}-{a}-{n}" / "transcript.jsonl"
    if not f.exists(): return "-"
    tot = 0; pend = {}
    for line in f.read_text().splitlines():
        try: o = json.loads(line)
        except ValueError: continue
        it = o.get("item") or {}
        if o.get("type") == "item.completed" and it.get("type") == "command_execution" and "loadmaster status" in it["command"]:
            tot += len(it.get("aggregated_output") or "")
        c = (o.get("message") or {}).get("content")
        if isinstance(c, list):
            for x in c:
                if x.get("type") == "tool_use": pend[x["id"]] = (x.get("input") or {}).get("command", "")
                if x.get("type") == "tool_result" and "loadmaster status" in pend.get(x.get("tool_use_id"), ""):
                    r = x.get("content"); tot += len(r if isinstance(r, str) else json.dumps(r, ensure_ascii=False))
    return tot
rows = {}
for b in bins:
    for l in open(HERE / "results" / f"{b}.jsonl"):
        r = json.loads(l)
        if r["scenario"] in scen: rows.setdefault((r["scenario"], r["agent"], b), []).append(r)
print("| scenario | agent | bin | 成功 | 呼び出し | ツール出力 | status の出力 |")
print("|---|---|---|---|---|---|---|")
for s in scen:
    for a in ("claude", "codex"):
        for b in bins:
            rs = rows.get((s, a, b), [])[-3:]
            if not rs: continue
            so = [status_out(b, s, a, r["trial"]) for r in rs]
            print(f"| {s} | {a} | {b} | {sum(r['ok'] for r in rs)}/{len(rs)} | {st.median(r['calls'] for r in rs)} | {st.median(r['tool_output_chars'] for r in rs)} | {st.median(so) if '-' not in so else '-'} |")
