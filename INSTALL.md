# Install & Automate CNCLI

## Installation

You can install CNCLI using either the release binaries or compiling the Rust code. Both installation examples hereby illustrated are instructions for an Ubuntu Linux server and use standard system paths from the Linux [File System Hierarchy Standard](https://en.wikipedia.org/wiki/Filesystem_Hierarchy_Standard).

### Install the binary release

Choose an explicit reviewed release version and matching Linux archive (`cncli-${version}-${label}-${target}.tar.gz`) from [releases](https://github.com/cardano-community/cncli/releases): `label=ubuntu22` with `target=x86_64-unknown-linux-gnu` or static `target=x86_64-unknown-linux-musl`, or `label=ubuntu24` with static `target=aarch64-unknown-linux-musl` (macOS `macos` / `aarch64-apple-darwin` `.tar.gz` and Windows `windows` / `x86_64-pc-windows-msvc` `.zip` archives are also published). Static `musl` archives run across Linux distributions—including NixOS and Alpine—without glibc version dependencies or dynamic loader patching. Do not extract a download directly into `/usr/local/bin`. Install GitHub CLI `gh >= 2.68.0` so `--bundle` verifies the downloaded provenance bundle locally without API authentication checks (authenticate `gh` if omitting `--bundle` for live API repository-rename checks). Do not combine `--signer-workflow` with `--cert-identity`, as `gh attestation verify` treats those flags as mutually exclusive.

```bash
set -euo pipefail
version='REPLACE_WITH_RELEASE_VERSION' # without the leading v
label=ubuntu22 # ubuntu22 for x86_64-unknown-linux-{gnu,musl}; ubuntu24 for aarch64-unknown-linux-musl
target=x86_64-unknown-linux-gnu
archive="cncli-${version}-${label}-${target}.tar.gz"
stage=$(mktemp -d)
cd "$stage"
curl --fail --location --remote-name "https://github.com/cardano-community/cncli/releases/download/v${version}/${archive}"
curl --fail --location --remote-name "https://github.com/cardano-community/cncli/releases/download/v${version}/${archive}.sha256"
curl --fail --location --remote-name "https://github.com/cardano-community/cncli/releases/download/v${version}/cncli-provenance.jsonl"
curl --fail --location --remote-name "https://github.com/cardano-community/cncli/releases/download/v${version}/cncli-provenance.jsonl.sha256"
sha256sum --check "${archive}.sha256"
sha256sum --check cncli-provenance.jsonl.sha256
gh attestation verify "$archive" \
  --repo cardano-community/cncli \
  --bundle cncli-provenance.jsonl \
  --signer-workflow cardano-community/cncli/.github/workflows/ci.yml \
  --source-ref "refs/tags/v${version}" \
  --deny-self-hosted-runners
mkdir unpacked
tar xzf "$archive" -C unpacked
test -s ./unpacked/LICENSE
test -x ./unpacked/scripts/cncli-leaderlog.sh
test -x ./unpacked/scripts/cncli-sendslots.sh
for helper in ./unpacked/scripts/*.sh; do
  test -f "$helper" && test -x "$helper"
  bash -n "$helper"
done
./unpacked/cncli --version
./unpacked/cncli --help
```

Before replacement, preserve the previous binary, any installed helper scripts, and a backend-consistent database backup. Stop the services during backup/replacement: for SQLite, use its backup API or copy all database state only after every writer has stopped; for redb, stop all users before copying. Never copy/unlock a live redb file. Review storage/nonce changes and rehearse backup/restore on disposable data first. Read the [storage schema upgrade notes](#storage-schema-upgrades) before opening an existing SQLite or redb database.

```bash
sudo systemctl stop cncli-leaderlog.timer cncli-leaderlog.service cncli-sync.service cncli-sendtip.service
# Perform and verify the backend-consistent backup here, while all writers are stopped.
if test -e /usr/local/bin/cncli; then
  sudo cp -p /usr/local/bin/cncli "/usr/local/bin/cncli.previous.${version}"
fi
sudo install -o root -g root -m 0755 ./unpacked/cncli /usr/local/bin/cncli.new
sudo mv /usr/local/bin/cncli.new /usr/local/bin/cncli
for helper in ./unpacked/scripts/*.sh; do
  helper_name=$(basename "$helper")
  if test -e "/usr/local/bin/${helper_name}"; then
    sudo cp -p "/usr/local/bin/${helper_name}" "/usr/local/bin/${helper_name}.previous.${version}"
    sudo install -o root -g root -m 0755 "$helper" "/usr/local/bin/${helper_name}.new"
    sudo mv "/usr/local/bin/${helper_name}.new" "/usr/local/bin/${helper_name}"
  fi
done
sudo systemctl start cncli-sync.service cncli-sendtip.service
```

After the initial migration completes and sync catches up, require a successful `cncli status` with your database/genesis arguments before running `sudo systemctl start cncli-leaderlog.timer`.

For a first install, create the units below before starting them; omit the stop step if they do not exist. Opening the database can automatically migrate it; restoring a backup is a separate operator action. A verified attestation identifies build provenance, not source correctness or bit-reproducibility. Releases published under the `release` deployment environment record `internalParameters.github.environment` (`release`), Fulcio OID `1.3.6.1.4.1.57264.1.23` (`release`), and OIDC `sub` claim `repo:cardano-community/cncli:environment:release`. Older releases without attestations or bundled `LICENSE` and `scripts/` do not satisfy this staged verification procedure, and pre-environment-gate releases such as the [`v6.8.3` bundle](https://github.com/cardano-community/cncli/releases/download/v6.8.3/cncli-provenance.jsonl) omit `cncli-provenance.jsonl.sha256` and environment OIDs.

### Storage schema upgrades

Opening a SQLite database at schema version 0–6 atomically upgrades it to version 7 in a single transaction: ensuring the three active `chain` indexes exist (`idx_chain_hash` on `chain(hash)`, `idx_chain_orphaned_slot_number` on `chain(orphaned, slot_number)`, and `idx_chain_active_intersect` on `chain(orphaned, block_number, slot_number, hash)`) and dropping redundant legacy indexes (`idx_chain_slot_number`, `idx_chain_orphaned`, `idx_chain_block_number`, `idx_chain_node_vkey`, `idx_chain_pool_id`, and `idx_chain_orphaned_block_number`) along with operator `_681` workaround indexes (`idx_chain_orphaned_slot_number_681` and `idx_chain_orphaned_block_number_681`). Opening a redb database at schema version 0–1 atomically upgrades it to version 2 in a single write transaction, backfilling `chain_active_block_index` (`block_number` -> `(slot_number, hash)`) for active blocks while logging progress. These indexes answer chain-sync intersection and active-chain lookups without scanning historical slots or decoding `ChainRecord` entries, and without changing chain rows, nonces, saved slot schedules, orphan filtering, or the 120-second freshness limit. Dropping redundant SQLite B-trees places freed pages onto SQLite's internal freelist for automatic reuse by future block writes without running `VACUUM` (the database file size does not shrink on disk unless `VACUUM` is run manually).

Run the initial upgrade with one cncli process while other database consumers are stopped. Index creation, cleanup, or backfill on large databases may take several minutes and needs additional free disk/WAL space. A lock, disk, integrity, or migration failure propagates to the command; index creates/drops and the version marker roll back together, leaving the upgrade retryable. Reopening an already upgraded store skips migration writes.

Upgraded stores fail closed with `UnsupportedSchemaVersion` when opened by older cncli binaries (for example, binaries supporting up to SQLite schema version 6 reject SQLite schema version 7, and v6.8.3 and earlier also reject redb schema version 2). To downgrade to an older binary, restore the consistent pre-migration database backup first; do not manually lower the schema version marker.

### Compile from source

#### Prepare RUST environment

```bash
$ mkdir -p $HOME/.cargo/bin
```

```bash
$ chown -R $USER\: $HOME/.cargo
```

```bash
$ touch $HOME/.profile
```

```bash
$ chown $USER\: $HOME/.profile
```

#### Install rustup - proceed with default install (option 1)

```bash
$ curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

```bash
$ source $HOME/.cargo/env
```

The checked-out release's `rust-toolchain.toml` selects its pinned toolchain and components; let rustup install that toolchain when building. Do not substitute a floating stable/nightly or run an unreviewed toolchain update during deployment.

(Only if you want to build for a static `musl` target; use `aarch64-unknown-linux-musl` on ARM64 Linux hosts)
```bash
$ rustup target add x86_64-unknown-linux-musl
```

#### Install dependencies and build cncli

Adjust the ```<latest_tag_name>``` variable in the command to the latest tag available:

```bash
$ source $HOME/.cargo/env
```

```bash
$ sudo apt-get update -y && sudo apt-get install -y automake build-essential pkg-config libffi-dev libgmp-dev libssl-dev libtinfo-dev libsystemd-dev zlib1g-dev make g++ tmux git jq wget libncursesw5 libtool autoconf musl-tools musl-dev
```

```bash
$ git clone https://github.com/cardano-community/cncli
```

```bash
$ cd cncli
```

```bash
$ git checkout <latest_tag_name>
```

```bash
$ cargo build --locked --release --target x86_64-unknown-linux-gnu
```
or
```bash
$ cargo build --locked --release --target x86_64-unknown-linux-musl
```
or on ARM64 Linux with `musl-tools`:
```bash
$ CC_aarch64_unknown_linux_musl=musl-gcc cargo build --locked --release --target aarch64-unknown-linux-musl
```

```bash
$ target/x86_64-unknown-linux-gnu/release/cncli --version
```

Also run the staged binary's `--help` and required tests before using the same stop/backup/root-owned atomic replacement sequence above. A locally built artifact does not acquire release provenance just by being built.

### Checking that cncli is properly installed

Run the following command to check if cncli is correctly installed and available in your system ```PATH``` variable:

```bash
$ command -v cncli
```

It should return ```/usr/local/bin/cncli```.

### Updating cncli from earlier versions

Adjust the ```<latest_tag_name>``` variable in the command to the latest tag available:

Use the checked-out release's pinned toolchain, not a floating `rustup update`.

```bash
$ cd cncli
```

```bash
$ git fetch --all --prune
```

```bash
$ git checkout <latest_tag_name>
```

```bash
$ cargo build --locked --release --target x86_64-unknown-linux-gnu
```
or
```bash
$ cargo build --locked --release --target x86_64-unknown-linux-musl
```
or on ARM64 Linux with `musl-tools`:
```bash
$ CC_aarch64_unknown_linux_musl=musl-gcc cargo build --locked --release --target aarch64-unknown-linux-musl
```

```bash
$ target/x86_64-unknown-linux-gnu/release/cncli --version
```

Run staged `--help`, preserve the previous binary and a backend-consistent backup, then use the operator-controlled stop/atomic replacement/restart sequence above. Never overwrite the running executable with `cargo install --force`.

## Automation

Use three dedicated system identities, not root. The examples assume TCP node port 3000, root-owned executables under `/usr/local/bin`, and an operator-provided node socket outside protected homes (for example `/run/cardano-node/node.socket`).

SQLite is the concurrent sync + leaderlog default. Leaderlog needs database **write** access: it opens read/write stores and saves slot assignments. Redb is supported for serialized/offline operations, not shared live writers; schedule it with sync stopped and a backend-consistent disposable copy, never forced unlocking or copying a live file.

### Accounts and directories

Run these deployment commands only on your intended deployment host after review; verification uses a disposable environment. They do not move existing keys or databases.

```bash
sudo groupadd --system cncli-db
sudo groupadd --system cncli-pooltool
sudo useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin cncli-sync
sudo useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin cncli-sendtip
sudo useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin cncli-leaderlog
sudo usermod -a -G cncli-db cncli-sync
sudo usermod -a -G cncli-pooltool cncli-sendtip
sudo usermod -a -G cncli-db,cncli-pooltool cncli-leaderlog
sudo install -d -o cncli-sync -g cncli-db -m 2770 /var/lib/cncli
sudo install -d -o root -g root -m 0755 /etc/cncli
sudo install -d -o cncli-leaderlog -g cncli-leaderlog -m 0700 /var/lib/cncli-leaderlog /var/log/cncli-leaderlog
sudo apt-get install -y jq
unset scripts_dir
if test -d ./unpacked/scripts; then
  scripts_dir=./unpacked/scripts
elif test -d scripts; then
  scripts_dir=scripts
fi
sudo install -o root -g root -m 0755 \
  "${scripts_dir:?Run from the staged release directory (./unpacked/scripts) or source checkout (scripts)}/cncli-leaderlog.sh" \
  "${scripts_dir}/cncli-sendslots.sh" \
  /usr/local/bin/
```

Install your operator-owned inputs (substitute real source paths; do not place credentials on the command line). Executables, including `cardano-node` and `cardano-cli`, remain root:root 0755. Existing database files and SQLite sidecars must be cncli-sync:cncli-db and 0660, changed only while writers are stopped.

```bash
# Only after stopping every database writer; applies to an existing default database:
sudo find /var/lib/cncli -maxdepth 1 -type f -name 'cncli.db*' -exec chown cncli-sync:cncli-db '{}' + -exec chmod 0660 '{}' +
```

```bash
sudo install -o root -g cncli-pooltool -m 0640 /operator/source/pooltool.json /etc/cncli/pooltool.json
sudo install -o root -g cncli-leaderlog -m 0640 /operator/source/vrf.skey /etc/cncli/vrf.skey
sudo install -o root -g cncli-leaderlog -m 0640 /operator/source/leaderlog.env /etc/cncli/leaderlog.env
sudo install -o root -g root -m 0644 /operator/source/mainnet-byron-genesis.json /etc/cncli/mainnet-byron-genesis.json
sudo install -o root -g root -m 0644 /operator/source/mainnet-shelley-genesis.json /etc/cncli/mainnet-shelley-genesis.json
```

### PoolTool and helper configuration

`/etc/cncli/pooltool.json` contains your own API key and nonempty pool list. Blank API keys/pool IDs and empty pools are rejected before reporting/sending. Replace the placeholders; never commit the real file:

```json
{
  "api_key": "YOUR_POOLTOOL_API_KEY",
  "pools": [
    {
      "name": "YOUR_POOL_NAME",
      "pool_id": "YOUR_POOL_ID",
      "host": "127.0.0.1",
      "port": 3000
    }
  ]
}
```

Example `/etc/cncli/leaderlog.env` (systemd environment syntax, no `export`). Set `hexStakePool` to your actual pool ID. Supply the actual socket path and group; grant only socket access, not membership in a blanket Cardano home/key-directory group:

```text
CARDANO_NODE_SOCKET_PATH=/run/cardano-node/node.socket
hexStakePool=REPLACE_WITH_YOUR_POOL_ID
timezone=Etc/UTC
consensusMode=cpraos
jsonPoolTool=/etc/cncli/pooltool.json
slotsCsvFile=/var/lib/cncli-leaderlog/slots.csv
vrfSigningKeyFile=/etc/cncli/vrf.skey
shelleyGenesisFile=/etc/cncli/mainnet-shelley-genesis.json
byronGenesisFile=/etc/cncli/mainnet-byron-genesis.json
dbCnCli=/var/lib/cncli/cncli.db
binCardanoCli=/usr/local/bin/cardano-cli
binCnCli=/usr/local/bin/cncli
LOG_DIR=/var/log/cncli-leaderlog
```

### Systemd services

Copy each example into its named `/etc/systemd/system/` file. Replace `OPERATOR_SOCKET_GROUP` in leaderlog's unit with the node socket's actual access group (it must already exist). Configure the node to create a socket accessible to that group outside protected homes.

`cncli-sync.service`:

```ini
[Unit]
Description=CNCLI Sync
After=network-online.target

[Service]
Type=simple
User=cncli-sync
Group=cncli-sync
SupplementaryGroups=cncli-db
UMask=0007
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ProtectHome=yes
CapabilityBoundingSet=
RestrictSUIDSGID=yes
ReadWritePaths=/var/lib/cncli
InaccessiblePaths=-/etc/cncli/vrf.skey -/etc/cncli/pooltool.json
Restart=on-failure
RestartSec=5
LimitNOFILE=131072
ExecStart=/usr/local/bin/cncli sync --host 127.0.0.1 --port 3000 --db /var/lib/cncli/cncli.db
KillSignal=SIGINT
StandardOutput=journal
StandardError=journal
SyslogIdentifier=cncli-sync

[Install]
WantedBy=multi-user.target
```

`cncli-sendtip.service`:

```ini
[Unit]
Description=CNCLI Sendtip
After=network-online.target

[Service]
Type=simple
User=cncli-sendtip
Group=cncli-sendtip
SupplementaryGroups=cncli-pooltool
UMask=0007
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ProtectHome=yes
CapabilityBoundingSet=
RestrictSUIDSGID=yes
InaccessiblePaths=-/etc/cncli/vrf.skey
Restart=on-failure
RestartSec=5
LimitNOFILE=131072
ExecStart=/usr/local/bin/cncli sendtip --cardano-node /usr/local/bin/cardano-node --config /etc/cncli/pooltool.json
KillSignal=SIGINT
StandardOutput=journal
StandardError=journal
SyslogIdentifier=cncli-sendtip

[Install]
WantedBy=multi-user.target
```

`cncli-leaderlog.service`:

```ini
[Unit]
Description=CNCLI Leaderlog

[Service]
Type=oneshot
User=cncli-leaderlog
Group=cncli-leaderlog
SupplementaryGroups=cncli-db cncli-pooltool OPERATOR_SOCKET_GROUP
UMask=0007
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ProtectHome=yes
CapabilityBoundingSet=
RestrictSUIDSGID=yes
ReadWritePaths=/var/lib/cncli /var/lib/cncli-leaderlog /var/log/cncli-leaderlog
EnvironmentFile=/etc/cncli/leaderlog.env
ExecStart=/usr/local/bin/cncli-leaderlog.sh

[Install]
WantedBy=multi-user.target
```

`cncli-leaderlog.timer` (preserves the twice-daily schedule):

```ini
[Unit]
Description=CNCLI Leaderlog

[Timer]
OnCalendar=*-*-* 09,21:50:00 UTC
Unit=cncli-leaderlog.service

[Install]
WantedBy=timers.target
```

On a new installation, install the units and run `sudo systemctl daemon-reload`, then start only `cncli-sync.service`. Once it creates `/var/lib/cncli/cncli.db`, stop it and apply the ownership/permission command above before enabling the leaderlog timer. SQLite can create the database as 0640 despite `UMask=0007`; the umask alone does not grant group write.

```bash
sudo systemd-analyze verify /etc/systemd/system/cncli-{sync,sendtip,leaderlog}.service /etc/systemd/system/cncli-leaderlog.timer
sudo systemctl daemon-reload
sudo systemctl enable --now cncli-sync.service cncli-sendtip.service cncli-leaderlog.timer
```

Validate isolation in a disposable systemd environment before deployment: sync/sendtip cannot read the VRF key, sync cannot read PoolTool configuration, none can write `/usr/local/bin`, and leaderlog can read its key and write slot assignments/outputs. These templates are not a claim that isolation has already been verified on your host.


### PostgreSQL
If you would like to store your leaderlog to Postgres you can do so by creating the following table and setting your connection details in `cncli-leaderlog.sh`. You can store slots with or without assigned slot time. For security reasons it's recommended to store the leaderlog without the assigned slot time (`saveToPostgres=secure`).

```
create table leaderlog (
    id bigserial primary key,
    epoch smallint not null,
    nr smallint not null,
    slot bigint default null unique,
    scheduled_at timestamp with time zone default null,
    created_at timestamp not null default now()
);
```

### Helper scripts

The primary helper retains environment-overridable variable names shown above, plus optional `leaderPromFile`, `mailLeaderLogTo`, PostgreSQL variables and binary overrides. Empty `jsonPoolTool`/`slotsCsvFile` disables that optional output. Flags are `--current`, `--next`, `--test`, `--force-email`, `--csv PATH`, and `--postgres`; missing CSV paths and command failures exit nonzero. Keep the timer rather than running duplicate root cron jobs.

For manual use, load your reviewed environment and run as the dedicated leaderlog account; do not run as root. The primary helper preserves timeout/locking and replaces CSV only after successful leaderlog/JSON extraction.

`cncli-sendslots.sh` accepts `CNCLI_BIN`, `CNCLI_DB`, `CNCLI_BYRON_GENESIS`, `CNCLI_SHELLEY_GENESIS`, `CNCLI_POOLTOOL_CONFIG`, `CNCLI_LOG_DIR`, `CNCLI_LOCK_FILE`, and `JQ_BIN`. Defaults match the paths above, with log directory `/var/log/cncli-leaderlog`, lock `$CNCLI_LOG_DIR/sendslots.lock` and jq `jq`. Data/config/log/lock paths must be absolute. It checks a successful database status before sending and checks sendslots' exit status, not text content. Failed sends retain `sendslots.failed.<UTC timestamp>.<unique suffix>.log` and preserve the previous `sendslots.log`; successful sends rotate it and replace it. Only successful rotations older than 15 days are pruned inside that absolute log directory. Failure logs are never pruned automatically.

The tracked current/next/prev wrappers retain ledger selection and presentation. Configure `CNCLI_POOL_ID`, `CNCLI_VRF_SKEY`, `CNCLI_BYRON_GENESIS`, `CNCLI_SHELLEY_GENESIS`, and `CARDANO_NODE_SOCKET_PATH` with operator values. Overrides are `CNCLI_BIN`, `CARDANO_CLI_BIN`, `JQ_BIN`, `CNCLI_DB`, `CNCLI_NODE_HOST`, and `CNCLI_NODE_PORT`. They stop on snapshot, sync or leaderlog failure; they do not turn a failed command into a plausible schedule.
