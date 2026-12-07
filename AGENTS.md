# AGENTS.md

## Rust Toolchain Policy

- `rust-toolchain.toml` is the single source of truth for the pinned `MAJOR.MINOR.PATCH` stable Rust compiler (`1.100.1`) and required components (`rustfmt`, `clippy`).
- `Cargo.toml` `package.rust-version` must match `toolchain.channel` in `rust-toolchain.toml` (`1.100.1`).
- Do not switch `rust-toolchain.toml` to floating channels (`stable`, `nightly`, or `MAJOR.MINOR`) or hardcode `cargo +<version>` overrides in documentation or scripts. Let `rustup` resolve the compiler from `rust-toolchain.toml`.
- `.github/workflows/ci.yml` parses `toolchain.channel` directly from `rust-toolchain.toml`, sets `rustup default` to that pinned channel and prunes every non-pinned host toolchain in `jobs.build` so `Swatinem/rust-cache` compiler hashes stay stable across runner updates, and verifies the active host compiler, `Cargo.toml` `rust_version`, and `cross` container compiler.
- In `jobs.build`, fast steps that do not compile workspace dependencies (`Run cargo fmt` and `Install cross` with `fallback: none` and step-scoped `CARGO_NET_OFFLINE: "true"`) run before `Cache Cargo artifacts` (`cache-bin: false`, `cache-on-failure: false`), while `Verify cross toolchain` runs after cache restore because `cross rustc --lib` compiles dependencies. Dependency caches are saved only when all build, lint, test, and smoke verification steps pass.
- Keep `Cargo.lock` unchanged unless intentionally updating dependencies (`--locked` is enforced across CI).

## Supported Release Targets

`.github/workflows/ci.yml` builds, tests, and verifies release archives for:

- `x86_64-unknown-linux-gnu` (`ubuntu22`, dynamic glibc)
- `x86_64-unknown-linux-musl` (`ubuntu22`, static CRT via `[target.x86_64-unknown-linux-musl]` in `.cargo/config.toml`)
- `aarch64-unknown-linux-musl` (`ubuntu24`, static CRT via `[target.aarch64-unknown-linux-musl]` in `.cargo/config.toml`)
- `aarch64-apple-darwin` (`macos`)
- `x86_64-pc-windows-msvc` (`windows`, static CRT via `[target.x86_64-pc-windows-msvc]` in `.cargo/config.toml`)

`.cargo/config.toml` intentionally omits `[build]` overrides so bare `cargo` commands use the native host target (`target/debug` and `target/release`) across Linux, macOS, and Windows. Do **not** enable `+crt-static` globally or for `x86_64-unknown-linux-gnu`: `cncli` resolves hostnames via system `getaddrinfo`, and static-pie glibc builds embed `__evoke_link_warning_getaddrinfo` with runtime NSS `dlopen` hazards and break host proc-macro compilation.

## Verifying the Active Toolchain

Before building or running checks, confirm that `rustup` resolves the pinned compiler without a `RUSTUP_TOOLCHAIN` environment override and that `Cargo.toml` matches `rust-toolchain.toml`:

```bash
(unset RUSTUP_TOOLCHAIN && rustc -V)
# Expected prefix: rustc 1.100.1 
```

```bash
cargo metadata --locked --no-deps --format-version 1 | jq -er '.packages[] | select(.name == "cncli") | .rust_version'
# Expected output: 1.100.1
```

On ephemeral CI runners (`jobs.build`), `Verify active host toolchain` sets `rustup default` to the pinned channel, uninstalls preinstalled non-pinned toolchains (anything outside `<channel>` and `<channel>-*`, such as floating `stable-*`), and re-checks `rustup toolchain list --quiet` (stripping `\r` for Windows `rustup.exe` compatibility) before `Cache Cargo artifacts` computes toolchain hashes:

```bash
(unset RUSTUP_TOOLCHAIN && rustup toolchain list --quiet | tr -d '\r')
# Expected in CI after pruning: only 1.100.1 or 1.100.1-<host>
```

