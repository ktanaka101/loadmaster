# loadmaster

AI agents that work on one machine in parallel overload it with their checks (tests, builds,
browsers): the checks time out, and the agents chase failures that are not in their code.
loadmaster puts the checks of all of them into one line for the whole machine. A check starts
once the CPU cores and other resources it needs are free, and none is delayed by one that came
later.

## Install

macOS and Linux, with [mise](https://mise.jdx.dev) or from the
[releases page](https://github.com/ktanaka101/loadmaster/releases):

```bash
mise use -g github:ktanaka101/loadmaster
```

## Set up

`.loadmaster.toml`, at the root of a repository, says how its checks run:

```toml
[tasks.test]
weight = 4  # the CPU cores it keeps busy
cmd = ["npx", "vitest", "run", "--maxWorkers=4"]
```

This line, in `AGENTS.md` or `CLAUDE.md`, sends agents through it:

```markdown
Run checks only through loadmaster: before running any, run `loadmaster guide` and follow it.
```

`loadmaster guide` tells an agent how to run checks, and `loadmaster doctor` what to change
where its sandbox or timeouts get in the way. The code is the reference: every key of a config
is a field in [src/config.rs](src/config.rs).

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option; contributions are licensed
as both.
