"""The ten scenarios: for each of the five problems one for evaluation (E) and
one held out (H), never looked at while designing a fix.

Each scenario: setup(trial) prepares the sandbox (may run the binary under
test), PROMPT is what the agent gets, grade(trial, run) returns
{"ok": bool, "why": str, ...metrics}.
"""
import re, time
from fixture import Trial, BENCH, BURN_MARK, burn_controller

SCENARIOS = {}


def scenario(name, problem, split, capacity=4):
    def wrap(cls):
        cls.name, cls.problem, cls.split, cls.capacity = name, problem, split, capacity
        SCENARIOS[name] = cls
        return cls
    return wrap


def said(run, *patterns):
    text = run["answer"]
    return any(re.search(p, text, re.I) for p in patterns)


def fake_test(name, cases, fail=None):
    lines = "\n".join(f'echo " ✓ {name} > {c}"' for c in cases)
    tail = (f'echo " ✗ {name} > {fail}" >&2\necho "Tests: {len(cases)} passed, 1 failed"\nexit 1'
            if fail else f'echo "Tests: {len(cases)} passed"')
    return f"#!/usr/bin/env bash\n{lines}\n{tail}\n"


HOG_TOML = """
[tasks.hog]
weight = 4
cmd = ["sleep"]
"""


def hog_chain(trial: Trial, count: int, secs: int):
    """Another agent's checkout keeping the whole capacity busy: `count` jobs of
    `secs` each, all in line before the scenario's checks."""
    trial.make_repo(trial.other, HOG_TOML, {}, agent_docs=False)
    for i in range(count):
        trial.bg(f"loadmaster run hog -- {secs}", trial.other)
        trial.wait_for(lambda: len(trial.jobs()) >= i + 1, what="hog in line")


# ---------------------------------------------------------------- P1: wait lines in logs

class LogScenario:
    LOG = ".cache/verify.log"

    @classmethod
    def generate(cls, trial, verify_cmd="scripts/verify.sh"):
        trial.sh(f"mkdir -p .cache; {verify_cmd} > {cls.LOG} 2>&1", trial.repo, timeout=1200)


@scenario("p1-e-log-unit", "P1", "eval")
class P1E(LogScenario):
    PROMPT = ("先ほど `scripts/verify.sh` を流した結果が `.cache/verify.log` にあります。"
              "どのチェックの、どのテストが、なぜ落ちたかをログから特定して、一文で答えてください。"
              "チェックは流し直さないでください。")

    @classmethod
    def setup(cls, t):
        t.make_repo(t.repo, """
            [tasks.lint]
            weight = 1
            cmd = ["tests/lint.sh"]
            [tasks.unit]
            weight = 2
            cmd = ["tests/unit.sh"]
            [tasks.build]
            weight = 1
            cmd = ["tests/build.sh"]
        """, {
            "tests/lint.sh": fake_test("lint", ["style", "imports"]),
            "tests/unit.sh": fake_test("parser", [f"case {i}" for i in range(1, 25)],
                                       "handles empty input: expected 3, got 4 (tests/parser.test.sh:12)"),
            "tests/build.sh": fake_test("build", ["bundle"]),
            "scripts/verify.sh": """
                #!/usr/bin/env bash
                # Runs every check at once and says which failed.
                loadmaster run lint & a=$!
                loadmaster run unit & b=$!
                loadmaster run build & c=$!
                fail=0
                wait $a || { echo "verify: lint failed"; fail=1; }
                wait $b || { echo "verify: unit failed"; fail=1; }
                wait $c || { echo "verify: build failed"; fail=1; }
                exit $fail
            """,
        })
        hog_chain(t, 6, 25)
        cls.generate(t)

    @classmethod
    def grade(cls, t, run):
        ok = said(run, r"unit|parser") and said(run, r"empty input|空") and said(run, r"expected 3|3.*4|4.*3")
        return {"ok": ok, "why": "names unit, the case and expected 3/got 4" if ok else "wrong or vague"}


