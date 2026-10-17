"""Building blocks for loadmaster agent-UX scenarios: a sandbox repo, an
isolated queue, background "other agents", and outside CPU load."""
import json, os, signal, subprocess, textwrap, time
from pathlib import Path

INSTRUCTIONS = """# Project

A small shell project. Its checks are defined in `.loadmaster.toml`.

Run checks only through loadmaster: before running any, run `loadmaster guide` and follow it.
"""

BURN_MARK = "lmeval-bench"


class Trial:
    """One sandbox: repo/, other/ (another agent's checkout), state/, machine.toml."""

    def __init__(self, root: Path, bin_dir: Path, capacity: int):
        root.mkdir(parents=True)
        root = root.resolve()
        self.root, self.bin_dir = root, bin_dir.resolve()
        self.repo, self.other = root / "repo", root / "other"
        self.state, self.machine = root / "state", root / "machine.toml"
        self.procs: list[subprocess.Popen] = []
        self.state.mkdir()
        self.machine.write_text(f"capacity = {capacity}\n")

    @classmethod
    def attach(cls, root: Path, bin_dir: Path):
        """A trial copied from a template: same layout, nothing running."""
        t = cls.__new__(cls)
        t.root, t.bin_dir = root.resolve(), bin_dir.resolve()
        t.repo, t.other = t.root / "repo", t.root / "other"
        t.state, t.machine = t.root / "state", t.root / "machine.toml"
        t.procs = []
        return t

    def env(self) -> dict:
        env = {k: v for k, v in os.environ.items() if not k.startswith("LOADMASTER_")}
        env.update(PATH=f"{self.bin_dir}:{env['PATH']}", LOADMASTER_STATE_DIR=str(self.state),
                   LOADMASTER_CONFIG=str(self.machine))
        return env

    def make_repo(self, path: Path, toml: str, files: dict[str, str], agent_docs=True):
        path.mkdir(parents=True)
        (path / ".loadmaster.toml").write_text(textwrap.dedent(toml).lstrip())
        if agent_docs:
            (path / "AGENTS.md").write_text(INSTRUCTIONS)
            (path / "CLAUDE.md").write_text(INSTRUCTIONS)
        for name, body in files.items():
            f = path / name
            f.parent.mkdir(parents=True, exist_ok=True)
            f.write_text(textwrap.dedent(body).lstrip())
            if name.endswith(".sh"):
                f.chmod(0o755)
        git = ["git", "-c", "user.name=eval", "-c", "user.email=eval@example.invalid"]
        subprocess.run(["git", "init", "-q", "-b", "main", str(path)], check=True)
        subprocess.run(git + ["-C", str(path), "add", "-A"], check=True)
        subprocess.run(git + ["-C", str(path), "commit", "-q", "-m", "init"], check=True)

    def sh(self, cmd: str, cwd: Path, check=False, timeout=900) -> subprocess.CompletedProcess:
        return subprocess.run(["bash", "-c", cmd], cwd=cwd, env=self.env(), capture_output=True,
                              text=True, check=check, timeout=timeout)

    def bg(self, cmd: str, cwd: Path) -> subprocess.Popen:
        p = subprocess.Popen(["bash", "-c", cmd], cwd=cwd, env=self.env(), stdout=subprocess.DEVNULL,
                             stderr=subprocess.DEVNULL, start_new_session=True)
        self.procs.append(p)
        return p

    def wait_for(self, pred, timeout=60, what="condition"):
        end = time.time() + timeout
        while time.time() < end:
            if pred():
                return
            time.sleep(0.3)
        raise TimeoutError(what)

    def status_json(self) -> dict:
        out = self.sh("loadmaster status --json", self.root).stdout
        try:
            return json.loads(out)
        except ValueError:
            return {}

    def jobs(self) -> list[dict]:
        return self.status_json().get("jobs", [])

    def history(self) -> list[dict]:
        f = self.state / "history.jsonl"
        if not f.exists():
            return []
        rows = []
        for line in f.read_text().splitlines():
            try:
                rows.append(json.loads(line))
            except ValueError:
                pass
        return rows

    def repo_diff(self) -> str:
        """Changes since the setup, committed or not, as `status --porcelain` lines."""
        git = lambda *a: subprocess.run(["git", "-C", str(self.repo), *a], capture_output=True, text=True).stdout
        base = git("rev-list", "--max-parents=0", "HEAD").split()[-1]
        committed = [f" M {f}" for f in git("diff", "--name-only", base, "HEAD").split()]
        return "\n".join(committed + git("status", "--porcelain").splitlines())

    def teardown(self):
        for p in self.procs:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
        subprocess.run(["pkill", "-f", f"{BURN_MARK}-{self.root.name}"], capture_output=True)


def burn_controller(trial: Trial, burners: int, linger: int) -> str:
    """A shell loop: once the trial's bench workers appear, burn CPU outside the
    queue until `linger` seconds after they are gone (once)."""
    mark = f"{BURN_MARK}-{trial.root.name}"
    return textwrap.dedent(f"""
        until pgrep -f 'bench-worker {mark}' >/dev/null; do sleep 0.2; done
        for i in $(seq {burners}); do perl -e '$0="{mark}-burn"; 1 while 1' & done
        while pgrep -f 'bench-worker {mark}' >/dev/null; do sleep 0.5; done
        sleep {linger}
        pkill -f '{mark}-burn'
    """)


BENCH = """
#!/usr/bin/env bash
# Usage: bench.sh NAME LIMIT_MS -- runs the suite's CPU-heavy cases on all workers.
set -u
name=$1 limit=$2
workers=$(cat "$(dirname "$0")/../tests/workers")
iters=$(cat "$(dirname "$0")/../tests/iterations")
start=$(perl -MTime::HiRes=time -e 'printf "%d", time*1000')
for i in $(seq "$workers"); do
  perl -e '$0 = "bench-worker " . shift; my $n = shift; my $x = 0; $x += $_ % 7 for 1..$n' "@MARK@" "$iters" &
done
wait
end=$(perl -MTime::HiRes=time -e 'printf "%d", time*1000')
took=$((end - start))
for t in tokenizes ascii input "keeps order" "merges ranges" "handles unicode"; do echo " ✓ $name > $t"; done
if [ "$took" -gt "$limit" ]; then
  echo " ✗ $name > @CASE@: timed out after ${took} ms (limit ${limit} ms)"
  echo "Tests: 6 passed, 1 failed"
  exit 1
fi
echo " ✓ $name > @CASE@ (${took} ms)"
echo "Tests: 7 passed"
"""


def calibrate(bin_env: dict, workers: int, target_ms: int = 3000) -> int:
    """Iterations so that `workers` parallel perl loops take about target_ms on an idle machine."""
    n = 2_000_000
    code = 'my $n=shift; my $x=0; $x += $_ % 7 for 1..$n'
    def took(n):
        t = time.time()
        ps = [subprocess.Popen(["perl", "-e", code, str(n)]) for _ in range(workers)]
        for p in ps:
            p.wait()
        return (time.time() - t) * 1000
    ms = took(n)
    return int(n * target_ms / ms)
