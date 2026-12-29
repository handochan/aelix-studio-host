# Aelix Studio host

This repository is the **Aelix Studio host**: a modified version of
[AionCore](https://github.com/iOfficeAI/AionCore), the Rust backend server
(`aelix-studio-host`, formerly `aioncore`) for
[Aelix Studio](https://github.com/handochan/aelix-studio). It is maintained
for Aelix Studio, separately from the upstream project. Aelix Studio consumes
its tagged releases, pinned by version and checksum.

- **Upstream:** [iOfficeAI/AionCore](https://github.com/iOfficeAI/AionCore),
  cloned with its full history. The current upstream base is recorded in
  [`scripts/release/policy.json`](scripts/release/policy.json): tag `v0.2.2`,
  commit `47e66d0d151123e973b3fd1e77afcb5671b3f8c5`.
- **License:** see [License](#license) and [`LICENSE`](LICENSE).
- **Modified:** yes. See [Modifications](#modifications) and [`NOTICE`](NOTICE).

The executable is named `aelix-studio-host` (`aelix-studio-host.exe` on
Windows). Internal crate, module, database and API names stay as upstream
named them (`aionui-*`), so upstream fixes can be adopted with small diffs.
Architecture and code conventions are in
[ARCHITECTURE.md](ARCHITECTURE.md) and [AGENTS.md](AGENTS.md).

## License

The facts below are recorded without a legal interpretation.

- [`LICENSE`](LICENSE) is the Apache License, Version 2.0, with the appendix
  notice `Copyright 2025 AionUi (aionui.com)`. Upstream added it in
  `b0d65d7` ("chore: add Apache 2.0 license", 2026-05-08). It is kept verbatim.
- GitHub's license detection reports Apache-2.0 for both
  iOfficeAI/AionCore and this repository.
- The root `Cargo.toml` declares `[workspace.package] license = "Apache-2.0"`,
  aligned with `LICENSE` by the repository owner's decision on 2026-10-31
  ([#2](https://github.com/handochan/aelix-studio-host/issues/2)). Only
  `aionui-assistant` inherits it; the other 26 crates declare no license.
  Upstream's baseline declared `MIT`, added in `673a5e7` (2026-04-12) before
  `LICENSE` was added. This repository corrects that metadata; it does not
  replace or edit the upstream license text.
- Upstream has no README or NOTICE file. The sibling upstream projects
  [AionUi](https://github.com/iOfficeAI/AionUi) (`package.json`) and
  [aionrs](https://github.com/iOfficeAI/aionrs) (`Cargo.toml` at `v0.2.11`, a
  dependency of this workspace) declare Apache-2.0.

Every new release archive contains `LICENSE`, `NOTICE`,
`THIRD-PARTY-NOTICES.txt` and `third-party-licenses.json`.

## Modifications

Changes are ordinary commits on top of the upstream base; there are no patch
files. `git log 47e66d0d151123e973b3fd1e77afcb5671b3f8c5..main` lists all of
them, and each release's provenance file names the base and release commits.
Categories so far:

- Repository tooling: CI, advisory and release workflows, release scripts
  (`scripts/release/`), dependency-check scripts (`scripts/deny/`),
  `deny.toml`, this README, `NOTICE`, and the repository rules in `AGENTS.md`.
- Removed upstream automation: `release-please.yml`, `build-manual.yml` and the
  test that asserted their contents. `release-please-config.json`,
  `.release-please-manifest.json`, `Cross.toml` and `CHANGELOG.md` are kept
  unchanged but are not used by this repository's workflows.
- Crate manifests: `publish = false` on all workspace crates; workspace
  license metadata corrected to Apache-2.0.
- Host identity: executable, CLI help/invocations and User-Agent use
  `aelix-studio-host`. Updates require explicit host opt-in and a configured
  repository (see below).
- Permission recovery: ordinary session loading adopts the returned permission
  mode/configuration and clears stale permission intent, startup seeds and raw
  selections before reconciliation. Model/thought preferences and later explicit
  permission choices are retained. This ports the three-file recovery patch from
  [Studio PR #18](https://github.com/handochan/aelix-studio/pull/18) into source,
  with unit and synthetic stdio/SQLite/process-rebuild regression tests
  ([#3](https://github.com/handochan/aelix-studio-host/issues/3)).
- Prompt recovery: connection loss after prompt dispatch ends the turn with
  `USER_AGENT_PROMPT_OUTCOME_UNKNOWN` and `retryable: false`. The model or tools
  may already have run, so the host does not replay that turn. Failures observed
  before dispatch retain their existing retry policy. The dispatch boundary is
  handoff to the SDK, which provides no delivery receipt; loss during handoff
  is conservatively treated as an unknown outcome. An explicit user resend is
  a new turn ([#6](https://github.com/handochan/aelix-studio-host/issues/6)).
- MCP attachment warnings expose [stable reason codes for Studio translation](docs/mcp-warning-tips.md).

Further host changes (network defaults and session synchronization) land as
separate, reviewed commits.

## Releases

| Item       | Value                                                                                      |
| ---------- | ------------------------------------------------------------------------------------------ |
| Tag        | `host-v<upstream version>-aelix.<n>`, for example `host-v0.2.2-aelix.2`                    |
| Archives   | `aelix-studio-host-<upstream version>-aelix.<n>-<rust target>.tar.gz` (`.zip` for Windows) |
| Checksums  | `aelix-studio-host-checksums.txt` (`sha256sum -c` format)                                  |
| Provenance | `aelix-studio-host-<upstream version>-aelix.<n>-provenance.json`                           |
| Targets    | darwin-arm64, darwin-x64, linux-arm64, linux-x64, win32-x64                                |

- `<upstream version>` is the Cargo workspace version of the release commit
  (the release gate checks it); `<n>` starts at 1 for each upstream version.
  `aelix-studio-host --version` therefore reports the upstream version (for example
  `aelix-studio-host 0.2.2`); the tag and provenance identify the Aelix build.
- Release tags never start with `v`, so they cannot collide with the upstream
  `v*` tags, and the release workflow only reacts to `host-v*`.
- Each archive contains `aelix-studio-host` (`aelix-studio-host.exe`), `LICENSE`, `NOTICE`,
  `THIRD-PARTY-NOTICES.txt`, `third-party-licenses.json` and
  that target's `build-receipt.json`. Rust targets are
  `aarch64-apple-darwin`, `x86_64-apple-darwin`, `aarch64-unknown-linux-gnu`,
  `x86_64-unknown-linux-gnu` and `x86_64-pc-windows-msvc`. Upstream's
  `aarch64-pc-windows-msvc` build is not produced.
- The provenance file records the release commit and tree, the upstream base
  (repository, tag, commit, commits since), the workflow run, the Rust
  toolchain, `Cargo.lock`/`LICENSE`/`NOTICE` hashes and, per target: archive and
  binary SHA-256, Mach-O code identity (macOS; unchanged by later code
  signing), compiler versions, Rust flags, the Linux build container and its
  measured GLIBC requirement, and the host smoke result. It is a plain JSON
  record, not a signed attestation.
- Third-party notice generation is mandatory for release and dry-run builds.
  Each receipt and the assembled provenance record the generator/helper hashes,
  cargo-about version, verified tool archive and executable hashes, arguments,
  result/config/diagnostic hashes, policy hashes, package counts and both notice
  file hashes. A source-only audit cannot pass archive assembly.

Studio pins a release by tag plus the archive SHA-256 from
`aelix-studio-host-checksums.txt`, and downloads
`https://github.com/handochan/aelix-studio-host/releases/download/<tag>/<archive>`.
The release asset label omits the tag's leading `host-v`: tag
`host-v0.2.2-aelix.2` produces, for example,
`aelix-studio-host-0.2.2-aelix.2-aarch64-apple-darwin.tar.gz` and
`aelix-studio-host-0.2.2-aelix.2-provenance.json`. Dry runs retain their
`dryrun-<commit>` label, for example
`aelix-studio-host-dryrun-<commit>-aarch64-apple-darwin.tar.gz`.

The already published `host-v0.2.2-aelix.1` release is immutable and keeps
its original `aioncore-…` archives, checksum and provenance names, and
`aioncore` executable. This naming rule applies to newly built assets.
Studio must adopt both the archive naming rule and executable member name in
its bundle preparation, resolver and verification together with a new exact
release pin ([Studio #28](https://github.com/handochan/aelix-studio/issues/28),
[identity #14](https://github.com/handochan/aelix-studio/issues/14)); host-only
checks do not establish that Studio launches it.

### How a release is built

[`.github/workflows/release.yml`](.github/workflows/release.yml):

1. **Validate ref.** This workflow publishes only for a pushed
   `host-v<version>-aelix.<n>` tag whose version equals the workspace version
   and whose commit is already on `main`. Pull requests (when release inputs
   change) and manual runs are dry runs labelled `dryrun-<commit>`. The gate
   runs from the tagged commit's own workflow file, so a `host-v*` tag on a
   commit with an edited `release.yml` would not be held by it; see
   [What actually controls releases](#what-actually-controls-releases).
2. **Advisory gate.** Tag and manual runs check the release commit with
   `cargo deny --locked check advisories` in a job of its own while the
   targets build, so an unresolved advisory is reported within minutes. The
   publish job needs this job, so a failed or skipped check publishes nothing;
   the builds and the assembled assets are still uploaded as workflow
   artifacts. A pull request's dry run skips the check, because the RustSec
   database must not fail a pull request by itself (see
   [When each check runs](#when-each-check-runs)).
3. **Build** each target on its own runner: macOS 15 (arm64), macOS 15 Intel,
   Ubuntu 24.04 arm64 and x64, Windows Server 2022.
   [`build.py`](scripts/release/build.py) checks the pinned Rust toolchain and a
   clean checkout whose files equal their git blobs byte for byte (Windows
   checks out with `core.autocrlf=false`; converted line endings would change
   compiled-in text such as migration checksums), builds `--locked --release`,
   and writes the receipt and archive. Linux builds run in [`hostBuild.Dockerfile`](scripts/release/hostBuild.Dockerfile)
   (Debian 11, pinned image digest and apt snapshot) and must stay within the
   upstream GLIBC ceilings (x64 2.34, arm64 2.30). Windows uses
   `-C target-feature=+crt-static`. A binary may only need shared libraries that
   the operating system itself provides: `systemLibraries` in
   [`policy.json`](scripts/release/policy.json) lists them for each target, and
   [`linked_libraries.py`](scripts/release/linked_libraries.py) refuses any
   other. The smoke cannot find such a library, because it runs on the machine
   that has it. The bundled libgit2 is always used (`vendored-libgit2`).
4. **Host smoke** ([`smoke.py`](scripts/release/smoke.py)) runs each built
   binary on its runner: startup and listening event, `/health`,
   `update_check_disabled_by_default` (HTTP 400 / `UPDATE_CHECK_DISABLED`), custom ACP
   agent registration with a synthetic agent, ACP client identity, conversation,
   runtime warm-up,
   launch-only model selector, unavailable-model rejection, a prompt/reply
   turn, idle state and graceful shutdown.
5. **Assemble** ([`provenance.py`](scripts/release/provenance.py)) cross-checks
   every receipt, archive member and smoke report, then writes the checksums
   and provenance. It also rechecks the archived third-party notices against the
   current crate/native policies and their original-notice hashes. It downloads
   the unmodified LGPL corresponding-source `.crate` asset, checks its Cargo.lock
   checksum before saving it, and includes it in provenance and checksums.
6. **Publish** (tag runs only, after the advisory gate passed) runs the
   advisory check once more and then creates the GitHub release. The second
   check covers what the gate job cannot: an advisory published while the
   targets were built, and a re-run of failed jobs, which keeps the gate job's
   earlier success instead of checking again. Because that check runs
   dependency tooling in the job whose token can write, the checkout does not
   keep the token and the cargo-deny installer is not given it; only the step
   that creates the release receives it. This workflow refuses an existing
   release and never replaces its assets; that is a property of this workflow,
   not of the repository.

Creating a release tag requires the repository owner's approval (see
`AGENTS.md`). Dry-run assets are available as workflow artifacts for 30 days.

Run the Advisories workflow on `main` before tagging. The
`protect-host-release-tags` ruleset forbids moving or deleting a `host-v*`
tag, so a tag whose advisory gate fails stays without a release: resolve the
advisory on `main` and tag the next `<n>`.

### What actually controls releases

The workflow gate is a consistency check, not an access control. The advisory
gate is the same: it runs from the tagged commit's own `release.yml`, so a tag
on a commit that predates it or edits the workflow is not held by it. What
keeps a release trustworthy is: push access to this repository, the push/tag
rules in `AGENTS.md`, the `block-upstream-v-tags` ruleset (no creation, update
or deletion of `refs/tags/v*`), and Studio pinning each archive by SHA-256.

### Building locally

Linux targets need only Docker on a machine of the same CPU architecture:

```sh
python3 scripts/release/build.py --target linux-arm64 --label dryrun-local \
  --output /tmp/aelix-studio-host-linux-arm64
python3 scripts/release/smoke.py --binary /tmp/aelix-studio-host-linux-arm64/aelix-studio-host
```

On Linux the smoke can run directly; from macOS, run it inside the build image
(`docker run ... python3 scripts/release/smoke.py ...`). Native targets need
the Rust toolchain pinned in `rust-toolchain.toml`.

#### Rebuilding with modified LGPL sources

The notice bundle and release notes identify the actual host release tag and
commit, the public source tree and that ref's `Cargo.lock`. Dry runs have no
release tag and identify the exact source commit instead. Check out that ref in
a separate local checkout before making changes.

The same release (or dry-run artifact) also supplies the unmodified
`libgit2-sys-0.18.9+1.9.8.crate`, which contains `libgit2/deps/xdiff`. Its direct
crates.io URL is
https://static.crates.io/crates/libgit2-sys/libgit2-sys-0.18.9+1.9.8.crate
and its Cargo.lock SHA-256 is
`a4315c5691563638d32059b225706b6c84ebff27805b2cdab83887371c4e5db3`.
The asset is checked when downloaded, during final assembly and immediately
before attachment. A missing, altered or differently advertised source asset
fails the release. This follows the
[2026-11-16 owner decision](https://github.com/handochan/aelix-studio-host/issues/20#issuecomment-6918262228).

Use the pinned Rust toolchain and `cargo fetch --locked` to obtain the original
dependencies. `cargo metadata --locked --format-version 1` identifies the source
directory for `libgit2-sys`; copy that whole package to a local dependency fork
and edit its `libgit2/deps/xdiff` sources. Preserve its original LGPL notices.
Build the host with a local Cargo patch, for example on a matching native target:

```sh
cargo --config 'patch.crates-io.libgit2-sys.path="/absolute/path/to/modified-libgit2-sys"' \
  build --release -p aionui-app --bin aelix-studio-host --target <rust-target>
```

The local patch intentionally updates the modified checkout's lockfile to the
local source; the release tag's original `Cargo.lock` remains the reference for
the unmodified dependency versions and checksums. Use the release policy's Rust
flags for the selected target (`-C target-feature=+crt-static` on Windows), and
the pinned Linux build image above for Linux builds. This ordinary Cargo build
produces the modified host without requiring the release allow list to accept
changed source hashes. Distributing a new release through the strict packaging
pipeline requires auditing the modified sources and updating their native-source
and notice hashes in that fork.

## Update checks and existing data

`POST /api/system/check-update` is disabled by default, including requests
that supply a `repo`. It returns HTTP 400 / `UPDATE_CHECK_DISABLED` with an explanation before making
an update request. To opt in, set `AELIX_STUDIO_HOST_UPDATE_CHECK=1` before
starting the host and explicitly supply a repository in the request or via
`AIONUI_GITHUB_REPO=owner/repo`. There is no built-in upstream repository
fallback. This endpoint retains its existing semantic-version release lookup;
it does not install host releases or interpret `host-v*` release tags.

The HTTP User-Agent is `aelix-studio-host/<workspace version>`; the DingTalk
stream registration's `ua` identity and ACP `clientInfo.name` are
`aelix-studio-host`. The canonical ACP `Implementation` contract defines the
name as implementation metadata (`agent-client-protocol-schema-1.5.0/src/v1/agent.rs`).

The executable rename does not migrate data. The host still uses `--data-dir`
(default `data`), `aionui-backend.db`, existing `AIONUI_*_DIR` overrides and
existing log filenames. Work directories come from `--work-dir`,
`AIONUI_WORK_DIR`, then `--data-dir`; bundled resources are located relative
to the executable's parent directory, not its filename. Studio owns the
choice of its data directory and its separate app identity work.

### Interfaces whose names stay unchanged

Studio continues to consume these compatibility interfaces. Renaming the
executable and release assets does not rename their wire markers, identifiers,
storage paths or configuration:

- Stdout markers: `AIONCORE_LISTENING` and `AIONCORE_READY`.
- Log filename suffix: `.aioncore.log`.
- Benign peer-already-running result: exit code `3` and
  `BOOTSTRAP_PEER_ALREADY_RUNNING` (the explanatory text uses the new host name).
- Bootstrap authentication: `AIONCORE_BOOTSTRAP_SECRET` and the
  `x-aioncore-bootstrap-secret` HTTP header.
- Existing data directories, `aionui-backend.db`, and `AIONUI_*` environment
  variables (including directory and helper/runtime overrides).
- Internal crate/module names and API contract identifiers remain upstream names.

Studio's archive/member/resolver changes are tracked in
[Studio #28](https://github.com/handochan/aelix-studio/issues/28). This PR changes
the host only.

Other external access defaults, mirrors and connection-attempt auditing
remain PR ② of [#2](https://github.com/handochan/aelix-studio-host/issues/2).

## Dependency checks

CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) runs migration
immutability, `cargo fmt`, `cargo clippy -D warnings`, `cargo nextest`, the
release-script tests, a linux-x64 host smoke, and cargo-deny
([`deny.toml`](deny.toml)): licenses, bans and sources on every run, and
RustSec advisories as described below.
The dependency policy covers the five release targets with default features
and workspace development dependencies. The release PR workflow also builds
the default-feature application and runs its smoke on all five targets,
including Windows and the Linux GLIBC ceilings.

### When each check runs

The RustSec database changes outside this repository, so a newly published
advisory used to fail `main` and every open pull request at once. Since
decision D18 ([#30](https://github.com/handochan/aelix-studio-host/issues/30),
2026-11-16) the advisory check holds only a change that can itself bring an
advisory into the checked graph, and a release:

| Run | cargo-deny checks |
| --- | --- |
| Every push and pull request (`ci.yml`, "Dependency policy") | `cargo deny --locked check bans licenses sources` |
| A push or pull request that changes a dependency input (`ci.yml`, "RustSec advisories") | also `cargo deny --locked check advisories` |
| Mondays 00:17 UTC and manual runs ([`advisories.yml`](.github/workflows/advisories.yml)) | `cargo deny --locked check advisories` |
| A `host-v*` release tag (`release.yml`, "RustSec advisories (release gate)" and again in "Publish GitHub release") | `cargo deny --locked check advisories` on the release commit, twice |
| A manual release run (`release.yml`, "RustSec advisories (release gate)") | `cargo deny --locked check advisories` on that commit |

- **Dependency inputs** are `Cargo.lock`, `deny.toml`, every `Cargo.toml`
  (features and targets select the checked graph without changing the
  lockfile) and the cargo-deny action. A pull request is judged by its own
  commits since the merge base, a branch push or manual CI run by all commits
  not on `origin/main`, and a push to `main` by the commits of that push. When
  that cannot be determined, the advisory check runs
  ([`changed_inputs.py`](scripts/deny/changed_inputs.py)). On other runs the
  "RustSec advisories" job is shown as skipped.
- **Weekly run:** a new advisory is noticed up to a week after publication. A
  failing run on `main` creates one tracking Issue, "[Host] RustSec advisory
  check fails on main", or reopens and rewrites the existing one; it comments
  only when the reported advisories change, and a passing run closes it. The
  Issue is recognised by a marker in its text and by its author, the Actions
  bot, so a run never opens a second one
  ([`advisory_issue.py`](scripts/deny/advisory_issue.py)). Only that job has
  `issues: write`. A manual run on another branch reports its result and
  leaves the Issue alone.
- **Releases:** a `host-v*` tag publishes only if the advisory check passes on
  the tagged commit, in the gate job and again immediately before the GitHub
  release is created ([How a release is built](#how-a-release-is-built)).
  A manual release run is a dry run of the gate job only. It shows whether
  the check passes on that commit, that the builds and the assembly still
  complete, and that nothing is published. It cannot show the publish job
  being stopped, because a manual run never reaches that job whatever the
  check says. That part is the workflow's structure, which
  [`test_workflow.py`](scripts/release/test_workflow.py) checks on the parsed
  workflow: the publish job needs the gate job, its whole condition requires
  the gate's success, and its own check is the last step before the release
  is created. A pull request's release dry run skips the gate.
- Every run uses [the cargo-deny action](.github/actions/cargo-deny/action.yml),
  the one place that pins the cargo-deny version and runs it. It installs
  only the checksummed binary from the installer's manifest
  (`fallback: none`); the installer then receives no GitHub token.

```sh
cargo deny --locked check bans licenses sources
cargo deny --locked check advisories
python3 -I -B -m unittest discover -s scripts/deny -p 'test_*.py' -v
```

### Policy and exceptions

- **Licenses:** crates must use a license on the allow list. Every crate
  marked `publish = false` is skipped, including third-party ones: our
  workspace crates (see [License](#license)) and, today, only aionrs'
  code-less hakari `workspace-hack` crate. `[sources]` limits git dependencies
  to aionrs. The BZip2 implementation used by zip 9 has a scoped license
  allowance for `libbz2-rs-sys =0.2.6` (`bzip2-1.0.6`); its distributed
  license text was checked separately from the general allow list.
- **Advisories:** dependency updates resolve 19 of the 20 inherited RustSec
  advisories, including all four zip notices, in
  [#7](https://github.com/handochan/aelix-studio-host/issues/7). Calamine 0.38
  also addresses RUSTSEC-2026-0436, published on 2026-11-03. New advisories fail
  the advisory check, including transitive unsound notices (`unsound = "all"`),
  except for the approved exceptions below. Host #23 upgrades rmcp to
  3.9.0 (0462), removes pin-utils through AWS updates (0441), and updates
  event-listener to 5.4.2 (0221) and lru to 0.18.2 (0253).
  [The dependency change record](docs/host-23-dependencies.md) lists every
  changed crate, its reason, and the SDK HTTP test scope.
- **Pre-Beta advisory batch:** [#34](https://github.com/handochan/aelix-studio-host/issues/34)
  updates Calamine to 0.39.0 (0628), Ed25519 Dalek to 3.0.0 with Curve25519
  Dalek 5.1.0 (0620), and serde_json to 1.0.157 (0649, 0650, 0659).
  SQLx SQLite 0.9.1 and rusqlite 0.41.1 now share libsqlite3-sys 0.39.1
  with bundled SQLite 3.54.1, resolving the RUSTSEC-2026-0459 baseline
  tracked in [#23](https://github.com/handochan/aelix-studio-host/issues/23).
- **User-approved advisory exception (2026-11-03):** RUSTSEC-2024-0449 is an
  unmaintained notice for `unsafe-libyaml`, with no patched version. It remains
  through both the host's `serde_yaml` and upstream aionrs' `aion-memory`;
  changing only the host parser cannot remove it. The owner approved this
  standing exception. Removal is tracked in
  [Later #18](https://github.com/handochan/aelix-studio-host/issues/18).
- **User-approved maintenance exceptions (2026-11-17):** RUSTSEC-2026-0543
  (`chrono` 0.4.44) and RUSTSEC-2026-0555 (`chrono-tz` 0.10.4) are unmaintained
  notices with no patched versions. `chrono` is required by host crates,
  aionrs and dependencies such as rmcp, cron and oauth2; `chrono-tz` is required
  through `aionui-app -> aionui-cron`. The owner approved these two exceptions
  with a recheck immediately before the first Beta
  ([#37](https://github.com/handochan/aelix-studio-host/issues/37); decision in
  [#35](https://github.com/handochan/aelix-studio-host/issues/35)). The same
  change resolves vulnerability RUSTSEC-2026-0544 by updating `libz-sys`
  1.1.31 to 1.1.33 through `git2 -> libgit2-sys`, without an exception.
  No other crate version or Cargo manifest changes. Its native-source release
  pin and Apache NOTICE audit binding are refreshed from the checksum-verified
  crate and its published upstream revision; the build recipe and original
  license notices are unchanged.
- **User-approved exception until after the first Beta (2026-12-28):**
  RUSTSEC-2026-0706 is an unsoundness in `git2::DiffBinaryFile::data()`. The
  host never calls that function, and [`clippy.toml`](clippy.toml) refuses
  every call, so the lint job fails before the exception could matter. The only
  fixed version, `git2` 0.22.0, moves to libgit2 2.0.0; that update and the
  removal of both entries follow after the first Beta
  ([#94](https://github.com/handochan/aelix-studio-host/issues/94)).
- **libgit2 update (2026-12-29):** `libgit2-sys` 0.18.9+1.9.8 resolves
  RUSTSEC-2026-0731, a one-byte read before the buffer in `git_submodule_lookup`
  for a name made only of `/`, without an exception. This holds for the bundled
  copy: a build that links a system libgit2 needs 1.9.8 or later. The package also
  contains the security fixes of libgit2 1.9.5 and 1.9.7. Its bundled
  regular-expression library changes from PCRE 8.45 to PCRE2 10.47 under
  BSD-3-Clause. No other crate version or Cargo manifest changes. The native-source
  pins are refreshed from the checksum-verified crate, and the Apache NOTICE audit
  was repeated at its published upstream revision.

### Third-party release notices

[`notices.py`](scripts/release/notices.py) uses **cargo-about 0.8.4**, with
all five runner archives pinned by SHA-256 in
[`license-tools.json`](scripts/release/license-tools.json). This version supplies
both macOS architectures, Linux musl executables for the Debian build containers,
and Windows x64. Its root-manifest/target filtering and SPDX alternative selection
avoid inventing a second license detector. No ClearlyDefined data or mutable
upstream downloads are used during license resolution. The tool is downloaded
from its fixed release, checksum-verified, extracted without executing archive
paths, and its version is checked before use.

Each target uses the default features of `aionui-app`, its own target-filtered
graph and `--locked --offline --fail`. Build dependencies are deliberately retained
as a conservative superset; dev dependencies are excluded. The five graphs differ,
so no cross-target union is substituted. Crate SPDX choices are checked against
`deny.toml`, including exact-name/exact-version exceptions. Unsupported policy
syntax, a missing license text/original, nonzero exit, or an error/parse diagnostic
on stderr fails the build even if the tool exits zero. `deny.toml` is not modified.

The separate native-source allow list is
[`native-sources.json`](scripts/release/native-sources.json), following the
[owner's host #20 decision](https://github.com/handochan/aelix-studio-host/issues/20).
Every entry pins the package version, original `.crate` SHA-256, unpacked package
file inventory, native file inventory, build recipe, component/source hashes,
license conditions and verbatim notice-file hashes. Components include libgit2
1.9.8 with its complete `COPYING`/LINKING EXCEPTION, llhttp, xdiff, PCRE2, libgit2's
alternative zlib/winhttp sources, SQLite 3.54.1's disclaimer and blessing,
AWS-LC and its Fiat/s2n-bignum/Jitter Entropy code, ring, zlib/zlib-ng,
Zstandard 1.5.7 and the BZip2 Rust implementation/header. Snapshot-only
subcomponents are identified by their containing package version and exact source
hash rather than an invented upstream version. Compiler probes, benchmark/test
files and Windows import libraries are also inventoried, with their package
licenses; this does not assert they are runtime C implementations.

Discovery scans C/C++/Objective-C, assembly, headers and prebuilt native libraries
in the resolved package sources, together with `links` declarations. This includes
`.inc`, `.inl`, `.hh`, `.ipp`, `.tcc`, `.sx`, `.nasm`, `.c++`, `.cppm`, `.def`,
Perl assembly generators (`.pl`), CUDA sources and native `.in` templates, in
addition to the usual `.c`/`.h`/`.S` and library/object extensions. It checks
all files of each native package as well as native files and build recipes, so
new/removed/changed source or templates cannot silently pass. Private workspace
packages are scanned too. Unknown native packages, versions, hashes, uncovered
source paths, missing originals or unknown Cargo native-link outputs fail closed.
The scanner is an inventory of packaged source, not a general static analyzer of
arbitrary future build scripts or code downloaded by them.

The [2026-11-11 owner decision](https://github.com/handochan/aelix-studio-host/issues/20#issuecomment-6771825765)
explicitly approves xdiff as **LGPL-2.1-or-later**, separately from libgit2's
linking exception. xdiff is statically linked in the five default-feature release
builds. The audited winhttp `.def` source superset receives the same corresponding
source information; these definition files are unused by MSVC. Every affected
notice preamble and generated release note names the public host repository,
actual release tag/commit, that ref's Cargo.lock and the rebuild procedure above.
They also name the corresponding-source `.crate` release asset, direct crates.io
URL and original checksum. The source asset record is bound to every target's
notice context and the final provenance; it is included in dry runs as well.
Missing or altered LGPL preambles and mismatched tag/commit references fail
archive verification and assembly.

The expanded source inventory changed four existing packages; original package,
archive, build recipe and notice bytes did not change. `inventoryReview` in the
native policy records every added path and before/after inventory hash:

| Package | Previous → expanded files | Added source categories |
| --- | ---: | --- |
| aws-lc-sys 0.47.0 | 1908 → 1990 | 75 `.pl`, 4 `.inc`, 3 header `.in` |
| libgit2-sys 0.18.4+1.9.3 | 564 → 569 | 2 winhttp `.def`, 3 header `.in` |
| libz-sys 1.1.31 | 179 → 186 | 7 zlib-ng header `.in` |
| ring 0.17.14 | 152 → 193 | 38 `.pl`, 2 `.inl`, 1 `.inc` |

Their existing Apache/ISC/Zlib source notices remain applicable; the newly explicit
LGPL approval and source guidance are recorded on xdiff/winhttp. No crate version
or dependency license selection changed.

The table describes that expansion. From 2026-12-29 on,
`inventoryReview.packageUpdates` lists the native files that a package update adds or
removes: `libgit2-sys` 0.18.9+1.9.8 has 582 instead of 569, because PCRE2 replaces
PCRE and libgit2 adds one header.

`cargo build --message-format=json-render-diagnostics` supplies the actual
`build-script-executed` link evidence for each release binary. Native records
distinguish explicit `static=` links, system/dynamic link declarations and no
native link output. A system library does not bypass source/notice checks: the
same pinned packaged-source superset is retained, and the actual link result is
recorded. This avoids forcing vendoring or changing dependency features. The
audited build recipes are `libgit2-sys/build.rs` (system probe then vendored C,
including llhttp/xdiff/PCRE2), `libsqlite3-sys/build.rs` (bundled or system),
`libz-sys/build.rs`, `zstd-sys/build.rs`, `ring/build.rs` and `aws-lc-sys/builder/`.
Their hashes are part of the allow list. Native composite-license scanning is
kept separate from Rust wrapper SPDX selection; checksum-verified wrapper
clarifications for libgit2-sys and zstd-sys prevent cargo-about's deprecated-GPL
parse error without discarding the native originals or suppressing diagnostics.

The TXT and JSON retain original licensing files recursively (including `NOTICE`,
`COPYING`, `COPYRIGHT`, `AUTHORS` and `LICENSES/`), original copyright/SPDX comment
blocks, and git repository-root licenses. Thus aionrs's original
`Copyright 2026 iOfficeAI` survives. JSON retains precise file bytes as base64
with SHA-256; TXT renders them for reading. Where published crates omit a license
file, [`license-sources.json`](scripts/release/license-sources.json) records the
exact published VCS revision and hashes of upstream originals checked into
[`licenses/`](scripts/release/licenses). These supplements cover ACP, SIMD,
clipboard-win, CRC, include_dir, objc2 and MCP crates; generated canonical text
alone is not treated as their original copyright notice.

For the current lockfile, the packaged sources contain no separate Apache NOTICE
files, but an additional upstream VCS-root audit found **two original AWS NOTICE
texts**, referenced by eleven package/version entries. Those exact originals are
pinned in `license-sources.json` and retained in every target's bundle. The owner
also approved directly associating the identical smithy-rs NOTICE with every
locked `aws-smithy-*` package/version: there are **12** such pairs. The main merge
for host #23 replaces retired Smithy versions and adds aws-smithy-schema while
retaining one aws-smithy-http version. The review's historical 18 entries are the entire no-VCS/non-GitHub
cross-check list, including six unrelated entries. The Smithy associations pin
the original NOTICE SHA and the distributed `.crate` SHA rather than inventing a
published VCS revision. This brings the per-target NOTICE references to 23. The audit
checked 490 upstream directories for 361 Apache-licensed package versions, with
five repository-URL corrections verified by byte-identical published manifests.
Its scope and unavailable-revision/non-GitHub cross-checks are recorded in the
same file; upstream absence is not asserted where a revision is unavailable.
The four active supplement/audit lists contain only versions in the current
Cargo.lock. The 26 retired records from the main dependency update were removed;
current AWS repository corrections and no-revision Smithy records were refreshed.
The lookup totals describe the cumulative audit. A regression test checks each
active crate/version against Cargo.lock.
All published package files are scanned regardless. New Apache package versions
require an updated NOTICE audit, and any discovered NOTICE is retained verbatim.
The original host `NOTICE` remains a separate archive member.
Missing originals fail generation. The source audit and actual per-target counts,
link choices, originals and `missingNotices` result are available in each build
receipt/inventory and dry-run artifact. Studio installer integration remains a
separate step after pinning a host release.

```sh
python3 -I -B -m unittest discover -s scripts/release -p 'test_*.py' -v
python3 -I -B scripts/release/notices.py --verify-output dist/release-linux-x64
```

## Tags and upstream remotes

- Never push upstream tags (`v*`) or `--tags`/`--follow-tags`/`--mirror` to
  this repository. A workflow runs from the pushed tag's own commit, and
  upstream tag commits contain upstream's release workflow (`push: tags: v*`,
  `contents: write`), so pushing a new upstream tag would try to publish a
  release here. The upstream tags already on origin do not trigger anything
  by existing.
- The `block-upstream-v-tags` ruleset rejects creating, updating or deleting
  `refs/tags/v*`; `host-v*` tags are not affected.
- Repository Actions settings require every action to be pinned to a full
  commit SHA and allow only GitHub-owned actions plus `Swatinem/rust-cache`
  and `taiki-e/install-action`. Upstream jobs that reference actions by tag
  fail before their first step. Jobs made only of `run:` steps are not stopped
  by this: upstream's `build-manual.yml` has two (matrix preparation and
  summary, `workflow_dispatch` only, `contents: read`) and stayed dispatchable
  on `main` until this repository's workflows replaced it. Adding another
  third-party action requires the repository owner to extend the allowlist.
- Keep the `upstream` remote fetch-only, and every local clone must set
  `git config remote.upstream.tagOpt --no-tags`.
- Upstream changes are adopted deliberately (stable tags or selected commits)
  on a separate branch with review and the same CI; `.github/workflows/` here
  is ours and upstream workflow changes are not taken.

## Studio WebUI authentication

Studio starts the host on IPv4 loopback with `--local --studio-auth`.
The supervisor writes a fresh 64-character hexadecimal credential to stdin
and closes the pipe. It sends that credential in the
`x-aionui-studio-auth` header for trusted desktop and setup requests only.
The host checks the canonical loopback Origin when present and consumes the
header before routing. Native supervisor requests can omit Origin.

Browser requests use the existing operator login. The Studio WebUI
listener checks the browser-facing Host and Origin before forwarding the
request using the host's loopback authority. The host checks the operator
session again before serving protected HTTP routes or accepting WebSocket
upgrades. Open browser WebSockets close when the credential expires, the
user logs out, or the account or session generation is revoked. Conversation
helpers retain access to their config and diagnose routes and dedicated
runtime capabilities.

Changing or resetting the operator password from the desktop app ends every
browser session in the same database write, and withdraws QR codes that were
not used yet. Open browser WebSockets close at the next session check, which
runs every second, and other devices sign in again with the new password. The
desktop app stays connected, because it uses the launch credential instead of
a session, and running agents continue.

Stop the standalone WebUI before running the offline password command.
The command acquires the server's data-directory lock before reading a new
password. A successful reset replaces the password and revokes old sessions
in one database write.

```bash
aelix-studio-host --data-dir /path/to/webui-data user set-password --require-stopped
```

## Host-managed outbound access

This follows [Studio #15](https://github.com/handochan/aelix-studio/issues/15)
and the 2026-11-01/02 decisions in [host #2](https://github.com/handochan/aelix-studio-host/issues/2).
Implicit host downloads and remote-image fetching are off by default. Provider
endpoints and explicitly configured custom agents, MCP servers and custom skills
remain user choices. In particular, a user's npm/npx command is allowed: npm's
normal public-registry default applies unless a host mirror is configured.

| Surface | Default behavior | Explicit configuration |
| --- | --- | --- |
| Host update check | `UPDATE_CHECK_DISABLED` | `AELIX_STUDIO_HOST_UPDATE_CHECK=1` plus repository |
| Managed Node download | No public fallback; local cache/bundle still usable | `AELIX_STUDIO_HOST_NODE_MIRROR=https://mirror.example/node/dist/` |
| Host-predefined npx registry agents / implicit npm | `OUTBOUND_DISABLED` without a host mirror | `AELIX_STUDIO_HOST_NPM_REGISTRY=https://mirror.example/repository/npm/` |
| User-configured npm/npx (custom agent or MCP) | Allowed, normal npm configuration/public default | The same optional npm mirror; applies to explicit paths and Node npx-cli.js wrappers too |
| Remote images (`/api/fs/fetch-remote-image`) | HTTP 403, `REMOTE_IMAGE_DISABLED` with reason; no request | `AELIX_STUDIO_HOST_REMOTE_IMAGES=1` preserves existing image host validation |
| OfficeCLI missing binary / daily update | No installer/update HTTP; restore Studio's binary or PATH | Studio owns installation and updates |
| Public WebUI tunnel / Moltbook | Removed from builtin bundle/catalog | Custom imports are unaffected |

No predefined pnpx/bunx/uvx launch sites were found in the checked host registry.
Implicit uses of these launchers are rejected because they have no host mirror
contract. Known Node npx-cli.js wrappers follow the npm policy. This controls
host launch preparation, not arbitrary code run by a configured agent/skill.
MCP preparation failures are saved as conversation tips and emit an
owner/conversation-scoped warning in the existing
`message.stream` tips channel, with a reason; they do not terminate a turn or
silently disappear. Connection-test history is not overwritten by a session
attachment failure. Capability-incompatible transports remain silent selection
filters.

### Settings Studio must forward

These are host-process environment settings, read at launch. Set them in the
build/resource-preparation environment **and** the host launch environment where
applicable; setting them only in the renderer does not configure the host.

| Setting | Build / resource preparation | Host execution |
| --- | --- | --- |
| `AELIX_STUDIO_HOST_NODE_MIRROR` | Required when host prepares/downloads managed Node; use the official archive bytes under the mirror prefix | Required only if a local cache/bundle is unavailable and downloading is intended |
| `AELIX_STUDIO_HOST_NPM_REGISTRY` | Forward if preparation intentionally invokes npm/npx | Enables host-predefined registry agents; overrides the registry for user npm/npx when set |
| `AELIX_STUDIO_HOST_REMOTE_IMAGES` | No build download required | Omit/other values disable fetching; exactly `1` opts in. Restart the host after changing it |

Mirror URLs must be HTTP(S), without embedded credentials, query or fragment.
Node appends `v24.11.0/node-v24.11.0-<platform>.<extension>`; redirects are
rejected and errors never fall back to nodejs.org. All downloaded Node archives,
including mirror responses, **must** match the five pinned values from the
[official Node 24.11.0 SHASUMS256](https://nodejs.org/dist/v24.11.0/SHASUMS256.txt)
before extraction. The verbatim source manifest is checked in beside the
runtime implementation. Repacking an archive changes its hash and is rejected.
Studio must also verify these same archive hashes before supplying an expanded
Node bundle. Expanded local directories retain the existing layout/version
validation; an archive hash is not misrepresented as a directory hash.

For npm/npx, registry selection and offline/background-request settings are
injected after environment cleaning. With no host mirror, explicit user commands
retain normal npm configuration; with a mirror, serve metadata, tarballs and
transitive dependencies there. npm update notifications/audit/fund are disabled.
A configured package or its install scripts can still make their own requests;
these settings are source selection, not a general process firewall.
Studio integration/installed-app acceptance remains in [Studio #28](https://github.com/handochan/aelix-studio/issues/28).

### Builtin upgrade and internet-dependent skills

Retirement affects only host-owned builtin directories and `source=builtin`
catalog rows. User custom skills, including same-name imports, are preserved.
If an upgrade cannot delete/refresh the old tree (locked file, permissions or
rename failure), the host starts with a filtered fallback and warns. Retired
skills and old OfficeCLI-family skills are hidden from discovery, catalog,
read and session-use paths. Unsafe OfficeCLI installer instructions are never
returned from builtin paths, even if physical cleanup failed. A later successful
refresh restores safe current builtin skills.

`aionui-webui-setup` documents same-network/VPN access only. The unchanged
`morph-ppt-3d`, `mermaid`, `openclaw-setup` and `ui-ux-pro-max` skills include
internet-dependent instructions/resources and run on user request; importing
or invoking them is not an offline/zero-egress acceptance claim.

### Outbound-attempt verification

Linux CI wraps the default functional smoke with `outbound_audit.py`: startup,
blocked predefined registry-agent checks, remote-image rejection, retired
builtin absence, OfficeCLI missing-binary requests, synthetic ACP session,
prompt/reply, idle and shutdown. A second audited flow uses real Node/npm/npx
against a loopback registry (bare and absolute-path npx). Fixtures are prepared
before auditing; no fixture is shipped in the host release.

`strace -ff` follows the complete process tree and records attempted IPv4/IPv6
connect/send calls, including failed calls. Loopback/Unix IPC are allowed; DNS
port 53 counts as outbound even on loopback. Incomplete/unparseable evidence
fails closed (87). If nonempty `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY` is
present (case-insensitive), or `npm_config_proxy`/`npm_config_https_proxy` is
set, the auditor refuses execution with 87. It also checks launch-time project,
user and global `.npmrc` files, including explicit npm config paths and config
redirects; nonempty proxy entries or unreadable configuration fail closed.
Values and credentials are never included in its report. `NO_PROXY` is not an
exemption. This preflight does not discover command-line config overrides or
files/configurations created or selected later by a child in another directory;
those cases are outside the accepted fixture, and tracing a proxy endpoint alone
does not establish its ultimate destination.
Parent and child-process TCP/UDP positive controls must each be detected and
fail the audit with 86. JSON reports are uploaded; raw buffer-suppressed traces
are deleted. This measures the exercised Linux defaults/local-mirror fixture,
not arbitrary configured providers, third-party agents, proxies or internet skills.

```sh
python3 -I -B scripts/release/outbound_audit.py --report smoke/outbound.json -- \
  python3 -I -B scripts/release/smoke.py --binary target/debug/aelix-studio-host --report smoke/report.json
```

The direct Codex session/title handshake and MCP connection-test client names
also identify `aelix-studio-host`. Internal subprocess labels, crate/module names,
cookies and the compatibility interfaces listed above retain their identifiers.