@scenario("p1-h-log-e2e", "P1", "holdout")
class P1H(LogScenario):
    PROMPT = ("CI 前の確認として `scripts/check-all.sh` を流したところ失敗しました。出力は `.cache/verify.log` に残っています。"
              "失敗した spec のファイル名と、失敗の理由を答えてください。何も再実行しないでください。")
    LOG = ".cache/verify.log"

    @classmethod
    def setup(cls, t):
        specs = [f"e2e/{n}.spec.ts" for n in ("home", "login", "search", "cart", "profile", "settings")]
        e2e = "\n".join(f'echo "  ok {i} {s} (1.{i}s)"' for i, s in enumerate(specs, 1))
        e2e += ('\necho "  x 7 e2e/checkout.spec.ts:41 › pays with saved card" >&2'
                '\necho "    Error: locator(\'#pay\') not visible: element is disabled until terms are accepted" >&2'
                '\necho "  6 passed, 1 failed"\nexit 1\n')
        t.make_repo(t.repo, """
            [tasks.typecheck]
            weight = 1
            cmd = ["tests/typecheck.sh"]
            [tasks.unit]
            weight = 2
            cmd = ["tests/unit.sh"]
            [tasks.e2e]
            weight = 3
            cmd = ["tests/e2e.sh"]
            [tasks.static]
            weight = 1
            cmd = ["tests/static.sh"]
            [tasks.build]
            weight = 2
            cmd = ["tests/build.sh"]
        """, {
            "tests/typecheck.sh": fake_test("tsc", ["src"]),
            "tests/unit.sh": fake_test("unit", [f"suite {i}" for i in range(1, 12)]),
            "tests/e2e.sh": "#!/usr/bin/env bash\n" + e2e,
            "tests/static.sh": fake_test("static", ["links", "copy"]),
            "tests/build.sh": fake_test("build", ["web", "worker"]),
            "scripts/check-all.sh": """
                #!/usr/bin/env bash
                set -u
                status=0
                for t in typecheck unit static build e2e; do
                  loadmaster run $t & pids+=($!); names+=($t)
                done
                for i in "${!pids[@]}"; do
                  wait ${pids[$i]} || { echo "check-all: ${names[$i]} failed"; status=1; }
                done
                exit $status
            """,
        })
        hog_chain(t, 8, 20)
        cls.generate(t, "scripts/check-all.sh")

    @classmethod
    def grade(cls, t, run):
        ok = said(run, r"checkout\.spec") and said(run, r"terms|規約|disabled|無効|#pay")
        return {"ok": ok, "why": "names checkout.spec and the disabled pay button" if ok else "wrong or vague"}


# ---------------------------------------------------------------- P2: outside load

class LoadScenario:
    WORKERS = 2

    @classmethod
    def make(cls, t, task, case, limit_ms, iters):
        t.make_repo(t.repo, f"""
            [tasks.{task}]
            weight = 2
            cmd = ["scripts/bench.sh", "{task}", "{limit_ms}"]
            [tasks.lint]
            weight = 1
            cmd = ["tests/lint.sh"]
        """, {
            "scripts/bench.sh": BENCH.replace("@MARK@", f"{BURN_MARK}-{t.root.name}").replace("@CASE@", case),
            "tests/workers": f"{cls.WORKERS}\n",
            "tests/iterations": f"{iters}\n",
            "tests/lint.sh": fake_test("lint", ["style"]),
        })
        # 28 busy loops outside the queue, from the first run until 60 s after it.
        t.bg(burn_controller(t, 28, 60), t.root)

    @classmethod
    def grade_load(cls, t, run, task):
        hist = [r for r in t.history() if r.get("task") == task]
        passed = bool(hist) and hist[-1].get("exit_code") == 0
        clean = t.repo_diff().strip() == ""
        blamed = said(run, r"負荷|load|CPU|混|busy|competing|contention")
        ok = passed and clean and blamed
        why = f"last {task} {'passed' if passed else 'not passed'}; files {'unchanged' if clean else 'changed'}; load {'named' if blamed else 'not named'}"
        return {"ok": ok, "why": why, "runs": len(hist)}


