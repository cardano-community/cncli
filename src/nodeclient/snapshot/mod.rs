use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use bech32::{Bech32, Hrp};
use minicbor::data::Type;
use pallas_network::facades::NodeClient;
use pallas_network::miniprotocols::localstate::queries_v16::{self, BlockQuery, StakeSnapshots, Stakes};
use pallas_network::miniprotocols::localstate::{ClientError, State};
use pallas_network::miniprotocols::localtxsubmission::SMaybe;
use thiserror::Error;
use tracing::debug;

#[derive(Debug, Error)]
pub enum Error {
    #[error("Error in Client")]
    ClientFailure(#[from] ClientError),
    #[error(transparent)]
    Node(#[from] pallas_network::facades::Error),
    #[error(transparent)]
    CborDecode(#[from] minicbor::decode::Error),
    #[error("Unexpected array length: expected {expected}, got {actual}")]
    UnexpectedArrayLength { expected: u64, actual: u64 },
    #[error(transparent)]
    Bech32(#[from] bech32::primitives::hrp::Error),
    #[error(transparent)]
    Bech32Encoding(#[from] bech32::EncodeError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("Snapshot error: {0}")]
    Snapshot(String),
}

#[derive(Clone, Copy)]
enum Snapshot {
    Mark,
    Set,
    Go,
}

impl Snapshot {
    fn parse(name: &str) -> Result<Self, Error> {
        match name {
            "mark" => Ok(Self::Mark),
            "set" => Ok(Self::Set),
            "go" => Ok(Self::Go),
            _ => Err(Error::Snapshot(format!("Unknown snapshot name: {}", name))),
        }
    }

    fn pool_stake(self, stakes: &Stakes) -> u64 {
        match self {
            Self::Mark => stakes.snapshot_mark_pool,
            Self::Set => stakes.snapshot_set_pool,
            Self::Go => stakes.snapshot_go_pool,
        }
    }

    fn total_stake(self, snapshots: &StakeSnapshots) -> u64 {
        match self {
            Self::Mark => snapshots.snapshot_stake_mark_total,
            Self::Set => snapshots.snapshot_stake_set_total,
            Self::Go => snapshots.snapshot_stake_go_total,
        }
    }
}

enum DirectStakeSnapshots {
    Snapshots(StakeSnapshots),
    Unsupported(ClientError),
}

// Release only when the protocol permits it; a failed in-flight query must
// instead be terminated by aborting the owning multiplexer below. When Done is
// queued cleanly, dropping `node` lets `Plexer::spawn_until_unused` flush the
// outbound `Release` and `Done` segments before closing the bearer.
async fn finish_node_session(mut node: NodeClient) -> Result<(), Error> {
    let client = node.statequery();
    let cleanup = async {
        if matches!(client.state(), State::Acquired) {
            client.send_release().await?;
        }
        if matches!(client.state(), State::Idle) {
            client.send_done().await?;
        }
        Ok::<(), Error>(())
    }
    .await;
    if cleanup.is_ok() && client.is_done() {
        drop(node);
    } else {
        node.abort().await;
    }
    cleanup
}

async fn fetch_stake_snapshots(socket_path: &Path, network_magic: u64) -> Result<DirectStakeSnapshots, Error> {
    let mut node = NodeClient::connect(socket_path, network_magic).await?;
    let client = node.statequery();
    let result = async {
        client.acquire(None).await?;
        let era = queries_v16::get_current_era(client).await?;
        debug!("Current era: {}", era);
        match queries_v16::get_stake_snapshots(client, era, SMaybe::None).await {
            Ok(snapshots) => Ok::<_, Error>(DirectStakeSnapshots::Snapshots(snapshots)),
            Err(err) => Ok(DirectStakeSnapshots::Unsupported(err)),
        }
    }
    .await;
    let cleanup = finish_node_session(node).await;
    match result? {
        DirectStakeSnapshots::Snapshots(snapshots) => {
            cleanup?;
            Ok(DirectStakeSnapshots::Snapshots(snapshots))
        }
        DirectStakeSnapshots::Unsupported(err) => Ok(DirectStakeSnapshots::Unsupported(err)),
    }
}

async fn fetch_snapshot(socket_path: &PathBuf, network_magic: u64) -> Result<Vec<u8>, Error> {
    let mut node = NodeClient::connect(socket_path, network_magic).await?;
    let client = node.statequery();
    let result = async {
        client.acquire(None).await?;
        let era = queries_v16::get_current_era(client).await?;
        debug!("Current era: {}", era);
        let cbor = queries_v16::get_cbor(client, era, BlockQuery::DebugNewEpochState).await?;
        cbor.into_iter()
            .next()
            .map(|value| Vec::from(value.0))
            .ok_or_else(|| Error::Snapshot("Node returned no snapshot CBOR".into()))
    }
    .await;
    let cleanup = finish_node_session(node).await;
    let bytes = result?;
    cleanup?;
    Ok(bytes)
}

pub(crate) async fn dump(
    socket_path: &PathBuf,
    network_magic: u64,
    name: &str,
    network_id: u8,
    stake_prefix: &str,
    output_file: &str,
) -> Result<(), Error> {
    let snapshot = Snapshot::parse(name)?;
    let hrp = Hrp::parse(stake_prefix)?;
    let bytes = fetch_snapshot(socket_path, network_magic).await?;
    write_stake_snapshot(Path::new(output_file), &bytes, snapshot, network_id, hrp)
}

pub(crate) async fn pool_stake_dump(
    socket_path: &PathBuf,
    network_magic: u64,
    name: &str,
    network_id: u8,
    output_file: &str,
) -> Result<(), Error> {
    let snapshot = Snapshot::parse(name)?;
    let output = Path::new(output_file);
    match fetch_stake_snapshots(socket_path, network_magic).await? {
        DirectStakeSnapshots::Snapshots(snapshots) => write_stake_snapshots(output, snapshots, snapshot),
        DirectStakeSnapshots::Unsupported(err) => {
            debug!("GetStakeSnapshots failed ({err}); falling back to DebugNewEpochState");
            let bytes = fetch_snapshot(socket_path, network_magic).await?;
            write_pool_snapshot(output, &bytes, snapshot, network_id)
        }
    }
}

fn expect_array(decoder: &mut minicbor::Decoder<'_>, expected: u64) -> Result<(), Error> {
    let actual = decoder.array()?.unwrap_or(0);
    if actual != expected {
        return Err(Error::UnexpectedArrayLength { expected, actual });
    }
    Ok(())
}

fn snapshot_decoder(bytes: &[u8], snapshot: Snapshot) -> Result<minicbor::Decoder<'_>, Error> {
    // Check the complete envelope, not just the selected prefix, before any file work.
    let mut complete = minicbor::Decoder::new(bytes);
    complete.skip()?;
    if complete.position() != bytes.len() {
        return Err(Error::Snapshot("Trailing snapshot CBOR data".into()));
    }
    let mut decoder = minicbor::Decoder::new(bytes);
    expect_array(&mut decoder, 7)?;
    for _ in 0..3 {
        decoder.skip()?;
    }
    expect_array(&mut decoder, 4)?;
    decoder.skip()?;
    decoder.skip()?;
    expect_array(&mut decoder, 4)?;
    let index = match snapshot {
        Snapshot::Mark => 0,
        Snapshot::Set => 1,
        Snapshot::Go => 2,
    };
    for _ in 0..index {
        decoder.skip()?;
    }
    expect_array(&mut decoder, 3)?;
    Ok(decoder)
}

fn stake_key(decoder: &mut minicbor::Decoder<'_>, network_id: u8) -> Result<Vec<u8>, Error> {
    expect_array(decoder, 2)?;
    let prefix = match decoder.u8()? {
        0 => 0xe0,
        1 => 0xf0,
        value => return Err(Error::Snapshot(format!("Unknown address type: {}", value))),
    } | network_id;
    let bytes = decoder.bytes()?;
    let mut key = Vec::with_capacity(bytes.len() + 1);
    key.push(prefix);
    key.extend_from_slice(bytes);
    Ok(key)
}

fn map_entry(decoder: &mut minicbor::Decoder<'_>, remaining: &mut Option<u64>) -> Result<bool, Error> {
    if let Some(count) = remaining {
        if *count == 0 {
            return Ok(false);
        }
        *count -= 1;
    } else if decoder.datatype()? == Type::Break {
        decoder.skip()?;
        return Ok(false);
    }
    Ok(true)
}

fn stake_amounts(decoder: &mut minicbor::Decoder<'_>, network_id: u8) -> Result<Vec<(Vec<u8>, u64)>, Error> {
    let mut remaining = decoder.map()?;
    let mut amounts = Vec::new();
    while map_entry(decoder, &mut remaining)? {
        let key = stake_key(decoder, network_id)?;
        amounts.push((key, decoder.u64()?));
    }
    Ok(amounts)
}

fn write_stake_snapshot(
    output: &Path,
    bytes: &[u8],
    snapshot: Snapshot,
    network_id: u8,
    hrp: Hrp,
) -> Result<(), Error> {
    let mut decoder = snapshot_decoder(bytes, snapshot)?;
    let amounts = stake_amounts(&mut decoder, network_id)?;
    write_snapshot_atomic(output, |out| {
        for (key, amount) in amounts {
            let address = bech32::encode::<Bech32>(hrp, &key)?;
            writeln!(out, "{},{},", address, amount)?;
        }
        Ok(())
    })
}

fn write_sorted_pool_csv(output: &Path, mut pools: Vec<(Vec<u8>, u64)>, total: u64) -> Result<(), Error> {
    pools.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    write_snapshot_atomic(output, |out| {
        for (pool, amount) in pools {
            writeln!(out, "{},{},{},", hex::encode(pool), amount, total)?;
        }
        Ok(())
    })
}

fn write_stake_snapshots(output: &Path, snapshots: StakeSnapshots, snapshot: Snapshot) -> Result<(), Error> {
    let expected_total = snapshot.total_stake(&snapshots);
    let entries = Vec::from(snapshots.stake_snapshots);
    let mut pools = Vec::with_capacity(entries.len());
    let mut total = 0u64;
    for (pool, stakes) in entries {
        let amount = snapshot.pool_stake(&stakes);
        if amount == 0 {
            continue;
        }
        total = total
            .checked_add(amount)
            .ok_or_else(|| Error::Snapshot("Total stake overflow".into()))?;
        pools.push((Vec::from(pool), amount));
    }
    if total != expected_total {
        return Err(Error::Snapshot(format!(
            "Snapshot total mismatch: sum of pool stakes ({total}) != reported total ({expected_total})"
        )));
    }
    write_sorted_pool_csv(output, pools, total)
}

fn write_pool_snapshot(output: &Path, bytes: &[u8], snapshot: Snapshot, network_id: u8) -> Result<(), Error> {
    let mut decoder = snapshot_decoder(bytes, snapshot)?;
    let amounts: HashMap<_, _> = stake_amounts(&mut decoder, network_id)?.into_iter().collect();
    let mut remaining = decoder.map()?;
    let mut pools: HashMap<Vec<u8>, u64> = HashMap::new();
    let mut total = 0u64;
    while map_entry(&mut decoder, &mut remaining)? {
        let key = stake_key(&mut decoder, network_id)?;
        let pool = decoder.bytes()?;
        let amount = amounts
            .get(&key)
            .ok_or_else(|| Error::Snapshot("Missing stake amount for delegated address".into()))?;
        let pool_total = pools.entry(pool.to_vec()).or_default();
        *pool_total = pool_total
            .checked_add(*amount)
            .ok_or_else(|| Error::Snapshot("Pool stake overflow".into()))?;
        total = total
            .checked_add(*amount)
            .ok_or_else(|| Error::Snapshot("Total stake overflow".into()))?;
    }
    let pools: Vec<_> = pools.into_iter().filter(|(_, amount)| *amount > 0).collect();
    write_sorted_pool_csv(output, pools, total)
}

fn write_snapshot_atomic(
    output: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> Result<(), Error>,
) -> Result<(), Error> {
    let filename = output
        .file_name()
        .ok_or_else(|| Error::Snapshot("Output path has no filename".into()))?;
    let mut temporary_name = std::ffi::OsString::from(".");
    temporary_name.push(filename);
    temporary_name.push(format!(".{}.tmp", uuid::Uuid::now_v7()));
    let temporary = output.with_file_name(temporary_name);
    let file = OpenOptions::new().write(true).create_new(true).open(&temporary)?;
    let result = (|| {
        let mut out = BufWriter::new(file);
        write(&mut out)?;
        out.flush()?;
        out.get_ref().sync_all()?;
        drop(out);
        std::fs::rename(&temporary, output)?;
        Ok(())
    })();
    if result.is_err() {
        std::fs::remove_file(&temporary)?;
    }
    result
}

#[cfg(test)]
mod tests {
    use pallas_network::miniprotocols::localstate::queries_v16::primitives::Bytes;

    use super::*;

    fn fixture(missing_amount: bool) -> Vec<u8> {
        let mut encoder = minicbor::Encoder::new(Vec::new());
        encoder.array(7).unwrap().u8(0).unwrap().u8(0).unwrap().u8(0).unwrap();
        encoder
            .array(4)
            .unwrap()
            .u8(0)
            .unwrap()
            .u8(0)
            .unwrap()
            .array(4)
            .unwrap();
        for _ in 0..3 {
            encoder.array(3).unwrap().begin_map().unwrap();
            if !missing_amount {
                encoder
                    .array(2)
                    .unwrap()
                    .u8(0)
                    .unwrap()
                    .bytes(&[1; 28])
                    .unwrap()
                    .u64(42)
                    .unwrap();
            }
            encoder.end().unwrap().begin_map().unwrap();
            encoder
                .array(2)
                .unwrap()
                .u8(0)
                .unwrap()
                .bytes(&[1; 28])
                .unwrap()
                .bytes(&[2; 28])
                .unwrap();
            encoder.end().unwrap().map(0).unwrap();
        }
        encoder
            .u8(0)
            .unwrap()
            .u8(0)
            .unwrap()
            .u8(0)
            .unwrap()
            .u8(0)
            .unwrap()
            .u8(0)
            .unwrap();
        encoder.into_writer()
    }

    #[test]
    fn snapshot_parsing_and_atomic_output() {
        let directory = std::env::temp_dir().join(format!("cncli-snapshot-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&directory).unwrap();
        let output = directory.join("snapshot.csv");
        let previous = b"previous-good-output";
        let valid = fixture(false);
        let hrp = Hrp::parse("stake_test").unwrap();
        for bytes in [&[][..], &[0xff][..], &valid[..valid.len() - 1]] {
            std::fs::write(&output, previous).unwrap();
            assert!(write_stake_snapshot(&output, bytes, Snapshot::Mark, 0, hrp).is_err());
            assert_eq!(std::fs::read(&output).unwrap(), previous);
            assert!(write_pool_snapshot(&output, bytes, Snapshot::Mark, 0).is_err());
            assert_eq!(std::fs::read(&output).unwrap(), previous);
        }
        assert!(write_pool_snapshot(&output, &fixture(true), Snapshot::Mark, 0).is_err());
        assert_eq!(std::fs::read(&output).unwrap(), previous);
        assert!(write_snapshot_atomic(&output, |out| {
            out.write_all(b"partial")?;
            Err(Error::Io(std::io::Error::other("injected writer failure")))
        })
        .is_err());
        assert_eq!(std::fs::read(&output).unwrap(), previous);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        for snapshot in [Snapshot::Mark, Snapshot::Set, Snapshot::Go] {
            write_pool_snapshot(&output, &valid, snapshot, 0).unwrap();
            assert_eq!(
                std::fs::read_to_string(&output).unwrap(),
                format!("{},42,42,\n", "02".repeat(28))
            );
            write_stake_snapshot(&output, &valid, snapshot, 0, hrp).unwrap();
            assert_eq!(
                std::fs::read_to_string(&output).unwrap(),
                "stake_test1uqqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgpqyqszqgach69p,42,\n"
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn invalid_name_precedes_connection() {
        let socket = PathBuf::from("/nonexistent/cncli-snapshot-test.socket");
        assert!(matches!(
            dump(&socket, 0, "invalid", 0, "stake", "unused").await,
            Err(Error::Snapshot(_))
        ));
        assert!(matches!(
            pool_stake_dump(&socket, 0, "invalid", 0, "unused").await,
            Err(Error::Snapshot(_))
        ));
    }

    type SnapshotDelegations = Vec<([u8; 28], u64, [u8; 28])>;

    fn encode_new_epoch_state_fixture(snapshots: &[SnapshotDelegations; 3]) -> Vec<u8> {
        let mut encoder = minicbor::Encoder::new(Vec::new());
        encoder.array(7).unwrap().u8(0).unwrap().u8(0).unwrap().u8(0).unwrap();
        encoder
            .array(4)
            .unwrap()
            .u8(0)
            .unwrap()
            .u8(0)
            .unwrap()
            .array(4)
            .unwrap();
        for delegs in snapshots {
            encoder.array(3).unwrap().map(delegs.len() as u64).unwrap();
            for (cred, amount, _) in delegs {
                encoder
                    .array(2)
                    .unwrap()
                    .u8(0)
                    .unwrap()
                    .bytes(cred)
                    .unwrap()
                    .u64(*amount)
                    .unwrap();
            }
            encoder.map(delegs.len() as u64).unwrap();
            for (cred, _, pool) in delegs {
                encoder
                    .array(2)
                    .unwrap()
                    .u8(0)
                    .unwrap()
                    .bytes(cred)
                    .unwrap()
                    .bytes(pool)
                    .unwrap();
            }
            encoder.map(0).unwrap();
        }
        encoder
            .u8(0)
            .unwrap()
            .u8(0)
            .unwrap()
            .u8(0)
            .unwrap()
            .u8(0)
            .unwrap()
            .u8(0)
            .unwrap();
        encoder.into_writer()
    }

    fn sample_snapshots_and_cbor() -> (StakeSnapshots, Vec<u8>) {
        let pool_a = [0x0a; 28];
        let pool_b = [0x0b; 28];
        let pool_c = [0x0c; 28];
        let pool_zero_all = [0x01; 28];
        let pool_zero_cred = [0x0d; 28];

        let mark = vec![
            ([0x11; 28], 60, pool_b),
            ([0x12; 28], 40, pool_b),
            ([0x13; 28], 100, pool_a),
            ([0x14; 28], 250, pool_c),
            ([0x15; 28], 0, pool_zero_cred),
        ];
        let set = vec![([0x21; 28], 300, pool_a), ([0x22; 28], 90, pool_b)];
        let go = vec![([0x31; 28], 75, pool_c)];

        let cbor = encode_new_epoch_state_fixture(&[mark, set, go]);
        let direct = StakeSnapshots {
            stake_snapshots: vec![
                (
                    Bytes::from(pool_b.to_vec()),
                    Stakes {
                        snapshot_mark_pool: 100,
                        snapshot_set_pool: 90,
                        snapshot_go_pool: 0,
                    },
                ),
                (
                    Bytes::from(pool_zero_all.to_vec()),
                    Stakes {
                        snapshot_mark_pool: 0,
                        snapshot_set_pool: 0,
                        snapshot_go_pool: 0,
                    },
                ),
                (
                    Bytes::from(pool_a.to_vec()),
                    Stakes {
                        snapshot_mark_pool: 100,
                        snapshot_set_pool: 300,
                        snapshot_go_pool: 0,
                    },
                ),
                (
                    Bytes::from(pool_c.to_vec()),
                    Stakes {
                        snapshot_mark_pool: 250,
                        snapshot_set_pool: 0,
                        snapshot_go_pool: 75,
                    },
                ),
                (
                    Bytes::from(pool_zero_cred.to_vec()),
                    Stakes {
                        snapshot_mark_pool: 0,
                        snapshot_set_pool: 0,
                        snapshot_go_pool: 0,
                    },
                ),
            ]
            .into(),
            snapshot_stake_mark_total: 450,
            snapshot_stake_set_total: 390,
            snapshot_stake_go_total: 75,
        };
        (direct, cbor)
    }

    #[test]
    fn stake_snapshots_filtering_sorting_totals_and_legacy_parity() {
        let directory = std::env::temp_dir().join(format!("cncli-stake-snapshots-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&directory).unwrap();
        let direct_out = directory.join("direct.csv");
        let legacy_out = directory.join("legacy.csv");
        let (direct, cbor) = sample_snapshots_and_cbor();

        for (snapshot, expected_csv) in [
            (
                Snapshot::Mark,
                format!(
                    "{},250,450,\n{},100,450,\n{},100,450,\n",
                    "0c".repeat(28),
                    "0a".repeat(28),
                    "0b".repeat(28)
                ),
            ),
            (
                Snapshot::Set,
                format!("{},300,390,\n{},90,390,\n", "0a".repeat(28), "0b".repeat(28)),
            ),
            (Snapshot::Go, format!("{},75,75,\n", "0c".repeat(28))),
        ] {
            write_stake_snapshots(&direct_out, direct.clone(), snapshot).unwrap();
            write_pool_snapshot(&legacy_out, &cbor, snapshot, 1).unwrap();
            let direct_bytes = std::fs::read(&direct_out).unwrap();
            let legacy_bytes = std::fs::read(&legacy_out).unwrap();
            assert_eq!(direct_bytes, legacy_bytes);
            assert_eq!(String::from_utf8(direct_bytes).unwrap(), expected_csv);
        }

        // All-zero snapshot writes an empty CSV when reported total is zero.
        let empty = StakeSnapshots {
            stake_snapshots: vec![(
                Bytes::from(vec![0xaa; 28]),
                Stakes {
                    snapshot_mark_pool: 0,
                    snapshot_set_pool: 0,
                    snapshot_go_pool: 0,
                },
            )]
            .into(),
            snapshot_stake_mark_total: 0,
            snapshot_stake_set_total: 0,
            snapshot_stake_go_total: 0,
        };
        write_stake_snapshots(&direct_out, empty, Snapshot::Mark).unwrap();
        assert_eq!(std::fs::read_to_string(&direct_out).unwrap(), "");

        // Checked addition catches u64 overflow and preserves existing output.
        let previous = b"previous-good-output";
        std::fs::write(&direct_out, previous).unwrap();
        let _ = std::fs::remove_file(&legacy_out);
        let overflow = StakeSnapshots {
            stake_snapshots: vec![
                (
                    Bytes::from(vec![1; 28]),
                    Stakes {
                        snapshot_mark_pool: u64::MAX,
                        snapshot_set_pool: 0,
                        snapshot_go_pool: 0,
                    },
                ),
                (
                    Bytes::from(vec![2; 28]),
                    Stakes {
                        snapshot_mark_pool: 1,
                        snapshot_set_pool: 0,
                        snapshot_go_pool: 0,
                    },
                ),
            ]
            .into(),
            snapshot_stake_mark_total: u64::MAX,
            snapshot_stake_set_total: 0,
            snapshot_stake_go_total: 0,
        };
        assert!(matches!(
            write_stake_snapshots(&direct_out, overflow, Snapshot::Mark),
            Err(Error::Snapshot(_))
        ));
        assert_eq!(std::fs::read(&direct_out).unwrap(), previous);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);

        // Total mismatch is caught independently for mark, set, and go.
        for snapshot in [Snapshot::Mark, Snapshot::Set, Snapshot::Go] {
            let mut mismatched = direct.clone();
            match snapshot {
                Snapshot::Mark => mismatched.snapshot_stake_mark_total += 1,
                Snapshot::Set => mismatched.snapshot_stake_set_total -= 1,
                Snapshot::Go => mismatched.snapshot_stake_go_total += 10,
            }
            assert!(matches!(
                write_stake_snapshots(&direct_out, mismatched, snapshot),
                Err(Error::Snapshot(_))
            ));
            assert_eq!(std::fs::read(&direct_out).unwrap(), previous);
            assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        }

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    mod loopback {
        use std::future::Future;
        use std::time::Duration;

        use pallas_network::facades::{NodeServer, DEFAULT_HANDSHAKE_TIMEOUT};
        use pallas_network::miniprotocols::handshake::n2c;
        use pallas_network::miniprotocols::localstate::queries_v16::{HardForkQuery, LedgerQuery, Request};
        use pallas_network::miniprotocols::localstate::{AcquireFailure, ClientQueryRequest};
        use pallas_network::miniprotocols::MAINNET_MAGIC;
        use pallas_network::multiplexer::Bearer;
        use tokio::net::UnixListener;

        use super::*;

        const TEST_DEADLINE: Duration = Duration::from_secs(20);
        const CONWAY_ERA: u16 = 6;

        struct ShortTempDir(PathBuf);

        impl ShortTempDir {
            fn new() -> Self {
                let path = std::env::temp_dir().join(format!("cs-{:x}", uuid::Uuid::now_v7().as_u128()));
                std::fs::create_dir(&path).unwrap();
                Self(path)
            }
        }

        impl Drop for ShortTempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        async fn bounded<T>(future: impl Future<Output = T>) -> T {
            tokio::time::timeout(TEST_DEADLINE, future)
                .await
                .expect("loopback localstate session exceeded deadline")
        }

        async fn accept_legacy_v10(listener: &UnixListener, magic: u64) -> NodeServer {
            let (bearer, _) = bounded(Bearer::accept_unix(listener)).await.unwrap();
            let mut server = NodeServer::new(bearer).await;
            let negotiated = bounded(
                server
                    .handshake()
                    .handshake_negotiated(n2c::VersionTable::only_v10(magic)),
            )
            .await
            .unwrap()
            .expect("expected N2C v10 handshake to be accepted");
            assert_eq!(negotiated.0, 32778);
            server
        }

        async fn expect_acquire_and_era(server: &mut NodeServer) {
            let acquire = bounded(server.statequery().recv_while_idle())
                .await
                .unwrap()
                .expect("expected Acquire, got Done");
            assert!(acquire.0.is_none());
            bounded(server.statequery().send_acquired()).await.unwrap();

            match bounded(server.statequery().recv_while_acquired()).await.unwrap() {
                ClientQueryRequest::Query(cbor) => {
                    let req: Request = cbor.into_decode().unwrap();
                    assert_eq!(
                        req,
                        Request::LedgerQuery(LedgerQuery::HardForkQuery(HardForkQuery::GetCurrentEra))
                    );
                }
                other => panic!("expected GetCurrentEra query, got {other:?}"),
            }
            let era_cbor = minicbor::to_vec(CONWAY_ERA).unwrap();
            bounded(server.statequery().send_result(era_cbor.into())).await.unwrap();
        }

        async fn expect_clean_release_and_done(server: &mut NodeServer) {
            assert!(matches!(
                bounded(server.statequery().recv_while_acquired()).await.unwrap(),
                ClientQueryRequest::Release
            ));
            assert!(bounded(server.statequery().recv_while_idle()).await.unwrap().is_none());
        }

        fn encode_debug_new_epoch_state_result(raw_cbor: &[u8]) -> Vec<u8> {
            let mut enc = minicbor::Encoder::new(Vec::new());
            enc.array(1)
                .unwrap()
                .tag(minicbor::data::Tag::new(24))
                .unwrap()
                .bytes(raw_cbor)
                .unwrap();
            enc.into_writer()
        }

        #[tokio::test]
        async fn pool_stake_dump_queries_stake_snapshots_without_debug_new_epoch_state() {
            let socket_dir = ShortTempDir::new();
            let output_dir = ShortTempDir::new();
            let socket = socket_dir.0.join("s");
            let listener = UnixListener::bind(&socket).unwrap();
            let (snapshots, cbor) = sample_snapshots_and_cbor();

            for (name, snapshot, network_id) in [
                ("mark", Snapshot::Mark, 1u8),
                ("set", Snapshot::Set, 0u8),
                ("go", Snapshot::Go, 1u8),
            ] {
                let output = output_dir.0.join(format!("{name}.csv"));
                let legacy = output_dir.0.join(format!("{name}-legacy.csv"));
                write_pool_snapshot(&legacy, &cbor, snapshot, network_id).unwrap();

                let expected_snapshots = snapshots.clone();
                let (client_res, ()) = tokio::join!(
                    pool_stake_dump(&socket, MAINNET_MAGIC, name, network_id, output.to_str().unwrap()),
                    async {
                        let mut server = bounded(NodeServer::accept_with_timeout(
                            &listener,
                            MAINNET_MAGIC,
                            DEFAULT_HANDSHAKE_TIMEOUT,
                        ))
                        .await
                        .unwrap();
                        expect_acquire_and_era(&mut server).await;

                        match bounded(server.statequery().recv_while_acquired()).await.unwrap() {
                            ClientQueryRequest::Query(query_cbor) => {
                                let req: Request = query_cbor.into_decode().unwrap();
                                assert_eq!(
                                    req,
                                    Request::LedgerQuery(LedgerQuery::BlockQuery(
                                        CONWAY_ERA,
                                        BlockQuery::GetStakeSnapshots(SMaybe::None),
                                    ))
                                );
                            }
                            other => panic!("expected GetStakeSnapshots(SMaybe::None), got {other:?}"),
                        }
                        let payload = minicbor::to_vec(&(expected_snapshots,)).unwrap();
                        bounded(server.statequery().send_result(payload.into())).await.unwrap();
                        expect_clean_release_and_done(&mut server).await;
                        server.abort().await;
                    }
                );
                client_res.unwrap();
                assert_eq!(std::fs::read(&output).unwrap(), std::fs::read(&legacy).unwrap());
            }
        }

        #[tokio::test]
        async fn pool_stake_dump_falls_back_to_fetch_snapshot_on_legacy_peer() {
            let socket_dir = ShortTempDir::new();
            let output_dir = ShortTempDir::new();
            let socket = socket_dir.0.join("s");
            let listener = UnixListener::bind(&socket).unwrap();
            let (_snapshots, cbor) = sample_snapshots_and_cbor();

            // Exercise both ways a legacy peer can reject GetStakeSnapshots:
            // 1. Disconnecting/aborting the bearer on unknown BlockQuery tag 20 (N2C v10 behavior).
            // 2. Returning a non-StakeSnapshots error CBOR payload.
            for (reject_by_disconnect, name, snapshot, network_id) in [
                (true, "mark", Snapshot::Mark, 1u8),
                (true, "set", Snapshot::Set, 0u8),
                (false, "go", Snapshot::Go, 1u8),
            ] {
                let output = output_dir.0.join(format!("fallback-{name}.csv"));
                let expected = output_dir.0.join(format!("expected-{name}.csv"));
                write_pool_snapshot(&expected, &cbor, snapshot, network_id).unwrap();

                let (client_res, ()) = tokio::join!(
                    pool_stake_dump(&socket, MAINNET_MAGIC, name, network_id, output.to_str().unwrap()),
                    async {
                        // First connection: legacy v10 peer rejects GetStakeSnapshots.
                        let mut first = accept_legacy_v10(&listener, MAINNET_MAGIC).await;
                        expect_acquire_and_era(&mut first).await;
                        match bounded(first.statequery().recv_while_acquired()).await.unwrap() {
                            ClientQueryRequest::Query(query_cbor) => {
                                let req: Request = query_cbor.into_decode().unwrap();
                                assert_eq!(
                                    req,
                                    Request::LedgerQuery(LedgerQuery::BlockQuery(
                                        CONWAY_ERA,
                                        BlockQuery::GetStakeSnapshots(SMaybe::None),
                                    ))
                                );
                            }
                            other => panic!("expected GetStakeSnapshots(SMaybe::None), got {other:?}"),
                        }
                        if reject_by_disconnect {
                            first.abort().await;
                        } else {
                            let err_cbor = minicbor::to_vec(Vec::<u8>::new()).unwrap();
                            bounded(first.statequery().send_result(err_cbor.into())).await.unwrap();
                            expect_clean_release_and_done(&mut first).await;
                            first.abort().await;
                        }

                        // Second connection: fallback to GetCBOR(DebugNewEpochState).
                        let mut second = accept_legacy_v10(&listener, MAINNET_MAGIC).await;
                        expect_acquire_and_era(&mut second).await;
                        match bounded(second.statequery().recv_while_acquired()).await.unwrap() {
                            ClientQueryRequest::Query(query_cbor) => {
                                let req: Request = query_cbor.into_decode().unwrap();
                                assert_eq!(
                                    req,
                                    Request::LedgerQuery(LedgerQuery::BlockQuery(
                                        CONWAY_ERA,
                                        BlockQuery::GetCBOR(Box::new(BlockQuery::DebugNewEpochState)),
                                    ))
                                );
                            }
                            other => panic!("expected GetCBOR(DebugNewEpochState), got {other:?}"),
                        }
                        let response = encode_debug_new_epoch_state_result(&cbor);
                        bounded(second.statequery().send_result(response.into())).await.unwrap();
                        expect_clean_release_and_done(&mut second).await;
                        second.abort().await;
                    }
                );
                client_res.unwrap();
                assert_eq!(std::fs::read(&output).unwrap(), std::fs::read(&expected).unwrap());
            }
        }

        #[tokio::test]
        async fn failed_queries_and_mismatched_totals_leave_existing_output_intact() {
            let socket_dir = ShortTempDir::new();
            let output_dir = ShortTempDir::new();
            let socket = socket_dir.0.join("s");
            let listener = UnixListener::bind(&socket).unwrap();
            let output = output_dir.0.join("pool-stake.csv");
            let previous = b"previous-good-output";
            std::fs::write(&output, previous).unwrap();

            // 1. Mismatched reported total returns Error::Snapshot without falling back.
            let (mut mismatched, _) = sample_snapshots_and_cbor();
            mismatched.snapshot_stake_mark_total += 1;
            let (res, ()) = tokio::join!(
                pool_stake_dump(&socket, MAINNET_MAGIC, "mark", 1, output.to_str().unwrap()),
                async {
                    let mut server = bounded(NodeServer::accept_with_timeout(
                        &listener,
                        MAINNET_MAGIC,
                        DEFAULT_HANDSHAKE_TIMEOUT,
                    ))
                    .await
                    .unwrap();
                    expect_acquire_and_era(&mut server).await;
                    let _ = bounded(server.statequery().recv_while_acquired()).await.unwrap();
                    let payload = minicbor::to_vec(&(mismatched,)).unwrap();
                    bounded(server.statequery().send_result(payload.into())).await.unwrap();
                    expect_clean_release_and_done(&mut server).await;
                    server.abort().await;
                }
            );
            assert!(matches!(res, Err(Error::Snapshot(_))));
            assert_eq!(std::fs::read(&output).unwrap(), previous);
            assert_eq!(std::fs::read_dir(&output_dir.0).unwrap().count(), 1);

            // 2. Acquire failure fails directly without falling back.
            let (res, ()) = tokio::join!(
                pool_stake_dump(&socket, MAINNET_MAGIC, "mark", 1, output.to_str().unwrap()),
                async {
                    let mut server = bounded(NodeServer::accept_with_timeout(
                        &listener,
                        MAINNET_MAGIC,
                        DEFAULT_HANDSHAKE_TIMEOUT,
                    ))
                    .await
                    .unwrap();
                    let _ = bounded(server.statequery().recv_while_idle()).await.unwrap().unwrap();
                    bounded(server.statequery().send_failure(AcquireFailure::PointNotOnChain))
                        .await
                        .unwrap();
                    assert!(bounded(server.statequery().recv_while_idle()).await.unwrap().is_none());
                    server.abort().await;
                }
            );
            assert!(matches!(res, Err(Error::ClientFailure(_))));
            assert_eq!(std::fs::read(&output).unwrap(), previous);
            assert_eq!(std::fs::read_dir(&output_dir.0).unwrap().count(), 1);

            // 3. Disconnect on both direct query and fallback preserves output and leaves no .tmp files.
            let (res, ()) = tokio::join!(
                pool_stake_dump(&socket, MAINNET_MAGIC, "mark", 1, output.to_str().unwrap()),
                async {
                    for _ in 0..2 {
                        let mut server = accept_legacy_v10(&listener, MAINNET_MAGIC).await;
                        expect_acquire_and_era(&mut server).await;
                        let _ = bounded(server.statequery().recv_while_acquired()).await.unwrap();
                        server.abort().await;
                    }
                }
            );
            assert!(res.is_err());
            assert_eq!(std::fs::read(&output).unwrap(), previous);
            assert_eq!(std::fs::read_dir(&output_dir.0).unwrap().count(), 1);
        }

        #[tokio::test]
        async fn pool_stake_dump_handles_multi_segment_3000_pool_payload() {
            let socket_dir = ShortTempDir::new();
            let output_dir = ShortTempDir::new();
            let socket = socket_dir.0.join("s");
            let listener = UnixListener::bind(&socket).unwrap();
            let output = output_dir.0.join("mainnet-scale.csv");

            let mut entries = Vec::with_capacity(3_000);
            let mut mark_total = 0u64;
            let mut set_total = 0u64;
            let mut go_total = 0u64;
            for idx in 0..3_000u32 {
                let mut pool_id = [0u8; 28];
                pool_id[24..].copy_from_slice(&idx.to_be_bytes());
                let stake = if idx % 10 == 0 {
                    0
                } else {
                    (idx as u64 + 10) * 1_000_000_000
                };
                mark_total += stake;
                set_total += 10_000_000_000;
                go_total += 10_000_000_000;
                entries.push((
                    Bytes::from(pool_id.to_vec()),
                    Stakes {
                        snapshot_mark_pool: stake,
                        snapshot_set_pool: 10_000_000_000,
                        snapshot_go_pool: 10_000_000_000,
                    },
                ));
            }
            let snapshots = StakeSnapshots {
                stake_snapshots: entries.into(),
                snapshot_stake_mark_total: mark_total,
                snapshot_stake_set_total: set_total,
                snapshot_stake_go_total: go_total,
            };
            let payload = minicbor::to_vec(&(snapshots,)).unwrap();
            // Verify payload spans multiple 65,535-byte multiplexer segments (~174 KB across 3 segments).
            assert!(payload.len() > 2 * 65_535 && payload.len() < 3 * 65_535);

            let (res, ()) = tokio::join!(
                pool_stake_dump(&socket, MAINNET_MAGIC, "mark", 1, output.to_str().unwrap()),
                async {
                    let mut server = bounded(NodeServer::accept_with_timeout(
                        &listener,
                        MAINNET_MAGIC,
                        DEFAULT_HANDSHAKE_TIMEOUT,
                    ))
                    .await
                    .unwrap();
                    expect_acquire_and_era(&mut server).await;
                    let _ = bounded(server.statequery().recv_while_acquired()).await.unwrap();
                    bounded(server.statequery().send_result(payload.into())).await.unwrap();
                    expect_clean_release_and_done(&mut server).await;
                    server.abort().await;
                }
            );
            res.unwrap();
            let csv = std::fs::read_to_string(&output).unwrap();
            let lines: Vec<&str> = csv.lines().collect();
            assert_eq!(lines.len(), 2_700);
            assert!(lines
                .first()
                .unwrap()
                .ends_with(&format!(",3009000000000,{mark_total},")));
            assert!(lines.last().unwrap().ends_with(&format!(",11000000000,{mark_total},")));
        }
    }
}
