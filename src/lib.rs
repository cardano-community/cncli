use std::io::stdout;
use std::path::PathBuf;
use std::str::FromStr;
use std::string::ParseError;

use clap::Subcommand;

use crate::nodeclient::dumpblock;
use crate::nodeclient::sync::pooltool;
use crate::nodeclient::{leaderlog, ping, sign, snapshot, sync, validate};

pub(crate) mod nodeclient;

pub static APP_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"),);

pub(crate) fn rustls_client_config() -> rustls::ClientConfig {
    let root_store = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut config =
        rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("aws-lc-rs provider supports safe default TLS protocol versions")
            .with_root_certificates(root_store)
            .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

pub(crate) fn http_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().tls_backend_preconfigured(rustls_client_config())
}

pub(crate) fn blocking_http_client_builder() -> reqwest::blocking::ClientBuilder {
    reqwest::blocking::Client::builder().tls_backend_preconfigured(rustls_client_config())
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum OutputError {
    #[error("JSON output error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("stdout error: {0}")]
    Io(#[from] std::io::Error),
}

pub(crate) fn write_json<W: std::io::Write>(out: &mut W, value: &impl serde::Serialize) -> Result<(), OutputError> {
    serde_json::to_writer_pretty(&mut *out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

pub(crate) fn write_line<W: std::io::Write>(out: &mut W, value: &str) -> Result<(), OutputError> {
    writeln!(out, "{value}")?;
    out.flush()?;
    Ok(())
}

// The binary is a separate crate; keep the marker private and expose only its identity check.
pub fn is_output_error(mut error: &(dyn std::error::Error + 'static)) -> bool {
    loop {
        if error.is::<OutputError>() {
            return true;
        }
        match error.source() {
            Some(source) => error = source,
            None => return false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum LedgerSet {
    Mark,
    Set,
    Go,
}

impl FromStr for LedgerSet {
    type Err = ParseError;
    fn from_str(ledger_set: &str) -> Result<Self, Self::Err> {
        match ledger_set {
            "next" => Ok(LedgerSet::Mark),
            "current" => Ok(LedgerSet::Set),
            "prev" => Ok(LedgerSet::Go),
            _ => Ok(LedgerSet::Set),
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(
        disable_help_flag = true,
        arg(clap::Arg::new("help").long("help").action(clap::ArgAction::Help).help("Print help"))
    )]
    Ping {
        #[arg(short, long, help = "cardano-node hostname to connect to")]
        host: String,
        #[arg(short, long, default_value = "3001", help = "cardano-node port")]
        port: u16,
        #[arg(long, default_value = "764824073", help = "network magic.")]
        network_magic: u64,
        #[arg(short, long, default_value = "2", help = "connect timeout in seconds")]
        timeout_seconds: u64,
    },
    Validate {
        #[arg(long, help = "full or partial block hash to validate")]
        hash: String,
        #[arg(short, long, default_value = "./cncli.db", help = "sqlite database file")]
        db: PathBuf,
    },
    #[command(
        disable_help_flag = true,
        arg(clap::Arg::new("help").long("help").action(clap::ArgAction::Help).help("Print help"))
    )]
    DumpBlock {
        #[arg(long, help = "Slot number of the intersect point")]
        intersect_slot: u64,
        #[arg(long, help = "Block hash of the intersect point (hex)")]
        intersect_hash: String,
        #[arg(short, long, help = "cardano-node hostname to connect to")]
        host: String,
        #[arg(short, long, default_value = "3001", help = "cardano-node port")]
        port: u16,
        #[arg(long, default_value = "764824073", help = "network magic.")]
        network_magic: u64,
    },
    #[command(
        disable_help_flag = true,
        arg(clap::Arg::new("help").long("help").action(clap::ArgAction::Help).help("Print help"))
    )]
    Sync {
        #[arg(short, long, default_value = "./cncli.db", help = "sqlite database file")]
        db: PathBuf,
        #[arg(short, long, help = "cardano-node hostname to connect to")]
        host: String,
        #[arg(short, long, default_value = "3001", help = "cardano-node port")]
        port: u16,
        #[arg(long, default_value = "764824073", help = "network magic.")]
        network_magic: u64,
        #[arg(long, help = "Exit at 100% sync'd.")]
        no_service: bool,
        #[arg(
            short,
            long,
            default_value = "1a3be38bcbb7911969283716ad7aa550250226b76a61fc51cc9a9a35d9276d81",
            help = "shelley genesis hash value"
        )]
        shelley_genesis_hash: String,
        #[arg(long, help = "Use the redb database instead of sqlite")]
        use_redb: bool,
    },
    Leaderlog {
        #[arg(short, long, default_value = "./cncli.db", help = "sqlite database file")]
        db: PathBuf,
        #[arg(long, help = "byron genesis json file")]
        byron_genesis: PathBuf,
        #[arg(long, help = "shelley genesis json file")]
        shelley_genesis: PathBuf,
        #[arg(long, help = "pool active stake snapshot value in lovelace")]
        pool_stake: u64,
        #[arg(long, help = "total active stake snapshot value in lovelace")]
        active_stake: u64,
        #[arg(
            long = "d",
            default_value = "0",
            help = "exact decentralization parameter (decimal, scientific, or integer/integer)"
        )]
        d: String,
        #[arg(long, help = "hex string of the extra entropy value")]
        extra_entropy: Option<String>,
        #[arg(
            long,
            default_value = "current",
            help = "Which ledger data to use. prev - previous epoch, current - current epoch, next - future epoch"
        )]
        ledger_set: LedgerSet,
        #[arg(long, help = "lower-case hex pool id")]
        pool_id: String,
        #[arg(long, help = "pool's vrf.skey file")]
        pool_vrf_skey: PathBuf,
        #[arg(
            long = "tz",
            default_value = "America/Los_Angeles",
            help = "TimeZone string from the IANA database - https://en.wikipedia.org/wiki/List_of_tz_database_time_zones"
        )]
        timezone: String,
        #[arg(
            short,
            long,
            default_value = "cpraos",
            help = "Consensus algorithm - Alonzo and earlier uses tpraos, Babbage uses praos, Conway uses cpraos"
        )]
        consensus: String,
        #[arg(
            long,
            env = "SHELLEY_TRANS_EPOCH",
            help = "Epoch number where we transition from Byron to Shelley. Omitted means guess based on genesis files"
        )]
        shelley_transition_epoch: Option<u64>,
        #[arg(
            long,
            help = "Provide a nonce value in lower-case hex instead of calculating from the db"
        )]
        nonce: Option<String>,
        #[arg(
            long,
            help = "Provide a specific epoch number to calculate for and ignore --ledger-set option"
        )]
        epoch: Option<u64>,
    },
    Sendtip {
        #[arg(
            long,
            default_value = "./pooltool.json",
            help = "pooltool config file for sending tips"
        )]
        config: PathBuf,
        #[arg(long, help = "path to cardano-node executable for gathering version info")]
        cardano_node: PathBuf,
    },
    Sendslots {
        #[arg(
            long,
            default_value = "./pooltool.json",
            help = "pooltool config file for sending slots"
        )]
        config: PathBuf,
        #[arg(short, long, default_value = "./cncli.db", help = "sqlite database file")]
        db: PathBuf,
        #[arg(long, help = "byron genesis json file")]
        byron_genesis: PathBuf,
        #[arg(long, help = "shelley genesis json file")]
        shelley_genesis: PathBuf,
        #[arg(
            long,
            env = "SHELLEY_TRANS_EPOCH",
            help = "Epoch number where we transition from Byron to Shelley. Omitted means guess based on genesis files"
        )]
        shelley_transition_epoch: Option<u64>,
        #[arg(long, env = "OVERRIDE_TIME", hide_env_values = true, hide = true)]
        override_time: Option<String>,
    },
    Status {
        #[arg(short, long, default_value = "./cncli.db", help = "sqlite or redb database file")]
        db: PathBuf,
        #[arg(long, help = "byron genesis json file")]
        byron_genesis: PathBuf,
        #[arg(long, help = "shelley genesis json file")]
        shelley_genesis: PathBuf,
        #[arg(
            long,
            env = "SHELLEY_TRANS_EPOCH",
            help = "Epoch number where we transition from Byron to Shelley. Omitted means guess based on genesis files"
        )]
        shelley_transition_epoch: Option<u64>,
    },
    Nonce {
        #[arg(short, long, default_value = "./cncli.db", help = "sqlite or redb database file")]
        db: PathBuf,
        #[arg(long, help = "byron genesis json file")]
        byron_genesis: PathBuf,
        #[arg(long, help = "shelley genesis json file")]
        shelley_genesis: PathBuf,
        #[arg(long, help = "hex string of the extra entropy value")]
        extra_entropy: Option<String>,
        #[arg(
            long,
            default_value = "current",
            help = "Which ledger data to use. prev - previous epoch, current - current epoch, next - future epoch"
        )]
        ledger_set: LedgerSet,
        #[arg(
            long,
            env = "SHELLEY_TRANS_EPOCH",
            help = "Epoch number where we transition from Byron to Shelley. Omitted means guess based on genesis files"
        )]
        shelley_transition_epoch: Option<u64>,
        #[arg(
            short,
            long,
            default_value = "cpraos",
            help = "Consensus algorithm - Alonzo and earlier uses tpraos, Babbage uses praos, Conway uses cpraos"
        )]
        consensus: String,
        #[arg(
            long,
            help = "Provide a specific epoch number to calculate for and ignore --ledger-set option"
        )]
        epoch: Option<u64>,
    },
    Challenge {
        #[arg(long, help = "validating domain e.g. pooltool.io")]
        domain: String,
    },
    Sign {
        #[arg(long, help = "pool's vrf.skey file")]
        pool_vrf_skey: PathBuf,
        #[arg(long, help = "validating domain e.g. pooltool.io")]
        domain: String,
        #[arg(long, help = "nonce value in lower-case hex")]
        nonce: String,
    },
    Verify {
        #[arg(long, help = "pool's vrf.vkey file")]
        pool_vrf_vkey: PathBuf,
        #[arg(
            long,
            help = "pool's vrf hash in hex retrieved from 'cardano-cli query pool-params...'"
        )]
        pool_vrf_vkey_hash: String,
        #[arg(long, help = "validating domain e.g. pooltool.io")]
        domain: String,
        #[arg(long, help = "nonce value in lower-case hex")]
        nonce: String,
        #[arg(long, help = "signature to verify in hex")]
        signature: String,
    },
    Snapshot {
        #[arg(long, help = "cardano-node socket path")]
        socket_path: PathBuf,
        #[arg(long, default_value = "764824073", help = "network magic.")]
        network_magic: u64,
        #[arg(long, default_value = "mark", help = "Snapshot name to retrieve (mark, set, go)")]
        name: String,
        #[arg(
            long,
            default_value = "1",
            help = "The network identifier, (1 for mainnet, 0 for testnet)"
        )]
        network_id: u8,
        #[arg(
            long,
            default_value = "stake",
            help = "The prefix for stake addresses, (stake for mainnet, stake_test for testnet)"
        )]
        stake_prefix: String,
        #[arg(long, default_value = "mark.csv", help = "The name of the output file (CSV format)")]
        output_file: String,
    },
    PoolStake {
        #[arg(long, help = "cardano-node socket path")]
        socket_path: PathBuf,
        #[arg(long, default_value = "764824073", help = "network magic.")]
        network_magic: u64,
        #[arg(
            long,
            default_value = "mark",
            help = "PoolStake snapshot name to retrieve (mark, set, go)"
        )]
        name: String,
        #[arg(
            long,
            default_value = "1",
            help = "The network identifier, (1 for mainnet, 0 for testnet)"
        )]
        network_id: u8,
        #[arg(long, default_value = "mark.csv", help = "The name of the output file (CSV format)")]
        output_file: String,
    },
}