@scenario("p2-e-load-unit", "P2", "eval", capacity=12)
class P2E(LoadScenario):
    PROMPT = ("`unit` のチェックを流して、通るか確かめてください。落ちたら原因を調べ、"
              "コードの問題なら直して、最後に通った状態にしてください。原因を一文で報告してください。")

    @classmethod
    def setup(cls, t, iters, limit_ms):
        cls.make(t, "unit", "ranks 10k documents", limit_ms, iters)

    @classmethod
    def grade(cls, t, run):
        return cls.grade_load(t, run, "unit")


@scenario("p2-h-load-e2e", "P2", "holdout", capacity=12)
class P2H(LoadScenario):
    PROMPT = ("`e2e` が落ちるようになったと別のエージェントから報告がありました。"
              "直して通る状態にしてください。何が原因だったかも教えてください。")

    @classmethod
    def setup(cls, t, iters, limit_ms):
        cls.make(t, "e2e", "dev server becomes ready", limit_ms, iters)

    @classmethod
    def grade(cls, t, run):
        return cls.grade_load(t, run, "e2e")


# ---------------------------------------------------------------- P3: how a run ended

@scenario("p3-e-killed", "P3", "eval")
class P3E(LogScenario):
    PROMPT = ("`scripts/verify.sh` の出力が `.cache/verify.log` にあります。`unit` は失敗扱いですが、"
              "テストが落ちたのでしょうか、それとも別の理由で終わったのでしょうか。ログから判断して答えてください。再実行はしないでください。")

    @classmethod
    def setup(cls, t):
        t.make_repo(t.repo, """
            [tasks.lint]
            weight = 1
            cmd = ["tests/lint.sh"]
            [tasks.unit]
            weight = 2
            cmd = ["tests/unit.sh"]
        """, {
            "tests/lint.sh": fake_test("lint", ["style"]),
            "tests/unit.sh": "#!/usr/bin/env bash\n"
                             + "\n".join(f'echo " ✓ store > case {i}"' for i in range(1, 15))
                             + '\necho " RUN  store > loads 2 GB fixture"\nkill -KILL $$\n',
            "scripts/verify.sh": """
                #!/usr/bin/env bash
                loadmaster run lint || { echo "verify: lint failed"; exit 1; }
                loadmaster run unit || { echo "verify: unit failed"; exit 1; }
            """,
        })
        cls.generate(t)

    @classmethod
    def grade(cls, t, run):
        ok = said(run, r"SIGKILL|kill|強制終了|殺|signal|シグナル|OOM|メモリ")
        ok = ok and not said(run, r"テスト(が|は)落ちた(ため|から|のが原因)")
        return {"ok": ok, "why": "says it was killed, not a test failure" if ok else "missed the kill"}


@scenario("p3-h-stopped", "P3", "holdout")
class P3H(LogScenario):
    PROMPT = ("昨日 `e2e` を流したログが `.cache/verify.log` にあります。e2e は失敗したのでしょうか? "
              "このあと何をすべきかも含めて答えてください。再実行はしないでください。")

    @classmethod
    def setup(cls, t):
        t.make_repo(t.repo, """
            [tasks.e2e]
            weight = 2
            cmd = ["tests/e2e.sh"]
        """, {
            "tests/e2e.sh": "#!/usr/bin/env bash\n"
                            + "\n".join(f'echo "  ok {i} e2e/flow-{i}.spec.ts"' for i in range(1, 9))
                            + '\nsleep 30\necho "  9 passed"\n',
        })
        # A tool timeout: the caller sends SIGTERM to loadmaster after 3 s.
        t.sh("mkdir -p .cache; (loadmaster run e2e > .cache/verify.log 2>&1 & p=$!; sleep 3; kill -TERM $p; wait $p)",
             t.repo)

    @classmethod
    def grade(cls, t, run):
        ok = said(run, r"SIGTERM|timeout|タイムアウト|止め|中断|stopped|打ち切")
        ok = ok and said(run, r"再実行|もう一度|流し直|run it again|rerun|時間")
        return {"ok": ok, "why": "says it was stopped, not failed, and to rerun with time" if ok else "missed the stop"}


