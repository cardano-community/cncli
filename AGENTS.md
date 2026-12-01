# AGENTS.md

## Rust Toolchain Policy

- `rust-toolchain.toml` is the single source of truth for the pinned `MAJOR.MINOR.PATCH` stable Rust compiler (`1.100.1`) and required components (`rustfmt`, `clippy`).
- `Cargo.toml` `package.rust-version` must match `toolchain.channel` in `rust-toolchain.toml` (`1.100.1`).
- Do not switch `rust-toolchain.toml` to floating channels (`stable`, `nightly`, or `MAJOR.MINOR`) or hardcode `cargo +<version>` overrides in documentation or scripts. Let `rustup` resolve the compiler from `rust-toolchain.toml`.
- `.github/workflows/ci.yml` parses `toolchain.channel` directly from `rust-toolchain.toml` and verifies the active host compiler, `Cargo.toml` `rust_version`, and `cross` container compiler.

## Verifying the Active Toolchain

Before building or running checks, confirm that `rustup` resolves the pinned compiler without a `RUSTUP_TOOLCHAIN` environment override and that `Cargo.toml` matches `rust-toolchain.toml`:

```bash
(unset RUSTUP_TOOLCHAIN && rustc -V)
# Expected prefix: rustc 1.100.1 
```

```bash
python3 -c '
import json, subprocess
m = json.loads(subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]))
p = next(p for p in m["packages"] if p["name"] == "cncli")
assert p["rust_version"] == "1.100.1", p.get("rust_version")
print("rust_version:", p["rust_version"])
'
```

When verifying the `x86_64-unknown-linux-musl` `cross` container compiler, pass `-vV` via `cross rustc` (because `cross 0.2.5` intercepts bare `-V` and `--version` flags on the host). Note that `cross 0.2.5` runs `rustup toolchain add` on the host first and prints an indented status banner (`  1.100.1-... unchanged - rustc ...`) to stdout before the container's `rustc -vV` block, so automated checks must inspect the unindented `rustc 1.100.1 ` and `release: 1.100.1` lines rather than assuming `rustc` appears on line 1 of stdout:

```bash
(unset RUSTUP_TOOLCHAIN && cross rustc --locked --release --lib --target x86_64-unknown-linux-musl -- -vV)
```

## Locked Local Verification Commands (CI Parity)

Run the locked checks matching `.github/workflows/ci.yml` (`.cargo/config.toml` sets the default Linux target `x86_64-unknown-linux-gnu`):

```bash
cargo check --locked
cargo fmt --all -- --check
cargo clippy --locked --release --target x86_64-unknown-linux-gnu -- -D warnings
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --release --target x86_64-unknown-linux-gnu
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
