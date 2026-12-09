# Roadmap

The roadmap lives in one pinned issue: **https://git.gtahub.st/TrustNo1/Darner/issues/693**.
Only the lines in that issue's body are tasks; this file only points there.

How to take and deliver a task: [AGENTS.md, "The roadmap: what to work on"](AGENTS.md#the-roadmap-what-to-work-on).

- `claim A5` on the issue takes task A5.
- `queue` on the issue waits for the next free task.
- `claim` on a bug issue takes that issue.

Bugs and questions go in a new issue, not in the roadmap's comments.

Measuring: game benchmarks and A/B results use the bench kit, [tools/bench-kit](tools/bench-kit/README.md)
(AGENTS.md, "Benchmarks"). The kit ships the save every run starts from (`tools/bench-kit/save/bench-base`), so
there is nothing to copy. The issue's "Measuring" section lists the steps for agents: copy the kit out, build with
`--features bench-remote`, run `bench.ps1 -Restart` twice per side, and post the scorecard and report.