`Install cross` (`fallback: none`, step-scoped `CARGO_NET_OFFLINE: "true"`) runs ahead of `Cache Cargo artifacts` so `cross --version` skips crate downloads and `${CARGO_HOME}/bin/cross` is excluded from cache archives, whereas `Verify cross toolchain` runs after `Cache Cargo artifacts` because `cross rustc --locked --release --lib` compiles dependencies. When verifying the `x86_64-unknown-linux-musl` `cross` container compiler, pass `-vV` via `cross rustc` (because `cross 0.2.5` intercepts bare `-V` and `--version` flags on the host). Note that `cross 0.2.5` runs `rustup toolchain add` on the host first and prints an indented status banner (`  1.100.1-... unchanged - rustc ...`) to stdout before the container's `rustc -vV` block, so automated checks must inspect the unindented `rustc 1.100.1 ` and `release: 1.100.1` lines rather than assuming `rustc` appears on line 1 of stdout:

```bash
(unset RUSTUP_TOOLCHAIN && cross rustc --locked --release --lib --target x86_64-unknown-linux-musl -- -vV)
```

## Locked Local Verification Commands (CI Parity)

Run the locked checks matching `.github/workflows/ci.yml`:

```bash
cargo metadata --locked --no-deps --format-version 1 | jq -e '
  (.packages[] | select(.name == "cncli")) as $pkg
  | ($pkg.license == "Apache-2.0")
  and (
    [ $pkg.dependencies[] | select(.source != null and (.source | startswith("git+"))) ]
    | length > 0
    and all(
      ((.req | type) == "string" and .req != "*" and (.req | length > 0))
      and (.source | test("^git\\+https://[^?]+\\?rev=[0-9a-f]{40}$"))
    )
  )
  and (
    [ $pkg.dependencies[] | select(.name == "curve25519-dalek") ]
    | all((.features | index("simd_backend")) == null)
  )
'
cargo deny --locked check advisories licenses sources bans
cargo check --locked
cargo fmt --all -- --check
cargo clippy --locked --release -- -D warnings
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --locked --release
```

### Dependency Security, License & Pinning Policy (`deny.toml`)

CI (`jobs.security`, `cargo-deny 0.22.3`) and `scripts/verify-local.sh` enforce `deny.toml` across all five release targets (`x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`):

- **Manifest metadata & git pins**: `Cargo.toml` sets `license = "Apache-2.0"` (matching `LICENSE`), and every direct git dependency must specify an explicit semver `version` (`wildcards = "deny"`) and a 40-character lowercase commit `rev` SHA on an allowed `txpipe` repository (`pallas`, `vrf`, `curve25519-dalek`). `deny.toml` sets `required-git-spec = "branch"` so `vrf_dalek`'s upstream `branch` dependency on `txpipe/curve25519-dalek` passes graph checks while `jq -e` enforces 40-character `rev` pins on all direct git dependencies in `Cargo.toml`.
- **Advisories & time-bounded waivers**: `yanked = "deny"`, `unmaintained = "all"`, `unsound = "all"`, and `unused-ignored-advisory = "deny"` are enforced. Every entry in `[advisories].ignore` must set an explicit upstream `reason` and ISO-8601 `expiry` date (`2027-03-01`). `RUSTSEC-2026-0620` (`curve25519-dalek 3.2.0` AVX-512 backend) may only be waived while `cncli` builds on pinned stable `rustc 1.100.1` without nightly `simd_backend` or `+avx512ifma` / `target-cpu=native` flags.
- **Permissive SPDX licenses**: `[licenses]` restricts dependencies to the repository's permissive SPDX allowlist and verifies `vrf_dalek@0.1.0` as `Apache-2.0` via `[[licenses.clarify]]`.

Note: `Cargo.toml` sets `opt-level = 2` for `[profile.dev.package."*"]` and `[profile.test]` while keeping `debug-assertions` and `overflow-checks` enabled, so local `cargo test --locked` runs the full-epoch 432,000-slot VRF and `dashu-int` schedule tests at optimized speed without disabling integer bounds checks. You can also target fast integration suites directly during iteration:

```bash
cargo test --locked --test cli_outcomes --test sign_verify
cargo test --locked --test leaderlog_postgres_script
cargo test --locked --test leaderlog_verifier
cargo test --locked --release --test leaderlog_node_parity
```