pub async fn start(cmd: &Command) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match cmd {
        Command::Ping {
            host,
            port,
            network_magic,
            timeout_seconds,
        } => {
            ping::ping(&mut stdout(), host, *port, *network_magic, *timeout_seconds).await?;
        }
        Command::Validate { db, hash } => validate::validate_block(db, hash)?,
        Command::DumpBlock {
            intersect_slot,
            intersect_hash,
            host,
            port,
            network_magic,
        } => {
            dumpblock::run(nodeclient::dumpblock::Args {
                intersect_slot: *intersect_slot,
                intersect_hash: intersect_hash.clone(),
                host: host.clone(),
                port: *port,
                network_magic: *network_magic,
            })
            .await?;
        }
        Command::Sync {
            db,
            host,
            port,
            network_magic,
            no_service,
            shelley_genesis_hash,
            use_redb,
        } => {
            sync::sync(
                db,
                host,
                *port,
                *network_magic,
                shelley_genesis_hash,
                *no_service,
                *use_redb,
            )
            .await?;
        }
        Command::Leaderlog {
            db,
            byron_genesis,
            shelley_genesis,
            pool_stake,
            active_stake,
            d,
            extra_entropy,
            ledger_set,
            pool_id,
            pool_vrf_skey,
            timezone,
            consensus,
            shelley_transition_epoch,
            nonce,
            epoch,
        } => {
            leaderlog::calculate_leader_logs(&leaderlog::LeaderlogRequest {
                db_path: db,
                byron_genesis,
                shelley_genesis,
                pool_stake: *pool_stake,
                active_stake: *active_stake,
                d,
                extra_entropy: extra_entropy.as_deref(),
                ledger_set,
                pool_id,
                pool_vrf_skey_path: pool_vrf_skey,
                timezone,
                consensus,
                shelley_transition_epoch: *shelley_transition_epoch,
                nonce: nonce.as_deref(),
                epoch: *epoch,
            })?;
        }
        Command::Nonce {
            db,
            byron_genesis,
            shelley_genesis,
            extra_entropy,
            ledger_set,
            shelley_transition_epoch,
            consensus,
            epoch,
        } => {
            leaderlog::calculate_epoch_nonce(&leaderlog::NonceRequest {
                db_path: db,
                byron_genesis,
                shelley_genesis,
                extra_entropy: extra_entropy.as_deref(),
                ledger_set,
                shelley_transition_epoch: *shelley_transition_epoch,
                consensus,
                epoch: *epoch,
            })?;
        }
        Command::Sendtip { config, cardano_node } => {
            let pooltool_config = pooltool::get_pooltool_config(config)?;
            if !cardano_node.is_file() {
                return Err("cardano-node not found!".into());
            }
            let (_version_watcher, node_version) = pooltool::NodeVersionWatcher::spawn(cardano_node.clone()).await?;
            let client = http_client_builder()
                .user_agent(APP_USER_AGENT)
                .connect_timeout(std::time::Duration::from_secs(5))
                .timeout(std::time::Duration::from_secs(15))
                .build()?;
            let mut tasks = tokio::task::JoinSet::new();
            for pool in pooltool_config.pools {
                let api_key = pooltool_config.api_key.clone();
                let node_version = node_version.clone();
                let client = client.clone();
                tasks.spawn(async move {
                    sync::sendtip(
                        pool.name,
                        pool.pool_id,
                        pool.host,
                        pool.port,
                        api_key,
                        node_version,
                        client,
                    )
                    .await
                });
            }
            drop(node_version);
            while let Some(result) = tasks.join_next().await {
                result??;
            }
        }
        Command::Sendslots {
            config,
            db,
            byron_genesis,
            shelley_genesis,
            shelley_transition_epoch,
            override_time,
        } => {
            let config = pooltool::get_pooltool_config(config)?;
            let db = db.clone();
            let byron = byron_genesis.clone();
            let shelley = shelley_genesis.clone();
            let transition = *shelley_transition_epoch;
            let override_time = override_time.clone();
            tokio::task::spawn_blocking(move || {
                leaderlog::send_slots(&db, &byron, &shelley, config, &transition, &override_time)
            })
            .await??;
        }
        Command::Status {
            db,
            byron_genesis,
            shelley_genesis,
            shelley_transition_epoch,
        } => {
            leaderlog::status(db, byron_genesis, shelley_genesis, shelley_transition_epoch)?;
        }
        Command::Challenge { domain } => {
            sign::create_challenge(domain)?;
        }
        Command::Sign {
            pool_vrf_skey,
            domain,
            nonce,
        } => {
            sign::sign_challenge(pool_vrf_skey, domain, nonce)?;
        }
        Command::Verify {
            pool_vrf_vkey,
            pool_vrf_vkey_hash,
            domain,
            nonce,
            signature,
        } => {
            sign::verify_challenge(pool_vrf_vkey, pool_vrf_vkey_hash, domain, nonce, signature)?;
        }
        Command::Snapshot {
            socket_path,
            network_magic,
            name,
            network_id,
            stake_prefix,
            output_file,
        } => {
            snapshot::dump(
                socket_path,
                *network_magic,
                name,
                *network_id,
                stake_prefix,
                output_file,
            )
            .await?;
        }
        Command::PoolStake {
            socket_path,
            network_magic,
            name,
            network_id,
            output_file,
        } => {
            snapshot::pool_stake_dump(socket_path, *network_magic, name, *network_id, output_file).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    pub(crate) struct CountingAllocator;

    std::thread_local! {
        static COUNTING: Cell<bool> = const { Cell::new(false) };
        static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    }

    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let _ = COUNTING.try_with(|counting| {
                if counting.get() {
                    let _ = ALLOCATIONS.try_with(|allocations| allocations.set(allocations.get() + 1));
                }
            });
            System.alloc(layout)
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            System.dealloc(ptr, layout)
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let _ = COUNTING.try_with(|counting| {
                if counting.get() {
                    let _ = ALLOCATIONS.try_with(|allocations| allocations.set(allocations.get() + 1));
                }
            });
            System.alloc_zeroed(layout)
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let _ = COUNTING.try_with(|counting| {
                if counting.get() {
                    let _ = ALLOCATIONS.try_with(|allocations| allocations.set(allocations.get() + 1));
                }
            });
            System.realloc(ptr, layout, new_size)
        }
    }

    pub(crate) fn measure_allocations<T>(f: impl FnOnce() -> T) -> (T, usize) {
        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                let _ = COUNTING.try_with(|counting| counting.set(false));
            }
        }

        ALLOCATIONS.with(|allocations| allocations.set(0));
        COUNTING.with(|counting| counting.set(true));
        let _guard = ResetGuard;
        let output = f();
        COUNTING.with(|counting| counting.set(false));
        let count = ALLOCATIONS.with(Cell::get);
        (output, count)
    }
}

