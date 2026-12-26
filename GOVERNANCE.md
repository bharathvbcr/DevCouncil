# Governance

DevCouncil is an open-source project under the [Apache License 2.0](LICENSE).
This file says who decides what and how changes reach `main` and a release.

## Roles

- **Lead maintainer:** [@bharathvbcr](https://github.com/bharathvbcr). Owns the
  roadmap, has the final say on every decision, is the code owner for the whole
  repository ([`.github/CODEOWNERS`](.github/CODEOWNERS)), and is the only person
  who creates release tags and GitHub Releases.
- **Collaborators:** people the lead maintainer has given write access. They
  review and merge pull requests and triage issues, under the same rules as
  everyone else.
- **Contributors:** anyone who opens an issue, a discussion or a pull request.
  See [CONTRIBUTING.md](CONTRIBUTING.md).

Everyone is bound by the [Code of Conduct](CODE_OF_CONDUCT.md).

## How decisions are made

Most decisions happen in a pull request or an issue: discuss, then the
maintainers decide. The lead maintainer seeks consensus among the people who
have taken part, and decides when there is none. Larger changes (a new
component, a change to a documented contract or schema, a new dependency, a
retired command) should start as a [Discussion](https://github.com/bharathvbcr/DevCouncil/discussions)
or an issue before code is written, so effort is not spent on a change that
will not be accepted. New third-party dependencies need explicit approval from
the lead maintainer.

Security reports are handled privately and are not decided in public; see
[SECURITY.md](SECURITY.md).

## Becoming a maintainer

Collaborator access is by invitation from the lead maintainer. It follows a
sustained record of good changes and reviews in this repository: work that
meets the bar in [CONTRIBUTING.md](CONTRIBUTING.md), reviews that catch real
problems, and conduct consistent with the Code of Conduct. Nobody can ask for
it as of right. Access is removed on request, on inactivity, or for a Code of
Conduct violation.

## Branches and merging

`main` is the stable release branch and `dev` is the long-lived development
integration branch. Both, along with the reserved branch groups below, are
protected by active GitHub rulesets:

- **`main`** ("main: pull requests and checks"):
  - Contributors, including collaborators with write access, land changes through
    pull requests. A pull request needs one approving review, code-owner review,
    all conversations resolved, and the required status checks passing. New
    commits dismiss stale approvals. Merge, squash and rebase merges are allowed.
  - The required checks are `test` (`ci.yml`), `Verify package`
    (`npm-publish.yml`), and `Analyze (go)`, `Analyze (rust)` and
    `Analyze (javascript-typescript)` (`codeql.yml`).
  - Force pushes to and deletion of `main` are blocked.
- **`dev`** ("dev: development split"):
  - Blocks unauthorized creation, deletion and force-push, and requires
    pull-request review (one approving review, code-owner review, stale
    approvals dismissed, all conversations resolved). Required CI status checks
    remain gated on `main` until CI triggers include `dev`.
- **Reserved branch groups** ("branch groups: release/\*\*, devmap/\*\*,
  schema/\*\*, core/\*\*, host/\*\*"):
  - `release/**` (release stabilization lines), `devmap/**` (DevMap Rust
    code-intelligence crates), `schema/**` (cross-repository shared schemas and
    contracts), `core/**` (shared `dc-*` core crates), and `host/**` (Go host
    and orchestrator) restrict creation, deletion and force-push and require
    pull-request review.
- **`archive/**`** ("archive/\*\*: immutable"):
  - Blocks creation, updates, deletion and force-push so archived snapshots
    remain read-only.
- **Release tags (`v*`)** ("release tags: immutable"): cannot be deleted,
  force-updated or moved.
- **Admin bypass:** The repository admin (the lead maintainer) can bypass the
  rulesets and push directly. That is an administrative capability, not the
  normal path; the maintainer's own changes usually go through pull requests
  too.

The repository's GitHub rulesets are the source of truth if this list and the
settings ever differ.

Every commit carries a DCO sign-off (`git commit -s`); see
[CONTRIBUTING.md](CONTRIBUTING.md). Pull requests are merged by a maintainer
once the requirements above are met.

## Releases

Only the lead maintainer cuts a release. The checklist is in
[docs/workflow.md](docs/workflow.md#release-checklist): every workflow green on
the release commit, `npm run ci:local` passing, release notes at
`docs/releases/<tag>.md` naming the schema numbers, then the tag.

Pushing a version tag starts the automated release:

- [`.github/workflows/release.yml`](.github/workflows/release.yml) builds the
  platform archives and installers with cargo-dist; its `create-release` job
  opens the GitHub Release and the build jobs upload to it.
- [`.github/workflows/npm-publish.yml`](.github/workflows/npm-publish.yml)
  publishes the `devcouncil` npm launcher package with provenance.

Both need the `WAYLODE_RELEASE_MANIFEST_SIGNING_KEY` secret, which signs the
sidecar manifest, and stop in their first step when it is not set: `release.yml`
before any build, on a manual dry run too, and `npm-publish.yml` before
anything reaches the registry.

## Shared schemas and cross-repository coordination

DevCouncil owns the schemas that other projects read: the devmap store,
`dc-store` and workbench schemas (see the [quickstart](docs/quickstart.md)).
[GitPulse](https://github.com/bharathvbcr/GitPulse),
[Manvi](https://github.com/bharathvbcr/Manvi) and Jarvis consume them: GitPulse
vendors copies of the crates, and Manvi and Jarvis pin DevCouncil revisions.

A change to one of these schemas is therefore not complete in this repository
alone. The pull request must say it changes a schema (the pull request template
asks), the new version numbers must be recorded in the release notes, and the
consuming projects must be updated to read the new version before it is
released. After a checkout install, `devcouncil install` runs the schema-parity
check against the consumers and reports any that are stale (see the "Get
started" section of the [README](README.md)).

## Changing this document

Changes to governance go through a pull request like any other change and are
decided by the lead maintainer.