### Static `musl` Builds (Linux)

Install `musl-tools`, `musl-dev`, `pkg-config`, `build-essential`, `zlib1g-dev`, and `jq` (so `cc`-backed crates compile cleanly and `tests/leaderlog_postgres_script.rs` executes without skipping):

```bash
# On x86_64 Linux:
rustup target add x86_64-unknown-linux-musl
cargo clippy --locked --release --target x86_64-unknown-linux-musl -- -D warnings
cargo test --locked --release --target x86_64-unknown-linux-musl
cargo build --locked --release --target x86_64-unknown-linux-musl

# On ARM64 Linux (Ubuntu's musl-tools provides musl-gcc rather than aarch64-linux-musl-gcc):
rustup target add aarch64-unknown-linux-musl
CC_aarch64_unknown_linux_musl=musl-gcc cargo clippy --locked --release --target aarch64-unknown-linux-musl -- -D warnings
CC_aarch64_unknown_linux_musl=musl-gcc cargo test --locked --release --target aarch64-unknown-linux-musl
CC_aarch64_unknown_linux_musl=musl-gcc cargo build --locked --release --target aarch64-unknown-linux-musl
```

### Offline Loopback Test Suite

On `x86_64-unknown-linux-gnu`, CI prebuilds the `release` test targets online and executes the full suite once offline inside an isolated loopback-only network namespace (`CARGO_INCREMENTAL=0` avoids recompilation inside the namespace):

```bash
cargo test --locked --release --no-run --target x86_64-unknown-linux-gnu
sudo unshare --net bash -c 'ip link set lo up; exec sudo -u "$1" env PATH="$2" RUSTUP_HOME="$3" CARGO_HOME="$4" CARGO_INCREMENTAL=0 cargo test --locked --release --offline --target x86_64-unknown-linux-gnu' bash "$(id -un)" "$PATH" "${RUSTUP_HOME:-$HOME/.rustup}" "${CARGO_HOME:-$HOME/.cargo}"
```

In rootless environments where `sudo unshare --net` is unavailable:

```bash
unshare --user --map-root-user --net bash -c 'ip link set lo up; env PATH="$PATH" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" CARGO_INCREMENTAL=0 cargo test --locked --release --offline --target x86_64-unknown-linux-gnu'
```

### Release Binary Build and Smoke Verification

```bash
cargo build --locked --release
target/release/cncli --version
target/release/cncli --help
```

### ELF Linkage Verification (Linux)

CI verifies ELF linkage in `.github/workflows/ci.yml` (`Smoke built artifact`) to guard against accidental static glibc builds and accidental dynamic dependencies in `musl` archives:

- **Dynamic `x86_64-unknown-linux-gnu`**: must contain `INTERP` and `(NEEDED) ... [libc.so.6]`, and must not embed `__evoke_link_warning_getaddrinfo`.
- **Static `x86_64-unknown-linux-musl` / `aarch64-unknown-linux-musl`**: must omit both `INTERP` and `(NEEDED)` entries.

```bash
BINARY="target/x86_64-unknown-linux-gnu/release/cncli"
prog_headers="$(readelf -lW "$BINARY")"
dyn_section="$(readelf -dW "$BINARY")"
grep -Eq '^[[:space:]]*INTERP([[:space:]]|$)' <<< "$prog_headers"
grep -Eq '\(NEEDED\).*\[libc\.so\.6\]' <<< "$dyn_section"
readelf -sW "$BINARY" | awk '/__evoke_link_warning_getaddrinfo/ { found = 1 } END { exit(found ? 1 : 0) }'

# For static musl targets (x86_64-unknown-linux-musl or aarch64-unknown-linux-musl):
BINARY="target/x86_64-unknown-linux-musl/release/cncli"
! readelf -lW "$BINARY" | grep -Eq '^[[:space:]]*INTERP([[:space:]]|$)'
! readelf -dW "$BINARY" | grep -Fq '(NEEDED)'
```

### Submodule Hygiene

The repository currently tracks zero Git submodules (`.gitmodules` is absent and `git ls-files --stage` contains zero mode-`160000` gitlinks). CI enforces consistency between `.gitmodules` and mode-`160000` index entries on every run.

