# Contributing

## Developer Certificate of Origin

This project uses the [Developer Certificate of Origin 1.1](DCO). Sign off every commit to
certify that you wrote it or otherwise have the right to submit it under the project licence:

```sh
git commit -s
```

CI rejects pull requests whose commits lack a `Signed-off-by` line matching the author. Commit
messages follow [Conventional Commits](https://www.conventionalcommits.org/).

## Before you open a pull request

Each job in `.github/workflows/ci.yml` runs `nix develop -c scripts/ci/<job>.sh`, so
`nix develop -c scripts/ci/lint.sh` runs a job exactly as CI does. The dev shell installs a git
pre-commit hook (`scripts/hooks/pre-commit`) that checks formatting before each commit.

A pull request runs `lint` and `test`; the merge queue also runs `kubernetes` on the commit that is about to land. Or run what CI runs, inside `nix develop`:

```sh
cargo fmt --all --check && nixfmt --check flake.nix && shellcheck scripts/*.sh && jactionlint
cargo lint                                   # clippy, all targets and features, -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items
cargo nextest run --workspace
cargo deny --locked check
bun install --frozen-lockfile && node_modules/.bin/zeabur-oss-levels
./scripts/check-chart.sh
```

Generated files are committed and checked by tests. Regenerate them with:

```sh
cargo run -q -p zeabur-builder -- crds > deploy/chart/crds/crds.yaml
ZEABUR_BUILDER_BLESS=1 cargo nextest run -p zeabur-builder-jobspec   # build Job golden files
```

Review a golden-file diff like code: it is exactly what will run in every build.

A comment says only what the code cannot: a quirk and its cause, a workaround, or the specification,
upstream source or prior art behind behaviour that must not change, cited in rustdoc. It holds no
design rationale. Cite only what you have read. Do not cite an unread source; if it matters, note it
in internal docs or an issue. Write documentation first in English, Traditional Chinese or
Simplified Chinese.

## Crate levels

A crate may depend only on crates of a lower level (`[workspace.metadata.levels]` in
`Cargo.toml`, checked by `zeabur-oss-levels`):

| Level | Crate | Holds |
|---|---|---|
| 0 | `zeabur-builder-core` | Repository keys, tags, routing, build results |
| 1 | `zeabur-builder-api` | The custom resources |
| 2 | `zeabur-builder-jobspec` | The build Job |
| 3 | `zeabur-builder` | The binary |
| 3 | `zeabur-builder-agent` | The agent planner: writes a Dockerfile and trial-builds it |

Levels 0 to 2 are pure: no I/O, no clock, no randomness. The controller's decisions are
functions of their inputs, so they are tested without a cluster.

## Toolchain, lints and dependencies

Shared with [Zeabur Identity](https://github.com/zeabur-oss/identity):

- `rust-toolchain.toml` sets the compiler: the nightly (by date), components and targets. `nix develop`
  builds exactly that toolchain, and rustup, which reads the same file, installs it outside Nix. Renovate proposes the new nightly date in `rust-toolchain.toml` (its `rust-toolchain` manager, after the preset's seven-day wait). On that pull request, check that `nix flake update rust-overlay` resolves the date and fix any new clippy lints.
  The date is the same in every zeabur-oss Rust repository, so the four bump pull requests merge together.
- Lints are set once in `Cargo.toml`. All are `warn`, and `cargo lint` turns them into errors.
  Suppress with `#[expect(lint, reason = "…")]`. Only the binary's `output` module writes to
  stdout or stderr.
- `cargo deny check` enforces `deny.toml`: OSI-approved licences, crates.io only, aws-lc-rs as
  the only cryptographic backend, no advisories.
- Cargo does not pick a release younger than seven days (`.cargo/config.toml`).

## Compiler cache (optional)

The repository sets up no compiler cache. To share compiled crates between checkouts and
worktrees on your machine, install [kache](https://ninja.kunobi.com/docs/kache/getting-started/c-cpp)
and set `RUSTC_WRAPPER=kache` in your shell profile; `nix develop` keeps it. The C code that build
scripts compile (aws-lc-sys) goes through kache too, with no further setup.
`scripts/build-images.sh` unsets `RUSTC_WRAPPER`, so image binaries are always compiled.

## JSON in tests

- **`json!`, not raw strings.** Tests build JSON with `serde_json::json!`. They compare whole
  objects (`assert_eq!(serde_json::to_value(&typed)?, json!({ … }))`) or deserialize one
  (`serde_json::from_value::<Typed>(json!({ … }))`), and never index into a `Value`.
- **A raw string only where the exact bytes are the subject**: malformed or byte-exact parser
  input, a signature over a body, a golden file, NDJSON. A one-line comment says why.
- **Production code** reads and writes a known shape through a typed struct, not `json!`.

## Tests against a cluster

`scripts/ci/kubernetes.sh` is the cluster job of CI, which runs in the merge queue. It creates
the k3d cluster `zeabur-builder` with its own kubeconfig (`target/ci/kubeconfig`), runs the controller's `#[ignore]`d tests that need a kube-apiserver, builds the images, installs the chart from
`deploy/chart`, builds the sample Builds from Git (a Dockerfile in `team-a` and `team-b`, Railpack
in `team-a`), waits for the two samples that fail on purpose, runs `scripts/example-isolation.sh`,
`scripts/example-admission.sh` and `scripts/example-archive.sh`, and deletes the cluster. Run it on a Linux machine with Docker; `ZEABUR_CI_KEEP=1` keeps the
cluster. CI runs it twice: with the chart's default `rbac.clusterWide=true`, and with
`ZEABUR_CI_RBAC=namespaced`, which installs `rbac.clusterWide=false` with a RoleBinding in `team-a`
and `team-b` and checks that a build in a namespace without one fails with a message that names
the ClusterRole to bind. It keeps the log of every Pod, the build Pods included, in `$CI_ARTIFACTS/pods`
(`target/ci/artifacts` by default; the artifacts `kubernetes-clusterWide` and `kubernetes-namespaced` in CI). When it fails, it also
keeps the Builds, BuildRuns and events there, and prints each buildkitd's network and the result of
a one-step build that fetches from a `RUN` step.

To work against a cluster by hand, use a disposable one with its own kubeconfig, never your normal
context:

```sh
export KUBECONFIG=$(mktemp -d)/kubeconfig
k3d cluster create zeabur-builder --registry-create zeabur-builder-registry
scripts/build-images.sh zeabur-builder dev
export TAG="dev-$(date +%s)"
export IMAGE_PREFIX=$(scripts/push-images.sh zeabur-builder-registry zeabur-builder dev "$TAG")
scripts/deploy-example.sh k3d-zeabur-builder team-a/whoami team-a/hello-python
```

Load images into k3d through its registry, never with `k3d image import` or `ctr image import`:
k3d 5.9.0 can report success for an import that never ran. `scripts/push-images.sh` pushes the
images to the registry and prints the `IMAGE_PREFIX` the cluster pulls them by. Push each run under
a new tag, as the chart's pull policy is `IfNotPresent`. It pushes to `127.0.0.1` over plain HTTP,
so Docker must treat `127.0.0.0/8` as an insecure registry. That is the default, but an
`insecure-registries` list in `/etc/docker/daemon.json` replaces it: add `"127.0.0.0/8"` to that list.

`scripts/deploy-example.sh` starts the test registry in `deploy/examples/registry.yaml` with a
new token key, creates the namespaces in `NAMESPACES` (default `team-a team-b`), installs the
chart, applies `deploy/examples/builds.yaml` and waits for each named Build's
`status.latestImage`. It stops at the first failed `BuildRun`.

```sh
kubectl -n team-a get build -o wide        # Ready, Revision, Image
kubectl -n team-a get buildrun             # Phase, Reason, Started, Finished
kubectl -n team-a logs job/<buildrun>      # buildctl progress
k3d cluster delete zeabur-builder
```

## Releases

The Release workflow, `.github/workflows/release.yml`, builds and smokes the images on both
architectures, then pushes, signs and attests them and the chart with `zeabur-oss-release` of
[zeabur-oss/.github](https://github.com/zeabur-oss/.github).

A pull request that changes what users of the controller, the images or the chart see adds a change
file. `nix develop -c knope document-change` asks for its level and summary and writes it to
`.changeset/`; add paragraphs under the summary when it needs them:

```md
---
default: patch
---

# Railpack builds keep the frontend's cache between builds
```

Choose the level by the effect on users: `major` when they have to change something, `minor` for
something new, `patch` for a fix (before 1.0, a `major` change makes the next minor
version, such as 0.2.0 after 0.1.2, and a `minor` change the next patch). A change only to CI or tooling needs
none; label the pull request `changelog: none` when its title is `feat`, `fix` or `perf` and users
see no difference. The Changeset check enforces this. Keep each paragraph on one line: the section
becomes the release body as it is.

To release:

1. Run the Release pull request workflow, with `prerelease: rc` for a release candidate. knope
   turns the change files into the next `CHANGELOG.md` section and sets the version in
   `Cargo.toml`, `Cargo.lock` and the chart's `Chart.yaml`, and zeabur-oss-bot opens
   `chore(release): vX.Y.Z`. Edit `CHANGELOG.md` on that branch if the section should read
   differently.
2. Optionally rehearse: run the Release workflow by hand with the version. It builds and smokes
   the images and publishes nothing.
3. Merge the release pull request. zeabur-oss-bot tags the merge commit, and the Release workflow
   creates the draft release with its assets and verifies them. When the run has passed, check
   the draft and publish it. If the verify job fails because of the check itself, fix the check
   and run the failed jobs again.

Publishing a stable release advances the matching Actions alias. For example, publishing
`v0.3.7` advances `0.3`. The alias never includes the leading `v` reserved for immutable
release tags. Pre-releases and older patch releases leave it alone. The release PR updates
the published workflow examples to the matching minor line. A pre-release uses its full tag.
