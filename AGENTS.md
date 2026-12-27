# photoflock-server agent instructions

A Rust daemon (and its crates) that runs next to a PhotoFlock library's photos, keeps the cheap tier of the library's
shared facts up to date and serves the photos to the PhotoFlock apps. See [README.md](README.md) for what it does and
[docs/](docs/README.md) for the design. This repository is public: everything committed or posted here is read by
anyone.

## Working here
- Other agents may share this checkout. Work in your own worktree and branch, commit only your own files (staged by
  name), and never stash, reset or revert others' work.
- Commit when you reach a checkpoint, under the git identity already configured: never change git config.
- Every change lands through a pull request against `main`, squash-merged once it has passed review and CI (below).
  Don't push to `main` directly.
- After the merge, remove your worktree and branch, but only once the change is in `main`. A squash merge leaves the
  branch tip outside `main`, so check that its pull request is merged (`gh pr view <branch> --json state` says
  `MERGED`) and that `git diff origin/main <branch>` shows nothing of yours missing; only then delete the branch
  (`git branch -D`) and remove the worktree.

## Review
- Every change gets an independent code review by a separate agent before it lands: one that didn't write the change
  and is given the diff, not your conclusions about it. If you can't start a separate reviewer, stop and ask; never
  review your own change instead.
- The review covers correctness first, then reuse (DRY: search for an existing helper before writing one, and put
  generic code in the crate it belongs to), abstractions that keep separate concerns apart, and behaviour on every
  platform the code runs on (Linux, macOS, Windows, and the container).
- Fix every finding you judge legitimate, and add a regression test for each fixed bug. Look for a pattern in the
  findings: a class of bug that keeps recurring points at a design that should change, not at one more patch.
- If the fixes were a refactor or otherwise not straightforward, ask the same reviewer for a follow-up review before
  merging.
- The review also checks the commit messages, the PR description and the diff against "What never goes in this
  repository", below.

## Build and test
- CI (`.github/workflows/ci.yml`) builds and tests the workspace on Linux, macOS and Windows, runs rustfmt and clippy,
  and builds the Docker image. Every job must pass before a merge. A failure on one platform is a real failure: don't
  merge around it, skip the test on that platform, or weaken the check to get green.
- Before pushing, run locally:

  ```
  cargo fmt --all --check
  cargo clippy --workspace --all-targets --locked -- -D warnings
  cargo test --workspace --locked
  ```

  Code that only compiles on one platform (macOS's ImageIO and AVFoundation, Windows services and ACLs) is only
  checked on that platform: CI is the check for the others. CI runs clippy on Linux and macOS but not on Windows, so
  review Windows-only code for what clippy would catch. To compile the Windows code from a Mac or Linux, see the
  README's "Build and test".
- Keep routine command output short (quiet modes, a summary and the exit status); keep the full log when something
  fails and read it before running an expensive command again.

## Formats and fixtures
- The `.photoflock` format's public reference is [`docs/format/`](docs/format/README.md). A change to what's written
  under `.photoflock` updates that spec in the same change, in the words the spec already uses.
- `conformance/format/golden/` and `conformance/protocol/` are written by the PhotoFlock apps and are the reference:
  the Rust code must read them and write the same bytes. They change only by copying in a new set from the apps,
  never by hand to make a test pass. The signed ones (`remote-proof*.json`, `device-proof*.json`) are the helper's own words: `UPDATE_GOLDENS=1 cargo test -p flock-remote --test proof`
  writes them, only after an intended change. `rust-output/` is regenerated with
  `FORMAT_CONFORMANCE_REGENERATE=1 cargo test --workspace`, only after an intended format change.
- Describe the PhotoFlock apps by what they do and what they write, generically ("the apps", "their own bindings").
  Don't name the apps' internal files, types or modules.

## What never goes in this repository
Not in commit messages, branch names, pull request titles or descriptions, review comments, code, code comments,
docs, examples, test names or fixtures:
- Links to Claude conversations, threads, sessions or projects (claude.ai or any other agent tool), and "Requested by"
  or similar attribution lines pointing at them. The usual `Co-Authored-By:` trailer and a
  "Generated with Claude Code" line are fine.
- The names, paths, branches, file contents or issue numbers of private repositories, or that a private repository
  exists. Describe the apps' side as "the PhotoFlock apps".
- Personal names, including in examples, and GitHub @mentions or usernames. Say "a Mac" or "a Windows PC", never
  whose machine it is or what it's called.
- Hostnames, machine names, IP addresses, local paths from a person's own machine (`/Users/<name>/…`, `C:\Users\…`),
  email addresses, account names, or the NAS model, volume names or layout of a particular person's setup. (Naming
  Synology as the documented target is fine.)
- Internal infrastructure: where the relay or other services run, deployment and ops details, credentials, tokens or
  keys (even expired ones; Dropbox app keys and secrets too), and screenshots or logs that show any of the above.
- Real library data: library or Archive IDs, file, folder or album names from someone's photos. Photos in fixtures are
  synthetic or scrubbed: no GPS of a real place, owner or serial-number EXIF, or people's faces.
- Business plans, pricing, unreleased app features, and internal proposals or decisions.

Where an example needs one, use documentation values: `example.com`, `192.0.2.x` / `198.51.100.x` / `2001:db8::`,
`/Users/me/Photos`, `nas.example`. Before every push and every PR edit, reread the diff, the commit messages and the
description for the list above. Something that slipped into a pushed commit is not removed by a later commit: say so
rather than quietly fixing it, so the history can be dealt with.

## Docs
- Keep `README.md` and `docs/` current with the change, in the same pull request.
- Write for someone running the helper or building on its format, not for the people who wrote it: what it does and
  why, never the story of how a change came about.