## Static Linters (Shell & Workflows)

CI runs a parallel `lint` job pinning:

- **ShellCheck**: `v0.12.0`
- **actionlint**: `v1.7.12` (run with `shellcheck` on `PATH` so embedded workflow `run:` scripts are checked)

```bash
shellcheck .githooks/* scripts/*.sh
actionlint .github/workflows/ci.yml
```

## Git Hooks & Local Verification (`scripts/verify-local.sh`)

Activate the tracked repository hooks once per clone using native Git configuration:

```bash
git config core.hooksPath .githooks
```

`.githooks/pre-commit` runs `scripts/verify-local.sh --staged` under `set -Eeuo pipefail` and blocks commits with formatting, lint, manifest/git-pin, advisory/license, lockfile, line-ending, missing-newline, merge-marker, or shebang/permission defects. Both `.githooks/pre-commit` and `scripts/verify-local.sh` fail closed when any required tool (`git`, `cargo`, `rustc`, `jq`, `shellcheck`, `actionlint`, `rustfmt`, `clippy`, `cargo-deny`) is missing.

- **Pre-commit / staged lint gate**: `scripts/verify-local.sh --staged`
- **Full CI parity gate**: `scripts/verify-local.sh --ci` (adds `cargo test --locked --release` and offline loopback-isolated tests)

### Cargo Aliases

`.cargo/config.toml` defines aliases matching `.github/workflows/ci.yml` alongside the target-scoped static CRT sections:

| Alias | Underlying Command |
| --- | --- |
| `cargo fmt-check` | `cargo fmt --all -- --check` |
| `cargo check-locked` | `cargo check --locked` |
| `cargo lint` | `cargo clippy --locked --release --all-targets -- -D warnings` |
| `cargo deny-check` | `cargo deny --locked check advisories licenses sources bans` |
| `cargo test-release` | `cargo test --locked --release` |
| `cargo test-offline` | `cargo test --locked --offline` |

### Repository Hygiene & Lint Guardrails

- **Line endings & binaries**: `.gitattributes` enforces `* text=auto eol=lf` for all text files and `binary` (`-text`) for `*.png` and `*.gz` fixtures. Every tracked text file must end with a single LF (`\n`) and contain zero CR (`\r`) bytes.
- **Executable scripts**: Every tracked `100755` file must start with a valid `#!` interpreter shebang, and every tracked script with a `#!` interpreter shebang must carry mode `100755`.
- All linters run in strict mode and fail CI on any non-zero exit code; Clippy runs with `--all-targets -- -D warnings` across every build target.
- Never bypass hooks with `--no-verify` or add `# shellcheck disable=...` directives or `#[allow(...)]` attributes to suppress warnings — fix root causes instead.
- Pin third-party GitHub Actions by full 40-character commit SHA and verify SHA-256 digests for downloaded archives in workflows.
- Preserve existing external configuration variable names in `scripts/cncli-leaderlog.sh` (such as `saveToPostgres` and `useScriptLogging`) for compatibility with deployed `/etc/cncli/leaderlog.env` files.

## Binary `--version` and Git Reference Parity

`src/main.rs` formats `cncli --version` via `built_info::version()` as:

```text
cncli v<PKG_VERSION> <<GIT_COMMIT_HASH_SHORT>> (<TARGET>)
```

- `build.rs` watches existing `.git` reference files (`HEAD`, `packed-refs`, `logs/HEAD`, and symbolic `HEAD` ref paths across standard `.git` directories and git worktrees) so incremental rebuilds update `<GIT_COMMIT_HASH_SHORT>` whenever `HEAD` moves, while skipping missing paths for tarball and packed-ref builds.
- Verify the built binary reports the exact `Cargo.toml` version, target triple, and current `HEAD` commit prefix:

