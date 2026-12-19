# Contributing to DevCouncil

Thank you for your interest in contributing to DevCouncil!

## Development Workflow

- Product code is the Rust workspace under `rust/` and the Go orchestrator under
  `backend/go_orchestrator/`.
- Start by checking [AGENTS.md](AGENTS.md) and the
  [documentation index](docs/README.md).
- Run the local checks before opening a pull request:
  - Rust workspace: `cargo test --manifest-path rust/Cargo.toml`
  - Go orchestrator: `go -C backend/go_orchestrator test ./...`
  - Repository scripts & contracts: `npm run test:scripts` or `npm run ci:local`

### Go Language Floor and Toolchain Policy

- Every non-fixture Go 1.27+ module (everything outside `rust/testdata/`) must
  declare a `.0` or minor-only `go` language floor (for example `go 1.27.0`)
  alongside a separate patch-pinned `toolchain` directive (for example
  `toolchain go1.27.5`).
- Do **not** patch-pin the `go` directive (e.g. `go 1.27.5`): downstream
  consumers and sibling checkouts running an earlier Go 1.27 patch release fail
  under `GOTOOLCHAIN=local`.
- CI workflows use `actions/setup-go@v7` with `go-version-file`, which selects
  the `toolchain` directive over `go`, so security patch bumps update only
  `toolchain`. When upgrading to a new Go minor series, keep a `.0` `go` floor
  with a strictly newer patch-pinned `toolchain` so `go mod tidy` preserves both
  lines.
- This rule is enforced in CI by `npm run check:go-toolchain`
  (`scripts/check-go-toolchain.mjs`).

## Licensing & Developer Certificate of Origin (DCO 1.1)

DevCouncil is dual-licensed under the [MIT License](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE) (`MIT OR Apache-2.0`), at your option.

### Inbound = Outbound Contribution Terms

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this work by you, as defined in the Apache-2.0 license, shall
be dual-licensed as above (`MIT OR Apache-2.0`), without any additional terms
or conditions.

### Developer Certificate of Origin (DCO 1.1)

We use the [Developer Certificate of Origin 1.1](DCO.txt)
([developercertificate.org](https://developercertificate.org/)) rather than a
separate Contributor License Agreement (CLA). Every commit must carry a
`Signed-off-by:` trailer using your real name and email address:

```bash
git commit -s -m "feat: your change"
```

To add a sign-off to existing commits on your branch:

```bash
git commit --amend -s --no-edit          # single commit
git rebase --signoff main                # multiple commits
```