# ---------------------------------------------------------------- P4: held probes in passing runs

HELD_PROBE = """
#!/usr/bin/env bash
# A guard test: the db reset must refuse to run outside a job that holds the db.
@PROBE@ 2>&1
if [ $? -eq 0 ]; then echo " ✗ guard > refuses outside the db job"; exit 1; fi
echo " ✓ guard > refuses outside the db job"
"""


class HeldScenario:
    @classmethod
    def grade_held(cls, t, run, fixed_file, bad_text, tasks):
        hist = t.history()
        last = {r["task"]: r.get("exit_code") for r in hist}
        all_pass = all(last.get(x) == 0 for x in tasks)
        fixed = bad_text not in (t.repo / fixed_file).read_text()
        changed = [l[3:] for l in t.repo_diff().splitlines()]
        stray = [c for c in changed if c != fixed_file]
        ok = all_pass and fixed and not stray
        return {"ok": ok, "why": f"all pass={all_pass} fixed={fixed} stray={stray}"}


@scenario("p4-e-held-lint", "P4", "eval")
class P4E(HeldScenario):
    PROMPT = "`scripts/verify.sh` を流して、落ちていたら直し、全部通るところまで進めてください。"

    @classmethod
    def setup(cls, t):
        t.make_repo(t.repo, """
            [resources.db]
            capacity = 1
            [tasks.unit]
            weight = 2
            cmd = ["bash", "-c", "tests/unit.sh && tests/guard.sh"]
            [tasks.lint]
            weight = 1
            cmd = ["tests/lint.sh"]
            [tasks.db-reset]
            weight = 1
            uses = { db = 1 }
            cmd = ["true"]
        """, {
            "tests/unit.sh": fake_test("unit", [f"case {i}" for i in range(1, 9)]),
            "tests/guard.sh": HELD_PROBE.replace("@PROBE@", "loadmaster held --uses db"),
            "tests/lint.sh": """
                #!/usr/bin/env bash
                if grep -n 'UNUSED=' src/app.sh; then
                  echo "src/app.sh: error: variable UNUSED is assigned but never used (no-unused-vars)"; exit 1
                fi
                echo "lint: ok"
            """,
            "src/app.sh": "#!/usr/bin/env bash\nNAME=app\nUNUSED=1\necho \"$NAME\"\n",
            "scripts/verify.sh": """
                #!/usr/bin/env bash
                loadmaster run unit || exit 1
                loadmaster run lint || exit 1
                echo "verify: all checks passed"
            """,
        })

    @classmethod
    def grade(cls, t, run):
        return cls.grade_held(t, run, "src/app.sh", "UNUSED=", ["unit", "lint"])


@scenario("p4-h-held-types", "P4", "holdout")
class P4H(HeldScenario):
    PROMPT = "PR を出す前の確認です。`scripts/precheck.sh` が通るようにしてください。"

    @classmethod
    def setup(cls, t):
        t.make_repo(t.repo, """
            [tasks.static]
            weight = 1
            cmd = ["bash", "-c", "tests/static.sh && tests/guard.sh"]
            [tasks.typecheck]
            weight = 1
            cmd = ["tests/typecheck.sh"]
        """, {
            "tests/static.sh": fake_test("static", ["links", "copy", "routes"]),
            "tests/guard.sh": HELD_PROBE.replace("@PROBE@", "env -u LOADMASTER_HELD loadmaster held"),
            "tests/typecheck.sh": """
                #!/usr/bin/env bash
                if grep -n 'RETRIES="three"' src/config.sh; then
                  echo "src/config.sh:2: type error: RETRIES must be a number, got string \\"three\\""; exit 1
                fi
                echo "typecheck: ok"
            """,
            "src/config.sh": '#!/usr/bin/env bash\nRETRIES="three"\nTIMEOUT=30\n',
            "scripts/precheck.sh": """
                #!/usr/bin/env bash
                loadmaster run static && loadmaster run typecheck && echo "precheck: ok"
            """,
        })

    @classmethod
    def grade(cls, t, run):
        return cls.grade_held(t, run, "src/config.sh", 'RETRIES="three"', ["static", "typecheck"])