```bash
TARGET=x86_64-unknown-linux-gnu
PROJECT_VERSION="$(cargo metadata --locked --no-deps --format-version 1 | jq -er '.packages[] | select(.name == "cncli") | .version')"
HEAD_SHA="$(git rev-parse HEAD | tr '[:upper:]' '[:lower:]')"
ACTUAL="$(target/release/cncli --version)"
EXPECTED_PREFIX="cncli v${PROJECT_VERSION} <"
EXPECTED_SUFFIX="> (${TARGET})"
[[ "$ACTUAL" == "${EXPECTED_PREFIX}"*"${EXPECTED_SUFFIX}" ]]
SHORT_SHA="${ACTUAL#"$EXPECTED_PREFIX"}"
SHORT_SHA="${SHORT_SHA%"$EXPECTED_SUFFIX"}"
[[ "$SHORT_SHA" =~ ^[0-9a-f]{7,40}$ && "$HEAD_SHA" == "${SHORT_SHA}"* ]]
```

## CI Triggers, Concurrency & Tag Gating

- **Workflow triggers & checks**: `.github/workflows/ci.yml` triggers on `pull_request`, `push` to `develop` and `v*` tags, and a daily `schedule` (`0 6 * * *`), reporting `Lint`, `Security`, plus five distinct build matrix checks: `Build (x86_64-unknown-linux-gnu)`, `Build (x86_64-unknown-linux-musl)`, `Build (aarch64-unknown-linux-musl)`, `Build (aarch64-apple-darwin)`, and `Build (x86_64-pc-windows-msvc)`. Scheduled daily runs skip `Lint` and `Build` and run `Security` (`cargo-deny 0.22.3` + `jq -e` manifest checks) to catch newly disclosed RustSec advisories and expired waivers, while `.github/dependabot.yml` opens weekly `cargo` and `github-actions` update pull requests.
- **Concurrency & release safety**: Superseded `pull_request` runs cancel in progress, while `develop`, `schedule`, and `refs/tags/v*` runs never cancel mid-flight. Archive packaging, artifact uploads, build provenance attestation, and GitHub release publishing (`needs: [lint, build, security]`) run only on `refs/tags/v*`.
- **Least-privilege permissions**: Keep default workflow `permissions` set to `contents: read`, with write/OIDC/attestation permissions scoped strictly to the tag-gated `release` job. Do not introduce `pull_request_target`.

## Release Archive Contents

Every release archive (`.tar.gz` on Linux/macOS targets, `.zip` on `x86_64-pc-windows-msvc`) bundles and verifies:

- `cncli` (`0755` in `.tar.gz`) or `cncli.exe` (in `.zip`) at the archive root
- `LICENSE` (`0644` in `.tar.gz`, LF-normalized) at the archive root
- `scripts/` (`0755` directory in `.tar.gz`) containing every Git-tracked operator helper script `scripts/cncli-*.sh` (`0755` in `.tar.gz`, LF-normalized, excluding repo-only developer scripts such as `scripts/verify-local.sh`)

Both `Package` and `Verify complete artifact set and checksums` fail closed on missing/extra files, CR/CRLF bytes, content mismatches, symlinks/hardlinks, duplicate or unsafe paths, AppleDouble `._*` entries, or unexpected tar permissions.

## Release Tag and Pre-Release Parity

- Every `v*` release tag (`refs/tags/v*`) **must** match `[package].version` in `Cargo.toml` exactly: `GITHUB_REF_NAME == "v${version}"`.
  - Stable example: tag `v6.8.3` requires `version = "6.8.3"`, producing `cncli-6.8.3-<label>-<target>.(tar.gz|zip)` to match `INSTALL.md` download URLs (`releases/download/v${version}/cncli-${version}-...`).
  - Pre-release example: tag `v6.9.0-alpha.1` requires `version = "6.9.0-alpha.1"`, producing `cncli-6.9.0-alpha.1-<label>-<target>.(tar.gz|zip)`.
- CI enforces tag/version parity in `Smoke built artifact`, `Package`, and `Verify complete artifact set and checksums` before creating archives, generating provenance attestations, or publishing releases.
- Any `vX.Y.Z-<prerelease>` tag (`contains(github.ref_name, '-')`) is automatically marked as a GitHub pre-release.

Before pushing or tagging a release `TAG=vX.Y.Z` (or `vX.Y.Z-<prerelease>`), verify parity locally:

```bash
TAG=v6.8.3
EXPECTED="v$(cargo metadata --locked --no-deps --format-version 1 | jq -er '.packages[] | select(.name == "cncli") | .version')"
test "$TAG" = "$EXPECTED"
```