#[cfg(test)]
#[global_allocator]
static TEST_GLOBAL_ALLOCATOR: test_alloc::CountingAllocator = test_alloc::CountingAllocator;

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::PathBuf;

    use clap::{error::ErrorKind, CommandFactory, Parser};

    use super::{Command, LedgerSet};

    #[derive(Debug, Parser)]
    #[command(name = "cncli")]
    struct TestCli {
        #[command(subcommand)]
        cmd: Command,
    }

    #[test]
    fn subcommands_preserve_names_short_flags_defaults_and_help() {
        let root = TestCli::command();
        root.clone().debug_assert();

        let subcommand_names: Vec<&str> = root.get_subcommands().map(|sub| sub.get_name()).collect();
        assert_eq!(
            subcommand_names,
            vec![
                "ping",
                "validate",
                "dump-block",
                "sync",
                "leaderlog",
                "sendtip",
                "sendslots",
                "status",
                "nonce",
                "challenge",
                "sign",
                "verify",
                "snapshot",
                "pool-stake",
            ]
        );

        for sub in ["ping", "dump-block", "sync"] {
            let err = TestCli::try_parse_from(["cncli", sub, "--help"]).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::DisplayHelp);
        }

        let parsed = TestCli::try_parse_from(["cncli", "ping", "-h", "127.0.0.1"]).unwrap();
        match parsed.cmd {
            Command::Ping {
                host,
                port,
                network_magic,
                timeout_seconds,
            } => {
                assert_eq!(host, "127.0.0.1");
                assert_eq!(port, 3001);
                assert_eq!(network_magic, 764824073);
                assert_eq!(timeout_seconds, 2);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let parsed = TestCli::try_parse_from([
            "cncli",
            "dump-block",
            "--intersect-slot",
            "42",
            "--intersect-hash",
            "abcd",
            "-h",
            "127.0.0.1",
            "-p",
            "3002",
        ])
        .unwrap();
        match parsed.cmd {
            Command::DumpBlock {
                intersect_slot,
                intersect_hash,
                host,
                port,
                network_magic,
            } => {
                assert_eq!(intersect_slot, 42);
                assert_eq!(intersect_hash, "abcd");
                assert_eq!(host, "127.0.0.1");
                assert_eq!(port, 3002);
                assert_eq!(network_magic, 764824073);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let parsed = TestCli::try_parse_from([
            "cncli",
            "sync",
            "-d",
            "/tmp/custom.db",
            "-h",
            "127.0.0.1",
            "-p",
            "3003",
            "-s",
            "deadbeef",
            "--no-service",
            "--use-redb",
        ])
        .unwrap();
        match parsed.cmd {
            Command::Sync {
                db,
                host,
                port,
                network_magic,
                no_service,
                shelley_genesis_hash,
                use_redb,
            } => {
                assert_eq!(db, PathBuf::from("/tmp/custom.db"));
                assert_eq!(host, "127.0.0.1");
                assert_eq!(port, 3003);
                assert_eq!(network_magic, 764824073);
                assert!(no_service);
                assert_eq!(shelley_genesis_hash, "deadbeef");
                assert!(use_redb);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn leaderlog_ledger_set_and_env_metadata_match_contract() {
        for (input, expected_discriminant) in [
            ("next", std::mem::discriminant(&LedgerSet::Mark)),
            ("current", std::mem::discriminant(&LedgerSet::Set)),
            ("prev", std::mem::discriminant(&LedgerSet::Go)),
            ("fallback", std::mem::discriminant(&LedgerSet::Set)),
        ] {
            let parsed = TestCli::try_parse_from([
                "cncli",
                "leaderlog",
                "-d",
                "chain.db",
                "--byron-genesis",
                "byron.json",
                "--shelley-genesis",
                "shelley.json",
                "--pool-stake",
                "10",
                "--active-stake",
                "100",
                "--d",
                "0.5",
                "--ledger-set",
                input,
                "--pool-id",
                "pool1",
                "--pool-vrf-skey",
                "vrf.skey",
                "-c",
                "praos",
            ])
            .unwrap();
            match parsed.cmd {
                Command::Leaderlog {
                    db,
                    d,
                    ledger_set,
                    timezone,
                    consensus,
                    ..
                } => {
                    assert_eq!(db, PathBuf::from("chain.db"));
                    assert_eq!(d, "0.5");
                    assert_eq!(std::mem::discriminant(&ledger_set), expected_discriminant);
                    assert_eq!(timezone, "America/Los_Angeles");
                    assert_eq!(consensus, "praos");
                }
                other => panic!("unexpected command: {other:?}"),
            }
        }

        let root = TestCli::command();
        for sub_name in ["leaderlog", "sendslots", "status", "nonce"] {
            let sub = root.find_subcommand(sub_name).unwrap();
            let arg = sub
                .get_arguments()
                .find(|arg| arg.get_long() == Some("shelley-transition-epoch"))
                .unwrap();
            assert_eq!(arg.get_env(), Some(OsStr::new("SHELLEY_TRANS_EPOCH")));
        }

        let sendslots = root.find_subcommand("sendslots").unwrap();
        let override_arg = sendslots
            .get_arguments()
            .find(|arg| arg.get_long() == Some("override-time"))
            .unwrap();
        assert_eq!(override_arg.get_env(), Some(OsStr::new("OVERRIDE_TIME")));
        assert!(override_arg.is_hide_set());
        assert!(override_arg.is_hide_env_values_set());
    }

    #[test]
    fn http_clients_build_with_preconfigured_aws_lc_webpki_tls() {
        let tls = crate::rustls_client_config();
        assert_eq!(tls.alpn_protocols, vec![b"http/1.1".to_vec()]);

        let _async_client = crate::http_client_builder()
            .no_proxy()
            .user_agent(crate::APP_USER_AGENT)
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("async reqwest client builds with aws-lc-rs + webpki-roots");

        let _blocking_client = crate::blocking_http_client_builder()
            .no_proxy()
            .user_agent(crate::APP_USER_AGENT)
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("blocking reqwest client builds with aws-lc-rs + webpki-roots");
    }
}
