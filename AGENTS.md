# photoflock-server agent instructions

A Rust daemon (and its crates) that runs next to a PhotoFlock library's photos, keeps the cheap tier of the library's
shared facts up to date and serves the photos to the PhotoFlock apps. See [README.md](README.md) for what it does and
[docs/](docs/README.md) for the design. This repository is public: everything committed or posted here is read by
anyone.

## Working here
- Other agents may share this checkout. Work in your own worktree and branch, commit only your own files (staged by
  name), and never stash, reset or revert others' work.
- Commit when you reach a checkpoint.
- Every change lands through a pull request against `main`, squash-merged once it has passed review and CI (below).
  Don't push to `main` directly.
- After the merge, remove your worktree and branch, but only once `main` contains the change: check with
  `git merge-base --is-ancestor`, never force-delete a branch (`git branch -D`) or a worktree (`--force`).

## Review
- Every change gets an independent code review by a separate agent before it lands: one that didn't write the change
  and is given the diff, not your conclusions about it.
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
  checked on that platform: CI is the check for the others. To compile the Windows code from a Mac or Linux, see the
  README's "Build and test".
- Keep routine command output short (quiet modes, a summary and the exit status); keep the full log when something
  fails and read it before running an expensive command again.

## Formats and fixtures
- The `.photoflock` format's public reference is [`docs/format/`](docs/format/README.md). A change to what's written
  under `.photoflock` updates that spec in the same change, in the words the spec already uses.
- `conformance/format/golden/` and `conformance/protocol/` are the apps' output and are the reference: the Rust code
  must read them and write the same bytes. Never edit them by hand to make a test pass. `rust-output/` is regenerated
  with `FORMAT_CONFORMANCE_REGENERATE=1 cargo test --workspace`, only after an intended format change.
- Describe the PhotoFlock apps by what they do and what they write, generically ("the apps", "their own bindings").
  Don't name the apps' internal files, types or modules.

## What never goes in this repository
Not in commit messages, pull request titles or descriptions, review comments, code, code comments, docs, test names
or fixtures:
- Links to Claude conversations, threads, sessions or projects (claude.ai or any other agent tool), and "Requested by"
  or similar attribution lines pointing at them. The usual `Co-Authored-By:` trailer is fine.
- The names, paths, branches, file contents or issue numbers of private repositories, or that a private repository
  exists. Describe the apps' side as "the PhotoFlock apps".
- Personal names, other than the copyright and license notices that are already there. Say "a Mac" or "a Windows PC",
  never whose machine it is or what it's called.
- Hostnames, machine names, IP addresses, local paths from a person's own machine (`/Users/<name>/…`, `C:\Users\…`),
  email addresses, account names, NAS models or volume layouts of a real setup.
- Internal infrastructure: where the relay or other services run, deployment and ops details, credentials, tokens or
  keys (even expired ones), and screenshots or logs that show any of the above.
- Business plans, pricing, unreleased app features, and internal proposals or decisions.

Where an example needs one, use documentation values: `example.com`, `192.0.2.x` / `198.51.100.x` / `2001:db8::`,
`/Users/me/Photos`, `my-nas`. Before every push and every PR edit, reread the diff, the commit messages and the
description for the list above. Something that slipped into a pushed commit is not removed by a later commit: say so
rather than quietly fixing it, so the history can be dealt with.

## Docs
- Keep `README.md` and `docs/` current with the change, in the same pull request.
- Write for someone running the helper or building on its format, not for the people who wrote it: what it does and
  why, never the story of how a change came about.
