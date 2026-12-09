# Contributing

Thank you for helping. One person reviews every pull request, so the most useful
thing you can do is make yours quick to check. Often, that means testing someone
else's pull request instead of opening another: [docs/testing-prs.md](docs/testing-prs.md)
shows how, step by step, without building Darner before.

**Using a coding agent?** It must follow [AGENTS.md](AGENTS.md). You're
responsible for what it posts: read the change and the description before they
go up.

## Never post

- **Anything from the game:** no files, code, shader dumps or disassembly
  ([docs/asset-policy.md](docs/asset-policy.md)). Screenshots must not be
  committed.
- **Gameplay or cutscene videos:** don't attach them to issues or pull
  requests.
- **Screenshots:** describe the problem in words and attach the log first. Add
  a screenshot only when the fault is visual and hard to describe (corruption,
  wrong colours, missing surfaces), cropped to the fault, with the time it
  happened so it can be matched to the log.
- **Where to get the game:** don't ask for or share links or sources.
- **Private information:** check logs for your Windows user name and PC name.

## Reporting a problem

1. Check [docs/troubleshooting.md](docs/troubleshooting.md), then try the latest release.
2. Search the open and closed issues. If yours is open, add your logs and
   hardware there instead of opening another.
3. Otherwise, open one issue per problem, with both logs (see the top of the
   [README](README.md)), your GPU, Windows version and release.

For published builds and known issues, see the [release notes](https://github.com/tyr0nsur/Darner/releases/latest).

## Sending a pull request

1. Search the open pull requests for the same problem and the same files. If one
   already covers it, **test that one and post your results there**.
2. Before you write code, tell others. Say on the issue that you're working on it. If
   there is no issue, open a draft pull request as soon as you have a first commit:
   start the title with `WIP:` and take it off when it's ready for review. That only
   tells others; it doesn't reserve the issue. If someone has already said they're on
   it, or has a draft open, test or review theirs instead. If a claim has had no
   activity for a while, ask on the issue before starting.
3. Make one change per pull request, on a branch from the latest `main`.
4. Fill in the template. If it fixes an issue, write `Fixes #123`. Start the title
   with tags such as `[pr-fix][memory]`; a bot turns them into labels (see "Labels" in
   [AGENTS.md](AGENTS.md)). A pull request opened by an agent also takes `[MULDER]`.
5. Say what you ran and what you didn't. If it hasn't been run in the game, say so
   plainly at the top. A change of a default (any switch or value that changes
   behaviour for users who set nothing) needs an A/B result on the cards it affects
   (change off and on, same scene, settings and hardware), measured with the bench kit
   ([tools/bench-kit](tools/bench-kit/README.md)). A switch that is off by
   default says how it was checked. A docs-only or tests-only change says so and
   needs no A/B result.
6. Before opening another, update or close any of yours that conflict with `main`,
   and close any that are no longer needed. To change a pull request, push to its
   branch; don't open a new one.
7. Want the Contributor role on our Fluxer server? Put your Fluxer ID in the pull
   request (the template has a line for it; type `!myid` in the server to get it).
   The role is given automatically once the pull request is merged.

**There is no CI.** Say which of the three gates in [AGENTS.md](AGENTS.md) you ran, and
on which commit.
