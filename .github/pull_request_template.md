Task: <!-- ROADMAP id, e.g. A5. For a bug fix, replace this line with Fixes #N -->

<!-- Thanks for the pull request. Start the title with its type (pr-fix, pr-feature, pr-performance,
pr-diagnostics, pr-refactor, pr-docs or pr-tests) and the area tags, like [pr-fix][memory].
A bot turns the tags into labels (see "Labels" in AGENTS.md); an agent's pull request also takes [MULDER]. For a ROADMAP task, keep Task: <id> as the first line and put the Research section the ROADMAP asks for under it. -->

<!-- Use Fixes #N for a complete fix or Refs #N for a partial change. -->

## Contributor role (optional)

- Fluxer ID: <!-- Type !myid in the Darner Fluxer server and paste the number here. When this is merged, you get the Contributor role there. -->

## What it changes

- The problem on main: the log line, test or number that shows it, or "read from the code only":

<!-- What was wrong, and what this does about it. -->

## How it was tested

- Tested revision:
- Commands and results:
- Changes a default: no / yes, for (which cards or setups):
- A/B result, for a change of a default (on for everyone) or a speed claim, on the cards it affects: the same scene, settings and hardware, with the change off (A) and on (B). A switch that is off by default says how it was checked instead. Give fps or frame time (or a memory figure, or screenshots) for each, and how many runs:

  | | A (off) | B (on) |
  |---|---|---|
  | | | |

- Gates run on that revision (the three in AGENTS.md; there is no CI), or "none":
- Gameplay, when relevant: GPU, Series X or S profile, resolution, DLSS, frame generation, ray tracing.
- Shader wave sizes tested, when relevant: 32 and/or 64 lanes.
- Hardware dependence: likely general, may depend on (GPU, VRAM, CPU), or untested elsewhere:
- Coverage gaps:

## Checklist

- [ ] I ran this change in the game, or say below why it can't be (docs, tests only).
- [ ] This PR contains one change based on `main`.
- [ ] The diff follows `docs/asset-policy.md`.
- [ ] I recorded this PR's dependencies below.
  - Depends on: none
  <!-- Replace the indented item above with one item per prerequisite using
  "- Depends on #N (reason)". Keep this PR in draft while any prerequisite is
  unmerged. Add the same PRs in the Dependencies panel if you can edit it. -->

<!-- Address review feedback in this PR. Open a new PR for follow-up work. -->

## Checked for overlap

- [ ] I searched the open pull requests for the same issue and for the files this touches.
- Related PRs: <!-- List #N or write "none found". -->
- Replaces or overlaps: #N (why this one), or "none found"
