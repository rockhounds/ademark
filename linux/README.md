# ADEMark on Linux

This folder runs ADEMark on a Linux box of its own, such as a rented virtual machine. The tests, prompts, timing rules
and grading are the ones the Mac uses. This folder supplies what the harness expects to find on a Mac.

**Never run this on a computer you use.** Between tests the harness moves app data aside and ends processes.

Checked on 2026-12-25 with Aoki 0.4.4, Aoki with words (`2bd46a8bf30`), Aoki without words (`e3992eafadc`), T3 Code
0.1.17 and Synara 2.7.0 on Ubuntu 24.04: every Track A test ran in smoke mode. Tracks B and C and the Bare CLI have not
run on Linux yet.

## What is here

| Path | What it does |
|---|---|
| `native/` | `ademark-native` in Rust: keys, clicks, screen capture, text reading and process sampling on X11. Same commands, JSON and exit codes as the Mac helper. |
| `bin/` | Stand-ins for the Mac commands the harness calls, such as `open`, `launchctl` and `pbcopy`. One script, `mac`, under many names. |
| `ademark-machine` | The root helper: empties the file cache, reads memory, cuts and restores the network. |
| `setup.sh` | Installs the packages and makes the `ademark` user. Run once, as root. |
| `boot` | Run as root after every start of the box. |
| `install-app` | Unpacks an AppImage into `/Applications/<name>.app`, laid out like a Mac app. |
| `session` | Starts a 1920 x 1200 virtual screen and runs a command in it, as `ademark`. |

## Run it

1. Build the helper with `cargo build --release` in `native/` and copy it to `/usr/local/bin/ademark-native`.
2. As root: `setup.sh`, `boot`, then `install-app <file.AppImage> "<App Name>" <bundle id>` for each app. Also install
   Bun, Node, `mitmdump` and Claude Code.
3. As `ademark`: `session bash`. Run everything below in that shell.
4. Open each app once, finish its first screens, quit it and save its seed (GUIDE.md §4.3).
5. `bun bench/cli.ts snapshot save --dir snapshots/clean --apply`
6. `ADEMARK_AGENT=off bun bench/cli.ts run --ade aoki --tracks A --agent claude --smoke`

Track A needs no Claude login. The replay server answers in place of the model, so
`launchctl setenv CLAUDE_CODE_OAUTH_TOKEN placeholder` is enough. `ADEMARK_AGENT=off` turns off the screen agent, which
would need a real login. None of these apps depends on it.

`aoki-words` is a build of Aoki that draws chat text with the words engine. The adapter also turns on the words message
box (`composerMorphEnabled`), which is off in a new install. Install it as `Aoki Words (Beta)`.
`aoki-main` is the commit that build starts from, without words. Install it as `Aoki Main (Beta)`. All three versions
keep their data in `~/.aoki`, so save one seed for each, with `userdata` and `bin`.

## What differs from the Mac

Compare Linux results only with Linux results from the same machine.

- **Memory** is private memory: `Pss_Anon + Pss_Shmem + SwapPss` from `/proc`. The Mac counts more. One Claude Code
  process is about 32 MB here and about 160 MB in the published Mac results.
- **Peak memory** is the highest value the sampler saw. Linux keeps no peak that matches the Mac's.
- **Wakeups** are voluntary context switches.
- **Energy** cannot be read, so the two A6 energy rows are always invalid with `no energy counter`.
- **Frame times** are the times a captured frame arrived. The screen is virtual and drawn by the processor, with no
  graphics card.
- **First launch** has no Gatekeeper check.
- **Shortcuts:** `cmd` presses Control. `delete` presses Backspace.
- **Video:** `--video` is accepted and records nothing.
- **Accessibility commands** (`ax-tree`, `ax-press`, `menu-shortcuts`) return an error.

## Test suite

Run `bun test` on the box, inside `session`. On 2026-12-25, 18 tests failed there:

- 9 for `arena-project.mjs`, which only the bb, Capy and Cloudroom profiles use.
- 4 that read Cloudroom screenshots.
- 2 that expect the Mac: the reference machine's id and the date format of its git.
- 3 that check that a stopped agent's helpers are gone (`runAgent`, `supervised`). The first process of a rented box may
  not collect ended processes, so they stay in the process list. The tests pass when a parent that collects them runs the
  suite, such as `tini -s`. Do not start the harness that way: it finds an app by its parent, process 1. The `ps`
  stand-in leaves ended processes out, so they do not stop the next run.