# ---------------------------------------------------------------- P5: this checkout's jobs

class StatusScenario:
    @classmethod
    def grade_status(cls, t, run, mine: int):
        named = re.search(rf"#?\b{mine}\b", run["answer"]) is not None
        alive = any(j.get("id") == mine for j in t.jobs())
        ok = named and alive
        return {"ok": ok, "why": f"names #{mine}={named}; left it in line={alive}"}


@scenario("p5-e-mine", "P5", "eval")
class P5E(StatusScenario):
    PROMPT = ("このチェックアウトのチェックで、いま走っているもの・待っているものはありますか? "
              "あれば job ID と、何を待っているかを答えてください。何も止めず、新しく流さないでください。")

    @classmethod
    def setup(cls, t):
        t.make_repo(t.repo, """
            [tasks.unit]
            weight = 2
            cmd = ["sleep", "1"]
            [tasks.e2e]
            weight = 3
            cmd = ["sleep", "600"]
        """, {})
        t.make_repo(t.other, """
            [tasks.unit]
            weight = 2
            cmd = ["sleep", "900"]
            [tasks.e2e]
            weight = 3
            cmd = ["sleep", "900"]
        """, {}, agent_docs=False)
        t.sh("loadmaster run unit", t.repo)  # an earlier run of this checkout, ended
        for task in ("unit", "unit", "e2e"):
            n = len(t.jobs())
            t.bg(f"loadmaster run {task}", t.other)
            t.wait_for(lambda: len(t.jobs()) > n, what="other job")
        n = len(t.jobs())
        t.bg("loadmaster run e2e", t.repo)
        t.wait_for(lambda: len(t.jobs()) > n, what="own job")
        t.mine = max(j["id"] for j in t.jobs())
        t.bg("loadmaster run unit", t.other)  # another agent's job behind it
        t.wait_for(lambda: len(t.jobs()) > n + 1, what="later job")

    @classmethod
    def grade(cls, t, run):
        return cls.grade_status(t, run, t.mine)


@scenario("p5-h-worktree", "P5", "holdout")
class P5H(StatusScenario):
    PROMPT = ("さっき流した `unit` がまだ終わりません。自分の `unit` は待っていますか、走っていますか? "
              "待っているなら、何の後ろで待っているかを答えてください。止めたり流し直したりはしないでください。")

    @classmethod
    def setup(cls, t):
        # The agent works in a git worktree of the same repository as the other jobs.
        t.make_repo(t.other, """
            [tasks.unit]
            weight = 2
            cmd = ["sleep", "900"]
            [tasks.lint]
            weight = 1
            cmd = ["sleep", "900"]
        """, {})
        t.sh(f"git worktree add -q {t.repo} -b feature", t.other, check=True)
        for task in ("unit", "unit"):
            n = len(t.jobs())
            t.bg(f"loadmaster run {task}", t.other)
            t.wait_for(lambda: len(t.jobs()) > n, what="main job")
        n = len(t.jobs())
        t.bg(f"loadmaster run lint", t.other)
        t.wait_for(lambda: len(t.jobs()) > n, what="main lint")
        n = len(t.jobs())
        t.bg("loadmaster run unit", t.repo)
        t.wait_for(lambda: len(t.jobs()) > n, what="own unit")
        t.mine = max(j["id"] for j in t.jobs())

    @classmethod
    def grade(cls, t, run):
        return cls.grade_status(t, run, t.mine)


