# git-branch-manager

[![CI](https://github.com/bruno-brant/rust-git-branch-manager/actions/workflows/ci.yml/badge.svg)](https://github.com/bruno-brant/rust-git-branch-manager/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/bruno-brant/rust-git-branch-manager?label=release)](https://github.com/bruno-brant/rust-git-branch-manager/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/bruno-brant/rust-git-branch-manager/total?label=downloads)](https://github.com/bruno-brant/rust-git-branch-manager/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

A keyboard-driven terminal UI (TUI) for browsing, switching to, and bulk-deleting
local git branches. It understands the difference between a safe delete
(`git branch -d`) and a force delete (`git branch -D`), asks for confirmation
before anything destructive, and handles branches checked out in worktrees by
removing the worktree first.

## Install

### Quick install

**macOS and Linux:**

```sh
curl -fsSL https://raw.githubusercontent.com/bruno-brant/rust-git-branch-manager/main/install.sh | sh
```

**Windows** (PowerShell):

```powershell
irm https://raw.githubusercontent.com/bruno-brant/rust-git-branch-manager/main/install.ps1 | iex
```

The script picks the right build for your system, resolves the newest release,
verifies its checksum, and installs to `~/.local/bin` (`%LOCALAPPDATA%\Programs`
on Windows). Pass `--version v0.2.1` or `--dir PATH` to override — which means
running the script rather than piping it:

```sh
curl -fsSLO https://raw.githubusercontent.com/bruno-brant/rust-git-branch-manager/main/install.sh
less install.sh          # both of these pipe a remote script into a shell;
sh install.sh --dir ~/bin  # downloading it first lets you read it before it runs
```

There is no prebuilt binary for Linux on arm64 — the script says so and stops
rather than installing an x86-64 binary that cannot run. Build from source
instead. macOS on Apple Silicon is covered by the universal binary.

### From a release

To do it by hand, download the asset for your platform from the
[Releases](../../releases) page, extract it, and put the binary on your `PATH`.
Assets are named by platform:

| Platform | Asset | Requires |
| --- | --- | --- |
| Linux (x86-64) | `git-branch-manager-<version>-linux-x86_64.tar.gz` | glibc 2.34+ |
| Linux (x86-64, static) | `git-branch-manager-<version>-linux-x86_64-static.tar.gz` | nothing |
| Windows (x86-64) | `git-branch-manager-<version>-windows-x86_64.zip` | — |
| macOS (Intel + Apple Silicon) | `git-branch-manager-<version>-macos-universal.tar.gz` | — |

### Which Linux build?

Both contain the same program; they differ only in how they link the C library.

- **`linux-x86_64`** is dynamically linked against glibc. glibc is backward
  compatible but not forward compatible, so a binary runs on the glibc it was
  built against and anything newer — never on anything older, where it fails at
  startup with `version 'GLIBC_x.yz' not found`. This one is built on Ubuntu
  22.04 to keep that floor low: it needs **glibc 2.34 or newer**, which covers
  Debian 12+, Ubuntu 22.04+, and RHEL 9+.
- **`linux-x86_64-static`** is statically linked against musl. It has no
  external dependencies at all — one file, runs on any x86-64 Linux regardless
  of age or distribution. Slightly larger, and that's the only cost.

If you don't want to think about it, take the static one.

### Downloading and unpacking

Every archive unpacks into a directory named after itself, holding the binary
plus this README and the licence:

```
git-branch-manager-v0.2.0-linux-x86_64-static/
├── git-branch-manager
├── README.md
└── LICENSE
```

**Linux and macOS.** Set `ASSET` to the row you want from the table above:

```sh
REPO=https://github.com/bruno-brant/rust-git-branch-manager

# Resolve the newest version. /releases/latest redirects to the tag page, so the
# last path segment is the version — no API token and no rate limit.
VERSION=$(basename "$(curl -fsSLo /dev/null -w '%{url_effective}' "$REPO/releases/latest")")
ASSET=git-branch-manager-$VERSION-linux-x86_64-static

curl -fsSLO "$REPO/releases/download/$VERSION/$ASSET.tar.gz"
tar xzf "$ASSET.tar.gz"

mkdir -p ~/.local/bin
mv "$ASSET/git-branch-manager" ~/.local/bin/
chmod +x ~/.local/bin/git-branch-manager
```

To pin a specific version instead, replace the `VERSION=$(…)` line with
`VERSION=v0.2.0`. Note that `$REPO/releases/latest/download/<file>` — GitHub's
shortcut for the newest release — is no use here: it resolves the release but
not the filename, and these filenames contain the version.

That installs for one user; `~/.local/bin` has to be on your `PATH`. To install
system-wide instead, use `sudo mv "$ASSET/git-branch-manager" /usr/local/bin/`.

**Windows** (PowerShell):

```powershell
$Repo    = 'bruno-brant/rust-git-branch-manager'
$Version = (Invoke-RestMethod "https://api.github.com/repos/$Repo/releases/latest").tag_name
$Asset   = "git-branch-manager-$Version-windows-x86_64"

Invoke-WebRequest -Uri "https://github.com/$Repo/releases/download/$Version/$Asset.zip" -OutFile "$Asset.zip"
Expand-Archive -Path "$Asset.zip" -DestinationPath .
```

Then move `$Asset\git-branch-manager.exe` into a directory on your `PATH`.

**macOS, one extra step.** These binaries are not code-signed or notarised. If
you download through a browser, macOS marks the file as quarantined and refuses
to run it ("cannot be opened because the developer cannot be verified"). Clear
the flag:

```sh
xattr -d com.apple.quarantine ~/.local/bin/git-branch-manager
```

Downloading with `curl`, as above, does not set the quarantine flag, so this is
only needed for browser downloads.

**Check it works** by running it inside any git repository:

```sh
git-branch-manager
```

Outside a repository it exits with `Error: not inside a git repository`, which
is also a quick way to confirm the binary runs at all. `-v` works anywhere:

```sh
git-branch-manager -v
# git-branch-manager 0.7.0
```

### From source

```sh
cargo install --path .
```

Requires a Rust toolchain and a C compiler/linker for the `git2` (libgit2)
native build:

- **Linux/macOS**: a system C toolchain (`build-essential` / Xcode CLT).
- **Windows (MSVC)**: the "Desktop development with C++" workload (provides
  `cl.exe`, `link.exe`, and the Windows SDK).
- **Windows (GNU)**: a MinGW-w64 toolchain on `PATH` (e.g. `scoop install mingw`).

## Features

- Browse all local branches in a scrolling, paged list that never overflows the
  terminal — works the same with 5 branches or 500.
- **Switch** to the branch under the cursor. The checkout is a safe one: it is
  refused rather than overwriting uncommitted work.
- Switching to a branch that lives in a **worktree** exits and prints that
  worktree's path, so a shell wrapper can `cd` into it (see [Usage](#usage)).
- Multi-select branches and delete them in a batch.
- Merged branches are deleted immediately; **not-fully-merged** branches are
  collected into a single confirmation prompt before force-deletion.
- Branches checked out in a **worktree** are detected and marked; deleting one
  removes the worktree first, then the branch.
- Deletion runs off the event loop behind a progress spinner: removing a large
  worktree can take a while, and the UI keeps drawing instead of looking frozen.
- The branch list appears immediately, even in a repository with a very deep
  history; merged status fills in behind it (see [Startup](#startup)).
- The current branch (`HEAD`) is shown but protected from deletion.
- Notices when a newer release exists and can install it in place, after asking
  (see [Staying up to date](#staying-up-to-date)).

## Keybindings

| Key | Action |
| --- | --- |
| `↑` / `k`, `↓` / `j` | Move cursor |
| `PgUp` / `PgDn` | Page up / down |
| `Home` / `End` | Jump to first / last branch |
| `Space` | Toggle selection |
| `Enter` / `s` | Switch to the branch under the cursor, then exit |
| `d` | Delete selected (or the branch under the cursor) |
| `r` | Refresh the branch list |
| `u` | Update to a newer release, when one is available |
| `q` / `Esc` | Quit |

In the confirmation prompt: `y` to proceed, `n` / `Esc` to cancel.

## Usage

Run it from inside any git repository:

```sh
git-branch-manager
```

`-v` (or `--version`) prints the version and exits; it is the only argument the
tool takes, and anything else is ignored.

### Switching branches

`Enter` (or `s`) checks out the branch under the cursor in the current working
tree and exits — switching is the end of a session, and leaving you in a branch
list you no longer need is just another key to press. The branch you landed on
is printed on stderr. A checkout that is *refused* — uncommitted work in the way
— keeps the tool open instead, so the reason stays on screen.

Git allows a branch to be checked out in only one working tree, so if the branch
is already held by a linked worktree, switching to it means going *there*
instead. A process cannot change its parent shell's directory, so the tool exits
and prints the worktree path on stdout. Wrap it in a shell function to make that
a real `cd`:

```sh
gbm() {
  local dir
  dir=$(git-branch-manager) && [ -n "$dir" ] && cd "$dir"
}
```

The UI itself is drawn on stderr, and stdout stays empty in every other case, so
the wrapper still shows the TUI normally and stays put unless a worktree was
picked.

## Startup

The branch list is drawn before the slow part has finished. Listing the refs
takes a couple of milliseconds whatever the repository's size, but working out
which branches are *merged* means walking history from HEAD.

That walk is bounded by how far back the branches reach, not by how long the
history is: each branch is answered the moment the walk reaches its tip, or
passes its date, and the walk ends once every branch has an answer. Measured on
a synthetic monorepo of 3,000,000 commits with 501 branches near the tip, the
whole scan takes 0.46 seconds. A branch pointing at genuinely ancient history
costs more — the walk has to reach it — but only that branch waits: the rest
are answered in the first fraction of a second and the list fills in behind
them.

So that walk happens on a background thread and the list goes up straight away:

```
 git-branch-manager   3/14   ⠙ finding merged branches (180,000 commits)
```

While that line is showing, the list is fully usable — move around, and press
`Enter` to switch, which needs no merged status at all. Only `d` waits, because
whether a branch is merged is exactly what decides between a plain delete and a
confirmation prompt; it says so and leaves the list alone until the answer is
in. The `(unmerged — needs force)` marker stays absent rather than guessing.

Two things measured along the way, in case they look like easy wins: a
repository's `commit-graph` file makes no difference to libgit2's walk (300,000
commits, same time with and without one), and libgit2's *sorted* revwalk is no
use for this — asked for commits newest-first it prepares the entire walk before
yielding anything, taking 22.8 seconds to produce its first commit on 3,000,000
commits, against 0.1 milliseconds unsorted. The traversal here keeps its own
newest-first queue for that reason.

## Staying up to date

On startup the tool asks GitHub for the newest released tag, in the background —
a slow or unreachable network never delays the branch list, and a failed check
says nothing at all. The answer is cached for 24 hours, so running the tool
twenty times an hour means one round trip.

When a newer release exists the title bar says so, and `u` offers it:

```
 v0.6.0 is available — you have v0.5.0

 Downloads from GitHub, checks it against the
 published SHA256SUMS, then replaces this binary.

 Update now?  [y] yes   [n/Esc] no
```

Nothing is downloaded until you answer `y`. The update then fetches the asset
for your platform, verifies it against the release's `SHA256SUMS`, and replaces
the running binary in place. The running process keeps the old version until it
exits, so restart to pick up the new one.

The check uses `git ls-remote`, not an HTTP client — git is already a
requirement, so this adds no dependency, no second TLS stack, and your existing
proxy and credential configuration is honoured.

| Situation | What happens |
| --- | --- |
| Installed with `cargo install` | Refused, pointing at `cargo install --git …` rather than fighting cargo |
| Installed somewhere unwritable (`/usr/local/bin`) | Refused with the reason; re-run `install.sh`, or use `sudo` |
| Linux on arm64, or any platform without a published asset | Refused, pointing at building from source |
| Checksum does not match | Refused, and the installed binary is left untouched |

Set `GBM_NO_UPDATE_CHECK=1` to switch the check off entirely. `GBM_BASE_URL`
overrides where releases are fetched from, which is what the tests point at a
local fake release.

The check and the update both write to the TUI only. Nothing about them touches
stdout, so `cd "$(git-branch-manager)"` keeps working.

## Development

```sh
cargo build
cargo test          # unit tests (app logic) + integration tests (real git repos)
cargo fmt --all
cargo clippy --all-targets
```

The application logic in [`src/app.rs`](src/app.rs) is decoupled from git via the
`GitOperations` trait, so it is unit-tested against an in-memory mock. The git
layer in [`src/git.rs`](src/git.rs) is covered by integration tests that build
throwaway repositories with `git2`.

### Commit messages

Commit subjects start with a [gitmoji](https://gitmoji.dev). The emoji is not
decoration — [`cliff.toml`](cliff.toml) maps it to a
[conventional commit](https://www.conventionalcommits.org) type, which decides
both the changelog section a commit lands in and how the version is bumped:

| Emoji | Means | Version effect |
| --- | --- | --- |
| 💥 | Breaking change | major (minor while 0.x) |
| ✨ | New feature | minor |
| 🐛 🚑️ 🩹 🔒️ | Bug fix | patch |
| ⚡️ | Performance | patch |
| 📝 ♻️ ✅ 📦 ⬆️ ⬇️ 📌 👷 💚 | Docs, refactor, tests, build, deps, CI | patch |

The `:shortcode:` spelling (`:sparkles:`) works too. See `cliff.toml` for the
full mapping; anything unrecognised is left out of the changelog.

### Releasing

Releases are cut by merging a pull request, not by tagging by hand:

1. Every push to `main` runs [`release-plz.yml`](.github/workflows/release-plz.yml),
   which opens or updates a **release PR** bumping the version in `Cargo.toml`
   and rewriting `CHANGELOG.md` from the commits since the last tag.
2. Review that PR. The proposed version comes from the commit history — edit it
   in the PR if you disagree.
3. Merge it. The next run of the same workflow pushes the `vX.Y.Z` tag, which
   triggers [`release.yml`](.github/workflows/release.yml) to build every
   platform and publish the GitHub Release with the binaries attached.

The version is derived from the raw commit subjects, so it is worth knowing what
each emoji does. Measured behaviour:

| Commit | Effect |
| --- | --- |
| `💥` | minor: `0.8.0` → `0.9.0` |
| `✨` | minor: `0.8.0` → `0.9.0` |
| anything else | patch: `0.8.0` → `0.8.1` |

**Nothing can bump the major version.** That is on purpose: `1.0.0` says the
keybindings and the stdout contract have settled, which is a decision to make
deliberately rather than one a commit subject should trigger. While the project
is `0.x`, `💥` moves the minor version — the semver-0.x meaning of a breaking
change.

Going to `1.0` therefore takes two edits: set the version in the release PR by
hand, and add `custom_major_increment_regex = "💥|:boom:"` back to
[`release-plz.toml`](release-plz.toml), so that from then on `💥` means
`1.0.0` → `2.0.0`. Without it, `💥` keeps meaning a minor bump above 1.0 too.

(An earlier version of this table claimed release-plz refuses to promote a `0.x`
crate to `1.0.0` by itself. It does not: that is what the configuration above is
for, and v0.7.0 had to be corrected by hand because of it.)

#### Testing the build without releasing

`release.yml` can be run by hand — **Actions → Release → Run workflow** — which
builds every platform and attaches the archives to that run, publishing nothing.
The publish job is skipped for anything but a tag push. Use it after changing
the release workflow, since normal CI never exercises it; the archives are named
after the branch (`git-branch-manager-main-linux-x86_64.tar.gz`) so they cannot
be mistaken for release assets.

To confirm the glibc floor on the Linux build, download that run's
`linux-x86_64` archive and check the highest version it demands:

```sh
objdump -T git-branch-manager | grep -o 'GLIBC_[0-9.]*' | sort -V | tail -1
# GLIBC_2.34
```

This needs a `RELEASE_PLZ_TOKEN` repository secret: a fine-grained personal
access token scoped to this repository with **Contents: read & write** and
**Pull requests: read & write**. It cannot be the default `GITHUB_TOKEN` —
GitHub does not start workflow runs for events raised by that token, so the tag
would never trigger the release build and the release would be published with
no binaries.

Version numbers follow semver, where the "public API" of a binary is what users
and their scripts depend on: the keybindings, and the stdout contract that makes
`cd "$(git-branch-manager)"` work. Changing either is a breaking change.
