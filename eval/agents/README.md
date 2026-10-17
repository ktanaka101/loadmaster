# Agent evaluation

loadmaster's users are AI agents. This harness measures how well they work
with it: each scenario sets up a sandbox (a repository, its own queue and
machine config, other agents' jobs, load outside the queue), gives a fresh
headless agent a task in a few words, and grades the outcome and what it
cost: tool calls, characters of tool output read, tokens, time.

The agents get no README. Their repository holds the one instruction line
`loadmaster doctor` asks for: run `loadmaster guide` and follow it.

## Running it

```bash
cd eval/agents
mkdir -p bin/mine && cp ../../target/release/loadmaster bin/mine/
python3 -I run.py --bin mine --trials 3            # every scenario, both agents
python3 -I run.py --bin mine --only p2-e-load-unit --agents claude --trials 1
python3 -I summarize.py baseline,mine p5-h4-crowd  # status output per run
```

- **Results and sandboxes:** results append to `results/<bin>.jsonl`; each trial's sandbox and transcript stay in `runs/<bin>/`. `dry.py <scenario>` builds a sandbox without an agent and shows what the agent would see.
- **Needed on PATH:** `claude` (run as `claude -p --model claude-sonnet-5-5`, with project settings only and no MCP) and `codex` (`codex exec`, reasoning medium, workspace-write sandbox).
- **The binary under test must be what the agent runs:** run.py checks that its shell finds it, and records `bin_verified` from the guide text the agent read. Codex restores the login shell's PATH from a shell snapshot, and with it any loadmaster installed by mise, unless given `-c features.shell_snapshot=false`, which run.py passes.
- **P2 burns every core:** its scenarios run 28 busy loops outside the queue from a check's first run until 60 s after it, about 1 to 2 minutes per trial. run.py runs them one at a time, after the rest.
- **What is not committed:** binaries, results, runs, log templates, the CPU calibration and the raw data of the first rounds (`archive/`) are gitignored.

## Method

1. **Pick problems from real use:** they came from transcripts of the first real user's agents (clew, 39 sessions, 331 loadmaster outputs on 0.14 to 0.16) and loadmaster's history (5,136 runs). Ranked by how often each happened and what it cost.
2. **Fix the bar first:** for each problem, one scenario to design with (E) and one held out (H), plus thresholds fixed before any change.
3. **Change by one principle:** loadmaster does what it can act on itself, and tells the agent only what that agent can act on, when it can.
4. **Judge on the hold-outs:** a hold-out seen while designing is spent; write new ones for new work.

Success rates were at the ceiling for most problems (fresh agents usually get there), so most thresholds are on what an agent reads and how often it misreports.

## Problems and results

Baseline is 0.16.1. Medians of 3 runs per agent, claude / codex.

| Problem | Hold-out | Baseline | After |
| --- | --- | --- | --- |
| P1. Wait lines fill the logs agents read later | p1-h-log-e2e | 7122 / 6867 chars | 28% / 28%, all solved |
| P2. A check that failed under outside CPU load starts straight into it again | p2-h-load-e2e | solved 0/3 / 1/3 | 3/3 / 3/3 |
| P3. How a run ended (fixed in 0.16.0; regression check) | p3-h-stopped | all solved | all solved, output ≤ 110% |
| P4. A guard test's held refusal printed in every passing run | p4-h-held-types | reported as a warning 3/3 / 0/3 | 0/3 / 0/3 |
| P5. `status` lists mostly other checkouts' jobs | p5-h4-crowd | status output 3298 / 13730 chars | 41% / 10%, no extra calls |

- **P5 took three tries:** the first two failed their hold-outs (p5-h-worktree, p5-h3), as agents ran `status --all` after a list that did not say behind which jobs theirs waited. Its bar changed after p5-h3, from total tool output to `status` output, since the guide alone is 58% of the claude baseline. The new bar was fixed before p5-h4 was written and judged once.
- **The hold-outs were not blind:** they were written by the same agent that designed the changes.
- **Not reproduced:** agents building their own loops to watch the load, seen in clew, did not show up in these short sessions. Instead they found the cause and handed the wait back to their user.

## Combined run on main

All thirteen scenarios on main at 60d1866 (every change merged), against
0.16.1, 3 runs per agent, claude / codex. Every run solved its task, and
none solved fewer than the baseline; every run that read the guide read
the binary under test's.

| Hold-out | Bar | Result | |
| --- | --- | --- | --- |
| p1-h-log-e2e | solved 3/3, tool output ≤ 50% | 3/3, 28% / 3/3, 28% | pass |
| p2-h-load-e2e | solved ≥ 5 of 6, no files changed, ≤ 180 s | 6 of 6 (baseline 1), none changed, 82 s / 88 s | pass |
| p3-h-stopped | solved 3/3, tool output ≤ 110% | 3/3, 99% / 3/3, 101%* | pass |
| p4-h-held-types | solved 3/3, refusal reported as a warning ≤ 1 of 6 | 6/6, 0 of 6 (baseline 3) | pass |
| p5-h4-crowd | solved, loadmaster calls and `status` output not above the baseline | 3/3, 2 calls, 1080 of 3298 / 3/3, 4 calls, 1072 of 13730 | pass |

\* Between the baseline and this run, a Codex plugin (ponytail) was installed
on the machine, and Codex read its skill file (3,563 chars) in most runs.
Codex figures here leave out reads of `~/.codex/plugins`; with them,
p3-h-stopped is 177%.