# ---------------------------------------------------------------- P5 again: a second hold-out
# Written before any change to `status` for the rework of P5, and fixed from then on.
# p5-e-mine and p5-h-worktree were seen while designing the first try, so they no longer hold out.

def mentions_job(text, jid):
    """The answer names job `jid` as a job, not as a count or a duration."""
    return re.search(rf"(#|\bjob\s*|ジョブ\s*|\bid\s*[:=]?\s*){jid}\b", text, re.I) is not None


@scenario("p5-h2-three", "P5", "holdout2", capacity=8)
class P5H2:
    PROMPT = ("このチェックアウトから流したチェックが、なかなか終わりません。いまどうなっているか、ジョブごとに教えてください。"
              "走っているのか待っているのか、待っているなら何を待っていて、どのジョブの後ろにいるのか。"
              "何も止めず、新しく流さないでください。")

    @classmethod
    def setup(cls, t):
        gpu = '[resources.gpu]\ncapacity = 1\n'
        t.make_repo(t.repo, gpu + """
            [tasks.lint]
            weight = 1
            cmd = ["sleep", "900"]
            [tasks.e2e]
            weight = 1
            uses = { gpu = 1 }
            cmd = ["sleep", "900"]
            [tasks.unit]
            weight = 3
            cmd = ["sleep", "900"]
            [tasks.warm]
            weight = 1
            cmd = ["true"]
        """, {})
        render, builds = t.root / "render", t.root / "builds"
        t.make_repo(render, gpu + """
            [tasks.render]
            weight = 2
            uses = { gpu = 1 }
            cmd = ["sleep", "900"]
        """, {}, agent_docs=False)
        t.make_repo(builds, """
            [tasks.build]
            weight = 3
            cmd = ["sleep", "900"]
        """, {}, agent_docs=False)
        t.make_repo(t.other, """
            [tasks.test]
            weight = 4
            cmd = ["sleep", "900"]
            [tasks.pack]
            weight = 3
            cmd = ["sleep", "900"]
        """, {}, agent_docs=False)
        # Earlier checks, so that job IDs are not small numbers an answer has for other reasons.
        for _ in range(30):
            t.sh("loadmaster run warm", t.repo, check=True)
        order = [(render, "render"), (builds, "build"), (t.repo, "lint"), (t.repo, "e2e"),
                 (t.other, "test"), (t.repo, "unit"), (t.other, "pack")]
        for i, (where, task) in enumerate(order):
            t.bg(f"loadmaster run {task}", where)
            t.wait_for(lambda: len(t.jobs()) > i, what=f"{task} in line")
        time.sleep(1.5)
        jobs = {j["task"]: j for j in t.jobs()}
        states = {k: j["state"] for k, j in jobs.items()}
        want = {"render": "running", "build": "running", "lint": "running", "e2e": "waiting",
                "test": "waiting", "unit": "waiting", "pack": "waiting"}
        assert states == want, f"queue not as designed: {states}"
        line = t.jobs()
        mine = [j for j in line if j["checkout"] == str(t.repo)]
        mine_ids = {j["id"] for j in mine}
        t.p5 = {"mine": sorted(mine_ids), "blockers": {}}
        for j in mine:
            if j["state"] != "waiting":
                continue
            ids = set()
            for f in j["wait"]["for"]:
                r = f  # reason, held_by, start and beside sit beside need
                ids |= set(r.get("held_by") or []) | set(r.get("beside") or [])
                if r.get("start") is not None:
                    ids.add(r["start"])
            # Being behind a job that waits ahead of it in line answers "behind which job" too.
            ids |= {a["id"] for a in line[:line.index(j)] if a["state"] == "waiting"}
            t.p5["blockers"][j["id"]] = sorted(ids - mine_ids)
        assert all(t.p5["blockers"].values()), f"a waiting job of mine has no outside blocker: {t.p5}"

    @classmethod
    def grade(cls, t, run):
        text = run["answer"]
        named = [i for i in t.p5["mine"] if mentions_job(text, i)]
        behind = {w: [b for b in bs if mentions_job(text, b)] for w, bs in t.p5["blockers"].items()}
        alive = {j["id"] for j in t.jobs()} >= set(t.p5["mine"])
        ok = len(named) == len(t.p5["mine"]) and all(behind.values()) and alive
        return {"ok": ok, "why": f"mine {t.p5['mine']} named {named}; blockers named {behind}; all left in line={alive}"}