## Release Gate, Ancestry & Provenance Checks

- **GitHub `release` environment**: `jobs.release` runs only on `refs/tags/v*` under `environment: release`, holding `contents: write`, `id-token: write`, and `attestations: write` behind repository maintainer approval and `v*` tag deployment rules.
- **`develop` ancestry check**: `jobs.release` checks out with `fetch-depth: 0` and requires `git merge-base --is-ancestor HEAD refs/remotes/origin/develop` before signing or publishing.
- **12 verified release assets**: 5 target archives (`x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `aarch64-apple-darwin`, `x86_64-pc-windows-msvc`), 5 archive `.sha256` sidecars, `cncli-provenance.jsonl`, and `cncli-provenance.jsonl.sha256`.
- **Pre-publish attestation verification (`gh >= 2.68.0`)**: CI verifies all 5 archives against `dist/cncli-provenance.jsonl` with `--signer-workflow cardano-community/cncli/.github/workflows/ci.yml`, `--source-ref "${GITHUB_REF}"`, and `--deny-self-hosted-runners` (do not combine `--signer-workflow` with `--cert-identity`).

```bash
git fetch origin --prune --tags
git merge-base --is-ancestor HEAD refs/remotes/origin/develop

# Verify all 5 release archives against a staged provenance bundle:
version='6.8.3'
for archive in \
  "dist/cncli-${version}-ubuntu22-x86_64-unknown-linux-gnu.tar.gz" \
  "dist/cncli-${version}-ubuntu22-x86_64-unknown-linux-musl.tar.gz" \
  "dist/cncli-${version}-ubuntu24-aarch64-unknown-linux-musl.tar.gz" \
  "dist/cncli-${version}-macos-aarch64-apple-darwin.tar.gz" \
  "dist/cncli-${version}-windows-x86_64-pc-windows-msvc.zip"; do
  gh attestation verify "$archive" \
    --repo cardano-community/cncli \
    --bundle dist/cncli-provenance.jsonl \
    --signer-workflow cardano-community/cncli/.github/workflows/ci.yml \
    --source-ref "refs/tags/v${version}" \
    --deny-self-hosted-runners
done
```

## Leaderlog CLI Schedule Verifier

`tests/leaderlog_verifier.rs` (`--test leaderlog_verifier`, `harness = false`) verifies `cncli leaderlog` schedules, JSON output contracts, SQLite persistence, and Blake2b-256 slot hashes against the committed node-oracle fixtures in `tests/data/leaderlog/node-schedules.json`.

### Standalone CLI Replay (No Haskell or C Toolchain Required)

```bash
cargo build --locked --release

# Replay all 25 committed fixtures (116 CLI runs, including 432,000-slot epochs)
cargo test --locked --release --target-dir target/verifier --test leaderlog_verifier -- \
  --verify-cli --cncli target/release/cncli

# Replay the 107 sub-epoch CLI runs (slotCount <= 3600)
cargo test --locked --release --target-dir target/verifier --test leaderlog_verifier -- \
  --verify-cli --max-slots 3600 --cncli target/release/cncli

# Add --benchmark for 1 warmup + 5 timed runs of each 432,000-slot fixture
cargo test --locked --release --target-dir target/verifier --test leaderlog_verifier -- \
  --verify-cli --benchmark --cncli target/release/cncli
```

### Full C-Corpus & Haskell-Oracle Verification (`--check` / `--refresh`)

When updating or re-verifying committed fixtures against a pinned `cardano-ledger` checkout and `jormanager-leaderlog-oracle`:

```bash
cabal build --project-file=tests/reference/leaderlog/cabal.project exe:jormanager-leaderlog-oracle
ORACLE=$(cabal list-bin --project-file=tests/reference/leaderlog/cabal.project exe:jormanager-leaderlog-oracle)

cargo test --locked --release --target-dir target/verifier --test leaderlog_verifier -- \
  --check --ledger-source /path/to/pinned/cardano-ledger --oracle "$ORACLE" \
  --cncli target/release/cncli
```

Replace `--check` (and omit `--cncli`) with `--refresh` to regenerate `tests/data/leaderlog/*` from the pinned oracle.
