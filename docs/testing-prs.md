# Testing a pull request

Testing someone else's pull request is often the most useful thing you can do
(see [CONTRIBUTING.md](../CONTRIBUTING.md)). This page is for players who have
never built Darner: everything is copy and paste.

You test one **verified commit**: the commit of the pull request that was
checked before it was handed out for testing. Building that exact commit means
everyone tests the same code, and commits added to the pull request later are
not run until they have been checked too.

What you need from the person who asks for tests:

- the pull request number, written `<N>` below;
- the verified commit, the full 40-character hash, written `<COMMIT>` below;
- the switch that turns the change on, written `<SWITCH>` below (for example
  `DARNER_DS_TRIGGERS=1`), and what to look at.

## 1. First time only: install the tools

Open PowerShell, paste these three lines and wait for each one to finish:

```powershell
winget install --id Git.Git -e --accept-source-agreements --accept-package-agreements
winget install --id Rustlang.Rustup -e --accept-source-agreements --accept-package-agreements
winget install --id Microsoft.VisualStudio.2022.BuildTools -e --accept-source-agreements --accept-package-agreements --override "--wait --passive --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
```

The last line adds "Desktop development with C++" to the Build Tools; without
it the build fails. Then **close PowerShell and open a new window**, or `git`
and `cargo` are not found. The Rust version Darner needs is pinned in
`rust-toolchain.toml` and downloads by itself on the first build.

## 2. Get the pull request

In the new window, go to a folder with a few GB free. Put the number and the
hash in the second line, then paste the whole block at once:

```powershell
& {
$pr = '<N>'; $commit = '<COMMIT>'
git clone https://git.gtahub.st/TrustNo1/Darner "darner-pr$pr"
if ($LASTEXITCODE) { 'Stopped: clone failed. Is there a darner-pr folder here already?'; return }
cd "darner-pr$pr" -ErrorAction Stop
git fetch origin "refs/pull/$pr/head"
if ($LASTEXITCODE) { 'Stopped: fetch failed.'; return }
git checkout $commit
if ($LASTEXITCODE -or (git rev-parse HEAD) -ne $commit) { 'Stopped: the PR changed after review. Wait for a new verified commit.'; return }
.\Get-NVIDIA-DLSS.cmd
}
```

The block stops at the first step that fails, so nothing runs on the wrong
code. If it prints a line starting with **"Stopped:"**, don't go on to step 3:

- "clone failed": a `darner-pr<N>` folder is already there. Delete it, or test
  in another folder.
- "the PR changed after review": the verified commit is no longer in the pull
  request. Wait for a new verified commit.

Git prints a note about a "detached HEAD" after the checkout. That is expected.

## 3. Build and play

Put the path to **your own** `game_scarlett_master.exe` in the second line.
The first line keeps this test's settings, logs and shader caches in a
`test-home` folder inside the clone, so your normal Darner folder is not touched.
Run both lines in the same window as step 2.

```powershell
$env:DARNER_HOME = "$PWD\test-home"
powershell -ExecutionPolicy Bypass -File scripts\play-nvidia.ps1 -Exe 'D:\Games\MyDump\game_scarlett_master.exe' -More '<SWITCH>'
```

On an AMD or Intel card, delete the `.\Get-NVIDIA-DLSS.cmd` line from the
block in step 2 and add `-Dlss off` to this line: DLSS needs an NVIDIA card, and without its files the
script says so and plays without it.

The first start builds Darner, which takes a few minutes; later starts are
quick. Because `test-home` starts empty, the first game start there compiles
shaders again: expect stutter at first, or let the preload run. To compare, run the same line **without** `-More '<SWITCH>'`, so the
change is off. Several switches go in one quoted string, separated by commas:
`-More 'DARNER_A=1,DARNER_B=1'`.

The default build (`fast`) is not fully optimised. For an fps comparison, add
`-Build release` to both runs (it takes more than 10 minutes to build), or say
that both runs used the same build.

## 4. Report

Post in the pull request, or where the test was asked for:

- what you noticed with the change on and with it off;
- your graphics card, Windows version, and anything the test asked about;
- if something went wrong, the log, attached as a file, not pasted. The
  script prints its path when it starts (`Log: ...`); it is the newest
  `darner-nvidia-*.log` in `test-home\logs\` inside the clone.

When you are done, you can delete the `darner-pr<N>` folder. With
`DARNER_HOME` set as above, your own Darner folder, settings and caches are
not changed by this. If you open a new window later, set it again before
the play line.