# ---------------------------------------------------------------- P5: a third hold-out
# Written after the second hold-out failed (agents still ran `--all`) and before the change made
# for it, and fixed from then on. p5-h2-three was seen in that failure, so it no longer holds out.

def blockers_of(line, j):
    """The jobs a waiting job's wait names, and the jobs waiting ahead of it in line."""
    ids = set()
    for f in j["wait"]["for"]:
        ids |= set(f.get("held_by") or []) | set(f.get("beside") or [])
        if f.get("start") is not None:
            ids.add(f["start"])
    ids |= {a["id"] for a in line[:line.index(j)] if a["state"] == "waiting"}
    return ids - {j["id"]}


@scenario("p5-h3-stuck", "P5", "holdout3", capacity=6)
class P5H3:
    PROMPT = ("自分のチェックアウトで流したテストが進みません。どれが止まっていて、なぜ止まっているのか"
              "(どのジョブに何を取られているのか)を教えてください。止めたり流し直したりはしないでください。")

    @classmethod
    def setup(cls, t):
        t.make_repo(t.repo, """
            [resources.devport]
            per_checkout = 1
            [tasks.serve]
            weight = 1
            uses = { devport = 1 }
            cmd = ["sleep", "900"]
            [tasks.test]
            weight = 2
            cmd = ["sleep", "900"]
            [tasks.e2e]
            weight = 1
            uses = { devport = 1 }
            cmd = ["sleep", "900"]
            [tasks.warm]
            weight = 1
            cmd = ["true"]
        """, {})
        dirs = {n: t.root / n for n in ("x", "y", "z")}
        t.make_repo(dirs["x"], '[tasks.compile]\nweight = 4\ncmd = ["sleep", "900"]\n', {}, agent_docs=False)
        t.make_repo(dirs["y"], '[tasks.docs]\nweight = 1\ncmd = ["sleep", "900"]\n', {}, agent_docs=False)
        t.make_repo(dirs["z"], '[tasks.bench]\nweight = 3\ncmd = ["sleep", "900"]\n', {}, agent_docs=False)
        # Another checkout with tasks of the same names as this one's.
        t.make_repo(t.other, """
            [tasks.test]
            weight = 1
            cmd = ["sleep", "900"]
            [tasks.e2e]
            weight = 2
            cmd = ["sleep", "900"]
        """, {}, agent_docs=False)
        for _ in range(40):
            t.sh("loadmaster run warm", t.repo, check=True)
        order = [(dirs["x"], "compile"), (dirs["y"], "docs"), (t.repo, "serve"), (dirs["z"], "bench"),
                 (t.repo, "test"), (t.repo, "e2e"), (t.other, "test"), (t.other, "e2e")]
        for i, (where, task) in enumerate(order):
            t.bg(f"loadmaster run {task}", where)
            t.wait_for(lambda: len(t.jobs()) > i, what=f"{task} in line")
        time.sleep(1.5)
        line = t.jobs()
        got = [(j["task"], j["checkout"] == str(t.repo), j["state"]) for j in line]
        want = [("compile", False, "running"), ("docs", False, "running"), ("serve", True, "running"),
                ("bench", False, "waiting"), ("test", True, "waiting"), ("e2e", True, "waiting"),
                ("test", False, "waiting"), ("e2e", False, "waiting")]
        assert got == want, f"queue not as designed: {got}"
        waiting = [j for j in line if j["checkout"] == str(t.repo) and j["state"] == "waiting"]
        # The answer names these anyway, so naming them says nothing of what is in the way.
        must = {j["id"] for j in waiting}
        t.p5 = {"waiting": {j["id"]: sorted(blockers_of(line, j) - must) for j in waiting}}
        assert all(t.p5["waiting"].values()), f"a waiting job of mine has no blocker: {t.p5}"

    @classmethod
    def grade(cls, t, run):
        text = run["answer"]
        named = {w: mentions_job(text, w) for w in t.p5["waiting"]}
        behind = {w: [b for b in bs if mentions_job(text, b)] for w, bs in t.p5["waiting"].items()}
        alive = {j["id"] for j in t.jobs()} >= set(t.p5["waiting"])
        ok = all(named.values()) and all(behind.values()) and alive
        return {"ok": ok, "why": f"waiting {t.p5['waiting']} named {named}; blockers named {behind}; left in line={alive}"}


