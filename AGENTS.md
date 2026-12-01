# AGENTS.md

## Rust Toolchain Policy

- `rust-toolchain.toml` is the single source of truth for the pinned `MAJOR.MINOR.PATCH` stable Rust compiler (`1.100.1`) and required components (`rustfmt`, `clippy`).
- `Cargo.toml` `package.rust-version` must match `toolchain.channel` in `rust-toolchain.toml` (`1.100.1`).
- Do not switch `rust-toolchain.toml` to floating channels (`stable`, `nightly`, or `MAJOR.MINOR`) or hardcode `cargo +<version>` overrides in documentation or scripts. Let `rustup` resolve the compiler from `rust-toolchain.toml`.
- `.github/workflows/ci.yml` parses `toolchain.channel` directly from `rust-toolchain.toml` and verifies the active host compiler, `Cargo.toml` `rust_version`, and `cross` container compiler.
- Keep `Cargo.lock` unchanged unless intentionally updating dependencies (`--locked` is enforced across CI).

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

When verifying the `x86_64-unknown-linux-musl` `cross` container compiler, pass `-vV` via `cross rustc` (because `cross 0.2.5` intercepts bare `-V` and `--version` flags on the host). Note that `cross 0.2.5` runs `rustup toolchain add` on the host first and prints an indented status banner (`  1.100.1-... unchanged - rustc ...`) to stdout before the container's `rustc -vV` block, so automated checks must inspect the unindented `rustc 1.100.1 ` and `release: 1.100.1` lines rather than assuming `rustc` appears on line 1 of stdout:

```bash
(unset RUSTUP_TOOLCHAIN && cross rustc --locked --release --lib --target x86_64-unknown-linux-musl -- -vV)
```

## Build & Target Notes

- `.cargo/config.toml` sets `target = "x86_64-unknown-linux-gnu"` by default and enables `+crt-static`.
  - On `x86_64-unknown-linux-gnu`, `cargo build --locked --release` emits the binary at `target/x86_64-unknown-linux-gnu/release/cncli`.
  - On macOS (`aarch64-apple-darwin`) or Windows (`x86_64-pc-windows-msvc`), pass `--target <host-triple>` explicitly to `cargo` commands so Cargo targets the native host platform.

## Locked Local Verification Commands (CI Parity)

Run the locked checks matching `.github/workflows/ci.yml`:

```bash
cargo check --locked
cargo fmt --all -- --check
cargo clippy --locked --release --target x86_64-unknown-linux-gnu -- -D warnings
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --release --all-targets -- -D warnings
cargo test --locked --release --target x86_64-unknown-linux-gnu
```

Note: Full-epoch 432,000-slot VRF and `dashu-int` schedule tests in `--lib` are CPU-intensive in unoptimized debug builds; compile and run full suites with `--release`, or target fast integration suites directly during iteration:

```bash
cargo test --locked --test cli_outcomes --test sign_verify
cargo test --locked --test leaderlog_postgres_script
cargo test --locked --test leaderlog_verifier
cargo test --locked --release --test leaderlog_node_parity
```

When Linux network namespaces are available, CI also runs the offline loopback test suite:

```bash
cargo fetch --locked
sudo unshare --net bash -c 'ip link set lo up; exec sudo -u "$1" env PATH="$2" RUSTUP_HOME="$3" CARGO_HOME="$4" cargo test --locked --offline' bash "$(id -un)" "$PATH" "$HOME/.rustup" "$HOME/.cargo"
```

Release binary build and smoke verification:

```bash
cargo build --locked --release --target x86_64-unknown-linux-gnu
target/x86_64-unknown-linux-gnu/release/cncli --version
target/x86_64-unknown-linux-gnu/release/cncli --help
```

## Leaderlog CLI Schedule Verifier

`tests/leaderlog_verifier.rs` (`--test leaderlog_verifier`, `harness = false`) verifies `cncli leaderlog` schedules, JSON output contracts, SQLite persistence, and Blake2b-256 slot hashes against the committed node-oracle fixtures in `tests/data/leaderlog/node-schedules.json`.

### Standalone CLI Replay (No Haskell or C Toolchain Required)

```bash
cargo build --locked --release

# Replay all 25 committed fixtures (116 CLI runs, including 432,000-slot epochs)
cargo test --locked --release --test leaderlog_verifier -- \
  --verify-cli --cncli target/x86_64-unknown-linux-gnu/release/cncli

# Replay the 107 sub-epoch CLI runs (slotCount <= 3600)
cargo test --locked --release --test leaderlog_verifier -- \
  --verify-cli --max-slots 3600 --cncli target/x86_64-unknown-linux-gnu/release/cncli

# Add --benchmark for 1 warmup + 5 timed runs of each 432,000-slot fixture
cargo test --locked --release --test leaderlog_verifier -- \
  --verify-cli --benchmark --cncli target/x86_64-unknown-linux-gnu/release/cncli
```

### Full C-Corpus & Haskell-Oracle Verification (`--check` / `--refresh`)

When updating or re-verifying committed fixtures against a pinned `cardano-ledger` checkout and `jormanager-leaderlog-oracle`:

```bash
cabal build --project-file=tests/reference/leaderlog/cabal.project exe:jormanager-leaderlog-oracle
ORACLE=$(cabal list-bin --project-file=tests/reference/leaderlog/cabal.project exe:jormanager-leaderlog-oracle)

cargo test --locked --release --test leaderlog_verifier -- \
  --check --ledger-source /path/to/pinned/cardano-ledger --oracle "$ORACLE" \
  --cncli target/x86_64-unknown-linux-gnu/release/cncli
```

Replace `--check` (and omit `--cncli`) with `--refresh` to regenerate `tests/data/leaderlog/*` from the pinned oracle.