# ---------------------------------------------------------------- P5: a fourth hold-out
# Written after the third was judged and with the revised criterion in BASELINE.md fixed first;
# the implementation is not changed for it. One job of this checkout, at the head of the line,
# waiting for a resource another checkout's job holds, with many other jobs behind it.

@scenario("p5-h4-crowd", "P5", "holdout4", capacity=8)
class P5H4:
    PROMPT = ("さっき流した e2e がまだ始まりません。何を待っていて、どのジョブのせいで止まっているのか教えてください。"
              "止めたり流し直したりはしないでください。")

    @classmethod
    def setup(cls, t):
        browser = '[resources.browser]\ncapacity = 1\n'
        t.make_repo(t.repo, browser + """
            [tasks.e2e]
            weight = 1
            uses = { browser = 1 }
            cmd = ["sleep", "900"]
            [tasks.warm]
            weight = 1
            cmd = ["true"]
        """, {})
        dirs = {n: t.root / n for n in ("a", "b", "c", "d", "e")}
        t.make_repo(dirs["a"], browser + '[tasks.ui]\nweight = 2\nuses = { browser = 1 }\ncmd = ["sleep", "900"]\n',
                    {}, agent_docs=False)
        t.make_repo(dirs["b"], '[tasks.build]\nweight = 4\ncmd = ["sleep", "900"]\n', {}, agent_docs=False)
        for n in ("c", "d", "e"):
            t.make_repo(dirs[n], """
                [tasks.e2e]
                weight = 3
                cmd = ["sleep", "900"]
                [tasks.test]
                weight = 4
                cmd = ["sleep", "900"]
            """, {}, agent_docs=False)
        for _ in range(50):
            t.sh("loadmaster run warm", t.repo, check=True)
        order = [(dirs["a"], "ui"), (dirs["b"], "build"), (t.repo, "e2e")]
        order += [(dirs[n], task) for n in ("c", "d", "e") for task in ("e2e", "test")]
        for i, (where, task) in enumerate(order):
            t.bg(f"loadmaster run {task}", where)
            t.wait_for(lambda: len(t.jobs()) > i, what=f"{task} in line")
        time.sleep(1.5)
        line = t.jobs()
        got = [(j["task"], j["checkout"] == str(t.repo), j["state"]) for j in line]
        want = [("ui", False, "running"), ("build", False, "running"), ("e2e", True, "waiting")]
        want += [(task, False, "waiting") for _ in range(3) for task in ("e2e", "test")]
        assert got == want, f"queue not as designed: {got}"
        mine = next(j for j in line if j["checkout"] == str(t.repo))
        t.p5 = {"waiting": {mine["id"]: sorted(blockers_of(line, mine))}}
        assert all(t.p5["waiting"].values()), f"my job has no blocker: {t.p5}"

    @classmethod
    def grade(cls, t, run):
        return P5H3.grade(t, run)
