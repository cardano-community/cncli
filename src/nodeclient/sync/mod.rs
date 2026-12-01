use std::cmp::max;
use std::future::Future;
use std::ops::Sub;
use std::path::Path;
use std::time::{Duration, Instant};

use pallas_network::facades::{KeepAliveLoop, PeerClient, DEFAULT_KEEP_ALIVE_INTERVAL_SEC};
use pallas_network::miniprotocols::chainsync::{HeaderContent, NextResponse, Tip};
use pallas_network::miniprotocols::handshake::Confirmation;
use pallas_network::miniprotocols::{
    blockfetch, chainsync, handshake, keepalive, peersharing, txsubmission, Point, MAINNET_MAGIC,
    PROTOCOL_N2N_BLOCK_FETCH, PROTOCOL_N2N_CHAIN_SYNC, PROTOCOL_N2N_HANDSHAKE, PROTOCOL_N2N_KEEP_ALIVE,
    PROTOCOL_N2N_PEER_SHARING, PROTOCOL_N2N_TX_SUBMISSION,
};
use pallas_network::multiplexer::{Bearer, Plexer};
use pallas_traverse::MultiEraHeader;
use thiserror::Error;
use tracing::{debug, info, warn};

use crate::nodeclient::blockstore;
use crate::nodeclient::blockstore::redb::RedbBlockStore;
use crate::nodeclient::blockstore::sqlite::SqLiteBlockStore;
use crate::nodeclient::blockstore::BlockStore;

pub(crate) mod pooltool;

const FIVE_SECS: Duration = Duration::from_secs(5);
const SYNC_PIPELINE_MIN_REFILL: usize = 16;

const BOOTSTRAP_POINTS: [(u64, [u8; 32]); 4] = [
    (
        4492799,
        [
            0xf8, 0x08, 0x4c, 0x61, 0xb6, 0xa2, 0x38, 0xac, 0xec, 0x98, 0x5b, 0x59, 0x31, 0x0b, 0x6e, 0xce, 0xc4, 0x9c,
            0x0a, 0xb8, 0x35, 0x22, 0x49, 0xaf, 0xd7, 0x26, 0x8d, 0xa5, 0xcf, 0xf2, 0xa4, 0x57,
        ],
    ),
    (
        1598399,
        [
            0x7e, 0x16, 0x78, 0x1b, 0x40, 0xeb, 0xf8, 0xb6, 0xda, 0x18, 0xf7, 0xb5, 0xe8, 0xad, 0xe8, 0x55, 0xd6, 0x73,
            0x80, 0x95, 0xef, 0x2f, 0x1c, 0x58, 0xc7, 0x7e, 0x88, 0xb6, 0xe4, 0x59, 0x97, 0xa4,
        ],
    ),
    (
        719,
        [
            0xe5, 0x40, 0x0f, 0xaf, 0x19, 0xe7, 0x12, 0xeb, 0xc5, 0xff, 0x5b, 0x4b, 0x44, 0xce, 0xcb, 0x2b, 0x14, 0x0d,
            0x1c, 0xca, 0x25, 0xa0, 0x11, 0xe3, 0x6a, 0x91, 0xd8, 0x9e, 0x97, 0xf5, 0x3e, 0x2e,
        ],
    ),
    (
        359,
        [
            0x87, 0x88, 0x2b, 0x67, 0x78, 0xa8, 0x31, 0xd0, 0xf1, 0x9f, 0x03, 0xee, 0x3f, 0xb5, 0xe9, 0x50, 0x81, 0xaf,
            0xa8, 0x35, 0x97, 0x6a, 0xbc, 0x1b, 0x8d, 0xd6, 0xf7, 0xb6, 0x54, 0x21, 0xa8, 0x16,
        ],
    ),
];

fn bootstrap_points() -> Vec<Point> {
    BOOTSTRAP_POINTS
        .iter()
        .map(|(slot, hash)| Point::Specific(*slot, hash.to_vec()))
        .collect()
}

fn is_bootstrap_point(point: &Point) -> bool {
    match point {
        Point::Specific(slot, hash) => BOOTSTRAP_POINTS
            .iter()
            .any(|(known_slot, known_hash)| slot == known_slot && hash.as_slice() == known_hash),
        Point::Origin => false,
    }
}

#[derive(Error, Debug)]
pub enum Error {
    #[error("pallas_traverse error occurred: {0}")]
    PallasTraverse(#[from] pallas_traverse::Error),

    #[error("io error occurred: {0}")]
    Io(#[from] std::io::Error),

    #[error("keepalive error occurred: {0}")]
    KeepAlive(#[from] keepalive::ClientError),

    #[error("chainsync error occurred: {0}")]
    ChainSync(#[from] chainsync::ClientError),

    #[error("blockstore error occurred: {0}")]
    BlockStore(#[source] Box<blockstore::Error>),
    #[error("handshake refused: {0}")]
    Handshake(String),
    #[error("handshake protocol error: {0}")]
    HandshakeProtocol(#[from] handshake::Error),
    #[error("{0} timed out")]
    Timeout(&'static str),
    #[error("reporter configuration error: {0}")]
    Reporter(String),
    #[error("peer error: {0}")]
    Peer(#[from] pallas_network::facades::Error),
    #[error("task error: {0}")]
    Task(#[from] tokio::task::JoinError),
}

impl From<blockstore::Error> for Error {
    fn from(err: blockstore::Error) -> Self {
        Error::BlockStore(Box::new(err))
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(crate) struct BlockHeader {
    pub block_number: u64,
    pub slot_number: u64,
    pub hash: Vec<u8>,
    pub prev_hash: Vec<u8>,
    pub node_vkey: Vec<u8>,
    pub node_vrf_vkey: Vec<u8>,
    pub block_vrf_0: Vec<u8>,
    pub block_vrf_1: Vec<u8>,
    pub eta_vrf_0: Vec<u8>,
    pub eta_vrf_1: Vec<u8>,
    pub leader_vrf_0: Vec<u8>,
    pub leader_vrf_1: Vec<u8>,
    pub block_size: u64,
    pub block_body_hash: Vec<u8>,
    pub pool_opcert: Vec<u8>,
    pub unknown_0: u64,
    pub unknown_1: u64,
    pub unknown_2: Vec<u8>,
    pub protocol_major_version: u64,
    pub protocol_minor_version: u64,
}

enum ChainSink {
    Store {
        store: Box<dyn BlockStore + Send>,
        pending: Vec<BlockHeader>,
        shelley_genesis_hash: String,
    },
    Tip(tokio::sync::watch::Sender<Option<BlockHeader>>),
}

struct ChainObserver {
    sink: ChainSink,
    last_log_time: Instant,
    exit_when_tip_reached: bool,
}

impl ChainObserver {
    fn new(sink: ChainSink, exit_when_tip_reached: bool) -> Self {
        Self {
            sink,
            last_log_time: Instant::now().sub(Duration::from_secs(6)),
            exit_when_tip_reached,
        }
    }

    fn disconnected(&mut self) {
        match &mut self.sink {
            ChainSink::Store { pending, .. } => pending.clear(),
            ChainSink::Tip(sender) => {
                sender.send_replace(None);
            }
        }
    }

    fn flush(&mut self) -> Result<(), Error> {
        if let ChainSink::Store {
            store,
            pending,
            shelley_genesis_hash,
        } = &mut self.sink
        {
            if !pending.is_empty() {
                store.save_block(pending, shelley_genesis_hash)?;
                pending.clear();
            }
        }
        Ok(())
    }

    fn on_header(&mut self, header: BlockHeader, tip: &Tip) -> Result<Continuation, Error> {
        let block_number = header.block_number;
        let is_tip = block_number >= tip.1;
        let log_due = is_tip || self.last_log_time.elapsed() > FIVE_SECS;
        match &mut self.sink {
            ChainSink::Store {
                store,
                pending,
                shelley_genesis_hash,
            } => {
                pending.push(header);
                if log_due || pending.len() >= 1024 {
                    store.save_block(pending, shelley_genesis_hash)?;
                    pending.clear();
                }
            }
            ChainSink::Tip(sender) => {
                sender.send_replace(Some(header));
            }
        }
        if log_due {
            let tip_number = max(block_number, tip.1);
            info!(
                "block {} of {}: {:.2}% sync'd",
                block_number,
                tip_number,
                if tip_number == 0 {
                    100.0
                } else {
                    (block_number as f64 / tip_number as f64 * 10000.0).floor() / 100.0
                }
            );
            self.last_log_time = Instant::now();
        }
        if is_tip {
            self.on_tip_reached()
        } else {
            Ok(Continuation::Proceed)
        }
    }
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
enum Continuation {
    Proceed,
    DropOut,
}

struct EraHeaderFields {
    block_vrf_0: Vec<u8>,
    block_vrf_1: Vec<u8>,
    eta_vrf_1: Vec<u8>,
    leader_vrf_1: Vec<u8>,
    block_size: u64,
    block_body_hash: Vec<u8>,
    pool_opcert: Vec<u8>,
    unknown_0: u64,
    unknown_1: u64,
    unknown_2: Vec<u8>,
    protocol_major_version: u64,
    protocol_minor_version: u64,
}

impl ChainObserver {
    fn on_roll_forward(&mut self, content: &HeaderContent, tip: &Tip) -> Result<(Continuation, Option<u64>), Error> {
        if content.byron_prefix.is_some() {
            warn!("skipping byron block!");
            return Ok((Continuation::Proceed, None));
        }

        let multi_era_header = MultiEraHeader::decode(content.variant, None, &content.cbor)?;
        let nonce_vrf_output = multi_era_header.nonce_vrf_output()?;
        let leader_vrf_output = multi_era_header.leader_vrf_output()?;
        let era_fields = match &multi_era_header {
            MultiEraHeader::EpochBoundary(_epoch_boundary_header) => {
                warn!("skipping epoch boundary header!");
                return Ok((Continuation::Proceed, None));
            }
            MultiEraHeader::Byron(_byron_header) => {
                warn!("skipping byron block header!");
                return Ok((Continuation::Proceed, None));
            }
            MultiEraHeader::ShelleyCompatible(header) => {
                let body = &header.header_body;
                EraHeaderFields {
                    block_vrf_0: vec![],
                    block_vrf_1: vec![],
                    eta_vrf_1: body.nonce_vrf.1.to_vec(),
                    leader_vrf_1: body.leader_vrf.1.to_vec(),
                    block_size: body.block_body_size,
                    block_body_hash: body.block_body_hash.to_vec(),
                    pool_opcert: body.operational_cert_hot_vkey.to_vec(),
                    unknown_0: body.operational_cert_sequence_number,
                    unknown_1: body.operational_cert_kes_period,
                    unknown_2: body.operational_cert_sigma.to_vec(),
                    protocol_major_version: body.protocol_major,
                    protocol_minor_version: body.protocol_minor,
                }
            }
            MultiEraHeader::BabbageCompatible(header) => {
                let body = &header.header_body;
                let opcert = &body.operational_cert;
                EraHeaderFields {
                    block_vrf_0: body.vrf_result.0.to_vec(),
                    block_vrf_1: body.vrf_result.1.to_vec(),
                    eta_vrf_1: vec![],
                    leader_vrf_1: vec![],
                    block_size: body.block_body_size,
                    block_body_hash: body.block_body_hash.to_vec(),
                    pool_opcert: opcert.operational_cert_hot_vkey.to_vec(),
                    unknown_0: opcert.operational_cert_sequence_number,
                    unknown_1: opcert.operational_cert_kes_period,
                    unknown_2: opcert.operational_cert_sigma.to_vec(),
                    protocol_major_version: body.protocol_version.0,
                    protocol_minor_version: body.protocol_version.1,
                }
            }
        };

        let block_number = multi_era_header.number();
        let continuation = self.on_header(
            BlockHeader {
                block_number,
                slot_number: multi_era_header.slot(),
                hash: multi_era_header.hash().to_vec(),
                prev_hash: multi_era_header
                    .previous_hash()
                    .map_or_else(Vec::new, |prev_hash| prev_hash.to_vec()),
                node_vkey: multi_era_header.issuer_vkey().unwrap_or_default().to_vec(),
                node_vrf_vkey: multi_era_header.vrf_vkey().unwrap_or_default().to_vec(),
                block_vrf_0: era_fields.block_vrf_0,
                block_vrf_1: era_fields.block_vrf_1,
                eta_vrf_0: nonce_vrf_output,
                eta_vrf_1: era_fields.eta_vrf_1,
                leader_vrf_0: leader_vrf_output,
                leader_vrf_1: era_fields.leader_vrf_1,
                block_size: era_fields.block_size,
                block_body_hash: era_fields.block_body_hash,
                pool_opcert: era_fields.pool_opcert,
                unknown_0: era_fields.unknown_0,
                unknown_1: era_fields.unknown_1,
                unknown_2: era_fields.unknown_2,
                protocol_major_version: era_fields.protocol_major_version,
                protocol_minor_version: era_fields.protocol_minor_version,
            },
            tip,
        )?;

        Ok((continuation, Some(block_number)))
    }

    fn on_rollback(&mut self, point: &Point) -> Result<Continuation, Error> {
        debug!("asked to roll back {:?}", point);
        let durable_point = if is_bootstrap_point(point) {
            &Point::Origin
        } else {
            point
        };
        match &mut self.sink {
            ChainSink::Store { store, pending, .. } => {
                if let Point::Specific(slot, hash) = durable_point {
                    if let Some(index) = pending
                        .iter()
                        .position(|header| header.slot_number == *slot && &header.hash == hash)
                    {
                        pending.truncate(index + 1);
                        return Ok(Continuation::Proceed);
                    }
                }
                store.rollback_to(durable_point)?;
                pending.clear();
            }
            ChainSink::Tip(sender) => {
                sender.send_replace(None);
            }
        }

        Ok(Continuation::Proceed)
    }

    fn on_tip_reached(&mut self) -> Result<Continuation, Error> {
        debug!("tip was reached");
        if self.exit_when_tip_reached {
            info!("Exiting...");
            Ok(Continuation::DropOut)
        } else {
            Ok(Continuation::Proceed)
        }
    }
}

fn get_intersect_blocks(block_store: &mut dyn BlockStore) -> Result<Vec<Point>, Error> {
    let start = Instant::now();
    debug!("get_intersect_blocks");

    /* Classic sync: Use blocks from store if available. */
    let mut chain_blocks: Vec<Point> = block_store
        .load_intersect_blocks()?
        .into_iter()
        .map(|(slot, hash)| Point::Specific(slot, hash))
        .collect();

    chain_blocks.extend(bootstrap_points());
    chain_blocks.push(Point::Origin);

    info!("get_intersect_blocks took: {:?}", start.elapsed());

    Ok(chain_blocks)
}

async fn do_chainsync(client: &mut chainsync::N2NClient, observer: &mut ChainObserver) -> Result<(), Error> {
    let mut pipeline = match &mut observer.sink {
        ChainSink::Store { store, .. } => {
            let points = get_intersect_blocks(store.as_mut())?;
            let (point, tip) = client.find_intersect(points).await?;
            let point = point.ok_or(chainsync::ClientError::IntersectionNotFound)?;
            observer.on_rollback(&point)?;
            if observer.exit_when_tip_reached && point == tip.0 {
                client.send_done().await?;
                return Ok(());
            }
            let mut pipeline = if observer.exit_when_tip_reached {
                chainsync::Pipeline::stop_at_tip(chainsync::DEFAULT_PIPELINE_WINDOW)
                    .with_min_refill(SYNC_PIPELINE_MIN_REFILL)
            } else {
                chainsync::Pipeline::follow_tip(chainsync::DEFAULT_PIPELINE_WINDOW)
                    .with_min_refill(SYNC_PIPELINE_MIN_REFILL)
            };
            pipeline.reset_after_intersect(&tip);
            pipeline
        }
        ChainSink::Tip(_) => {
            client.intersect_tip().await?;
            chainsync::Pipeline::follow_tip(1)
        }
    };

    let mut dropped_out = false;
    while let Some(next) = pipeline.next(client).await? {
        match &next {
            NextResponse::RollForward(content, tip) => {
                let (continuation, block_number) = observer.on_roll_forward(content, tip)?;
                if let Some(number) = block_number {
                    pipeline.set_local_height(number);
                }
                if matches!(continuation, Continuation::DropOut) {
                    dropped_out = true;
                    if client.in_flight() == 0 {
                        break;
                    }
                }
            }
            NextResponse::RollBackward(point, _) => {
                observer.on_rollback(point)?;
            }
            NextResponse::Await => {
                if observer.exit_when_tip_reached {
                    break;
                }
            }
        }
    }

    observer.flush()?;
    if observer.exit_when_tip_reached && !dropped_out {
        observer.on_tip_reached()?;
    }
    if client.has_agency() {
        client.send_done().await?;
    }
    Ok(())
}

// ponytail: pinned Pallas 9503f534 abort never suspends; replace this guard if abort gains an await.
// One poll aborts both plexer tasks when the owning command future is cancelled.
struct SessionCleanup {
    plexer: Option<pallas_network::multiplexer::RunningPlexer>,
    keepalive: Option<tokio::task::AbortHandle>,
}

impl SessionCleanup {
    async fn abort(&mut self) {
        if let Some(plexer) = self.plexer.take() {
            plexer.abort().await;
        }
    }
}

impl Drop for SessionCleanup {
    fn drop(&mut self) {
        if let Some(handle) = &self.keepalive {
            handle.abort();
        }
        if let Some(plexer) = self.plexer.take() {
            let abort = std::pin::pin!(plexer.abort());
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            let _ = Future::poll(abort, &mut context);
        }
    }
}

struct FinishKeepAlive {
    request: tokio::sync::oneshot::Sender<()>,
    acknowledged: tokio::sync::oneshot::Receiver<()>,
}

fn spawn_keepalive(
    mut client: keepalive::Client,
    finish_on_tip: bool,
) -> (pallas_network::facades::KeepAliveHandle, Option<FinishKeepAlive>) {
    let interval = Duration::from_secs(DEFAULT_KEEP_ALIVE_INTERVAL_SEC);
    if !finish_on_tip {
        return (KeepAliveLoop::client(client, interval).spawn(), None);
    }
    let (request, mut requested) = tokio::sync::oneshot::channel();
    let (acknowledge, acknowledged) = tokio::sync::oneshot::channel();
    let handle = tokio::spawn(async move {
        let mut ticks = tokio::time::interval(interval);
        loop {
            tokio::select! {
                _ = ticks.tick() => {
                    client.keepalive_roundtrip().await.map_err(pallas_network::facades::Error::KeepAliveClientLoop)?;
                }
                result = &mut requested => {
                    if result.is_err() {
                        return KeepAliveLoop::run_client(client, interval).await;
                    }
                    // The shared FIFO mux writes Done before this request. Its response
                    // proves Done left the queue before transport cancellation.
                    client.keepalive_roundtrip().await.map_err(pallas_network::facades::Error::KeepAliveClientLoop)?;
                    let _ = acknowledge.send(());
                    return std::future::pending().await;
                }
            }
        }
    });
    (handle, Some(FinishKeepAlive { request, acknowledged }))
}

async fn connect_peer(
    host: &str,
    port: u16,
    network_magic: u64,
    finish_on_tip: bool,
) -> Result<(PeerClient, Option<FinishKeepAlive>), Error> {
    let bearer = tokio::time::timeout(FIVE_SECS, async {
        let addresses = tokio::net::lookup_host((host, port)).await?;
        let mut last_error = std::io::Error::new(std::io::ErrorKind::NotFound, "peer resolved to no addresses");
        for address in addresses {
            match Bearer::connect_tcp(address).await {
                Ok(bearer) => return Ok::<_, std::io::Error>(bearer),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    })
    .await
    .map_err(|_| Error::Timeout("peer establishment"))??;
    let mut plexer = Plexer::new(bearer);
    let mut handshake = handshake::Client::new(plexer.subscribe_client(PROTOCOL_N2N_HANDSHAKE));
    let cs_channel = plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC);
    let bf_channel = plexer.subscribe_client(PROTOCOL_N2N_BLOCK_FETCH);
    let txsub_channel = plexer.subscribe_client(PROTOCOL_N2N_TX_SUBMISSION);
    let peersharing_channel = plexer.subscribe_client(PROTOCOL_N2N_PEER_SHARING);
    let keepalive = keepalive::Client::new(plexer.subscribe_client(PROTOCOL_N2N_KEEP_ALIVE));
    let mut cleanup = SessionCleanup {
        plexer: Some(plexer.spawn()),
        keepalive: None,
    };
    let confirmation = tokio::time::timeout(
        FIVE_SECS,
        handshake.handshake(handshake::n2n::VersionTable::v7_and_above(network_magic)),
    )
    .await;
    let result = match confirmation {
        Ok(Ok(Confirmation::Accepted(_, _))) => Ok(()),
        Ok(Ok(Confirmation::Rejected(reason))) => Err(Error::Handshake(format!("{reason:?}"))),
        Ok(Ok(Confirmation::QueryReply(_))) => Err(Error::Handshake("unexpected query reply".into())),
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err(Error::Timeout("peer handshake")),
    };
    if let Err(error) = result {
        cleanup.abort().await;
        return Err(error);
    }
    let (keepalive, finish) = spawn_keepalive(keepalive, finish_on_tip);
    Ok((
        PeerClient {
            plexer: cleanup
                .plexer
                .take()
                .ok_or_else(|| Error::Reporter("missing peer transport".into()))?,
            keepalive,
            chainsync: chainsync::Client::new(cs_channel),
            blockfetch: blockfetch::Client::new(bf_channel),
            txsubmission: txsubmission::Client::new(txsub_channel),
            peersharing: peersharing::Client::new(peersharing_channel),
        },
        finish,
    ))
}

fn retryable(error: &Error) -> bool {
    match error {
        Error::Io(_) | Error::Timeout(_) => true,
        Error::ChainSync(chainsync::ClientError::Plexer(_) | chainsync::ClientError::InvalidInbound) => true,
        Error::HandshakeProtocol(handshake::Error::Plexer(_) | handshake::Error::InvalidInbound) => true,
        Error::KeepAlive(
            keepalive::ClientError::Plexer(_)
            | keepalive::ClientError::InvalidInbound
            | keepalive::ClientError::KeepAliveCookieMismatch,
        ) => true,
        Error::Peer(
            pallas_network::facades::Error::PlexerFailure(_) | pallas_network::facades::Error::ConnectFailure(_),
        ) => true,
        Error::Peer(pallas_network::facades::Error::KeepAliveClientLoop(error)) => matches!(
            error,
            keepalive::ClientError::Plexer(_)
                | keepalive::ClientError::InvalidInbound
                | keepalive::ClientError::KeepAliveCookieMismatch
        ),
        _ => false,
    }
}

async fn stop_peer(
    mut cleanup: SessionCleanup,
    keepalive: pallas_network::facades::KeepAliveHandle,
    keepalive_consumed: bool,
    outcome: Result<(), Error>,
) -> Result<(), Error> {
    keepalive.abort();
    let stopped = if keepalive_consumed {
        Ok(())
    } else {
        match keepalive.await {
            Err(error) if error.is_cancelled() => Ok(()),
            result => keepalive_result(result),
        }
    };
    cleanup.abort().await;
    match stopped {
        Err(error) if !retryable(&error) || outcome.is_ok() => Err(error),
        _ => outcome,
    }
}

async fn chain_session(
    peer: PeerClient,
    finish: Option<FinishKeepAlive>,
    observer: &mut ChainObserver,
) -> Result<(), Error> {
    let PeerClient {
        plexer,
        mut keepalive,
        mut chainsync,
        ..
    } = peer;
    let cleanup = SessionCleanup {
        plexer: Some(plexer),
        keepalive: Some(keepalive.abort_handle()),
    };
    let mut keepalive_consumed = false;
    let mut result = tokio::select! {
        result = do_chainsync(&mut chainsync, observer) => result,
        result = &mut keepalive => {
            keepalive_consumed = true;
            keepalive_result(result)
        },
    };
    if result.is_ok() {
        if let Some(finish) = finish {
            result = async {
                finish
                    .request
                    .send(())
                    .map_err(|_| Error::Reporter("keepalive stopped before Done delivery".into()))?;
                tokio::time::timeout(FIVE_SECS, finish.acknowledged)
                    .await
                    .map_err(|_| Error::Timeout("Done delivery"))?
                    .map_err(|_| Error::Reporter("keepalive failed before Done delivery".into()))?;
                Ok(())
            }
            .await;
        }
    }
    let result = stop_peer(cleanup, keepalive, keepalive_consumed, result).await;
    observer.disconnected();
    result
}

fn keepalive_result(
    result: Result<Result<(), pallas_network::facades::Error>, tokio::task::JoinError>,
) -> Result<(), Error> {
    match result {
        Ok(Ok(())) => Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "keepalive ended",
        ))),
        Ok(Err(error)) => Err(error.into()),
        Err(error) => Err(error.into()),
    }
}

async fn chain_loop(
    observer: &mut ChainObserver,
    host: &str,
    port: u16,
    network_magic: u64,
    no_service: bool,
) -> Result<(), Error> {
    loop {
        let result = match connect_peer(host, port, network_magic, no_service).await {
            Ok((peer, finish)) => chain_session(peer, finish, observer).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(()) if no_service => return Ok(()),
            Err(error) if no_service || !retryable(&error) => return Err(error),
            Err(error) => warn!(error = %error, "Disconnected; retry in 5 secs"),
            Ok(()) => warn!("Disconnected; retry in 5 secs"),
        }
        tokio::time::sleep(FIVE_SECS).await;
    }
}

pub(crate) async fn sync(
    db: &Path,
    host: &str,
    port: u16,
    network_magic: u64,
    shelley_genesis_hash: &str,
    no_service: bool,
    use_redb: bool,
) -> Result<(), Error> {
    if hex::decode(shelley_genesis_hash).map_or(true, |hash| hash.len() != 32) {
        return Err(Error::Reporter("Shelley genesis hash must be 32-byte hex".into()));
    }
    let store: Box<dyn BlockStore + Send> = if use_redb {
        Box::new(RedbBlockStore::new(db).map_err(blockstore::Error::from)?)
    } else {
        Box::new(SqLiteBlockStore::new(db).map_err(blockstore::Error::from)?)
    };
    let mut observer = ChainObserver::new(
        ChainSink::Store {
            store,
            pending: Vec::new(),
            shelley_genesis_hash: shelley_genesis_hash.to_owned(),
        },
        no_service,
    );
    chain_loop(&mut observer, host, port, network_magic, no_service).await
}

pub(crate) async fn sendtip(
    pool_name: String,
    pool_id: String,
    host: String,
    port: u16,
    api_key: String,
    node_version: tokio::sync::watch::Receiver<String>,
    client: reqwest::Client,
) -> Result<(), Error> {
    let mut notifier = pooltool::PoolToolNotifier::new(
        pool_name,
        pool_id,
        api_key,
        node_version,
        client,
        pooltool::POOLTOOL_BASE_URL.to_owned(),
    )?;
    let (sender, receiver) = tokio::sync::watch::channel(None);
    let mut observer = ChainObserver::new(ChainSink::Tip(sender), false);
    let reporter = notifier.run(receiver);
    tokio::pin!(reporter);
    loop {
        let connection = connect_peer(&host, port, MAINNET_MAGIC, false);
        tokio::pin!(connection);
        let connection = tokio::select! {
            result = &mut connection => result,
            result = &mut reporter => {
                // Finish the bounded handshake so its running plexer is never detached.
                if let Ok((peer, _)) = connection.await {
                    let cleanup = SessionCleanup { plexer: Some(peer.plexer), keepalive: Some(peer.keepalive.abort_handle()) };
                    return stop_peer(cleanup, peer.keepalive, false, result).await;
                }
                return result;
            }
        };
        let result = match connection {
            Ok((peer, _)) => {
                let PeerClient {
                    plexer,
                    mut keepalive,
                    mut chainsync,
                    ..
                } = peer;
                let cleanup = SessionCleanup {
                    plexer: Some(plexer),
                    keepalive: Some(keepalive.abort_handle()),
                };
                let mut keepalive_consumed = false;
                let mut reporter_finished = false;
                let result = tokio::select! {
                    result = do_chainsync(&mut chainsync, &mut observer) => result,
                    result = &mut keepalive => {
                        keepalive_consumed = true;
                        keepalive_result(result)
                    },
                    result = &mut reporter => {
                        reporter_finished = true;
                        result
                    },
                };
                let result = stop_peer(cleanup, keepalive, keepalive_consumed, result).await;
                observer.disconnected();
                if reporter_finished {
                    return result;
                }
                result
            }
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            if !retryable(&error) {
                return Err(error);
            }
            warn!(error = %error, "Disconnected; retry in 5 secs");
        }
        tokio::select! {
            _ = tokio::time::sleep(FIVE_SECS) => {},
            result = &mut reporter => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nodeclient::blockstore::tests::{header, Fixture};

    #[tokio::test]
    async fn teardown_preserves_keepalive_failures_and_ignores_its_own_cancellation() {
        let panic_task = tokio::spawn(async {
            panic!("injected keepalive task failure");
            #[allow(unreachable_code)]
            Ok::<(), pallas_network::facades::Error>(())
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !panic_task.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let cleanup = SessionCleanup {
            plexer: None,
            keepalive: Some(panic_task.abort_handle()),
        };
        let transport_error = Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "peer closed",
        )));
        assert!(
            matches!(stop_peer(cleanup, panic_task, false, transport_error).await, Err(Error::Task(error)) if error.is_panic())
        );

        let failed_task = tokio::spawn(async {
            Err(pallas_network::facades::Error::KeepAliveClientLoop(
                keepalive::ClientError::AgencyIsOurs,
            ))
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !failed_task.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let cleanup = SessionCleanup {
            plexer: None,
            keepalive: Some(failed_task.abort_handle()),
        };
        assert!(matches!(
            stop_peer(cleanup, failed_task, false, Ok(())).await,
            Err(Error::Peer(_))
        ));

        let running_task = tokio::spawn(std::future::pending::<Result<(), pallas_network::facades::Error>>());
        let cleanup = SessionCleanup {
            plexer: None,
            keepalive: Some(running_task.abort_handle()),
        };
        assert!(stop_peer(cleanup, running_task, false, Ok(())).await.is_ok());
    }

    #[test]
    fn transport_failures_retry_but_local_protocol_configuration_errors_do_not() {
        assert!(retryable(&Error::Timeout("peer handshake")));
        assert!(retryable(&Error::ChainSync(chainsync::ClientError::InvalidInbound)));
        assert!(retryable(&Error::HandshakeProtocol(handshake::Error::InvalidInbound)));
        for error in [
            chainsync::ClientError::AgencyIsOurs,
            chainsync::ClientError::AgencyIsTheirs,
            chainsync::ClientError::InvalidOutbound,
            chainsync::ClientError::IntersectionNotFound,
        ] {
            assert!(!retryable(&Error::ChainSync(error)));
        }
        assert!(!retryable(&Error::Handshake("refused".into())));
        assert!(!retryable(&Error::Reporter("invalid configuration".into())));
    }

    #[test]
    fn tip_updates_replace_and_rollback_disconnect_invalidate() {
        let (sender, receiver) = tokio::sync::watch::channel(None);
        let mut observer = ChainObserver::new(ChainSink::Tip(sender), false);
        for number in 1..=10_000 {
            observer
                .on_header(header(number, number, 1, 0), &Tip(Point::Origin, 20_000))
                .unwrap();
        }
        assert_eq!(receiver.borrow().as_ref().unwrap().block_number, 10_000);
        observer.on_rollback(&Point::Origin).unwrap();
        assert!(receiver.borrow().is_none());
        observer.on_header(header(1, 1, 1, 0), &Tip(Point::Origin, 2)).unwrap();
        observer.disconnected();
        assert!(receiver.borrow().is_none());
    }

    #[test]
    fn store_batch_commits_at_1024_without_reaching_tip() {
        let fixture = Fixture::new();
        let store = SqLiteBlockStore::new(&fixture.0.join("chain.db")).unwrap();
        let mut observer = ChainObserver::new(
            ChainSink::Store {
                store: Box::new(store),
                pending: Vec::new(),
                shelley_genesis_hash: "00".repeat(32),
            },
            false,
        );
        observer.last_log_time = Instant::now();
        for number in 1..=1024 {
            observer
                .on_header(
                    header(number, number * 10, 1, if number == 1 { 0 } else { 1 }),
                    &Tip(Point::Origin, 2000),
                )
                .unwrap();
        }
        if let ChainSink::Store { store, pending, .. } = &mut observer.sink {
            assert!(pending.is_empty());
            assert_eq!(store.get_tip_slot_number().unwrap(), 10240);
        } else {
            panic!("expected store sink");
        }
    }

    #[test]
    fn pending_rollback_preserves_durable_prefix_and_errors_preserve_pending() {
        let fixture = Fixture::new();
        let mut store = SqLiteBlockStore::new(&fixture.0.join("chain.db")).unwrap();
        store.save_block(&[header(1, 10, 1, 0)], &"00".repeat(32)).unwrap();
        let mut observer = ChainObserver::new(
            ChainSink::Store {
                store: Box::new(store),
                pending: vec![header(2, 20, 2, 1), header(3, 30, 3, 2)],
                shelley_genesis_hash: "00".repeat(32),
            },
            false,
        );
        observer.on_rollback(&Point::Specific(20, vec![2; 32])).unwrap();
        if let ChainSink::Store { store, pending, .. } = &mut observer.sink {
            assert_eq!(pending.iter().map(|h| h.slot_number).collect::<Vec<_>>(), vec![20]);
            assert_eq!(store.get_tip_slot_number().unwrap(), 10);
        }
        assert!(observer.on_rollback(&Point::Specific(20, vec![99; 32])).is_err());
        if let ChainSink::Store { pending, .. } = &observer.sink {
            assert_eq!(pending[0].hash, vec![2; 32]);
        }
        observer.on_rollback(&Point::Specific(10, vec![1; 32])).unwrap();
        if let ChainSink::Store { store, pending, .. } = &mut observer.sink {
            assert!(pending.is_empty());
            assert_eq!(store.get_tip_slot_number().unwrap(), 10);
        }
    }

    #[test]
    fn exact_bootstrap_points_rollback_to_origin() {
        let expected = [
            (
                4492799,
                "f8084c61b6a238acec985b59310b6ecec49c0ab8352249afd7268da5cff2a457",
            ),
            (
                1598399,
                "7e16781b40ebf8b6da18f7b5e8ade855d6738095ef2f1c58c77e88b6e45997a4",
            ),
            (719, "e5400faf19e712ebc5ff5b4b44cecb2b140d1cca25a011e36a91d89e97f53e2e"),
            (359, "87882b6778a831d0f19f03ee3fb5e95081afa835976abc1b8dd6f7b65421a816"),
        ];
        for (slot, hash) in expected {
            let point = Point::Specific(slot, hex::decode(hash).unwrap());
            assert!(is_bootstrap_point(&point));
            assert!(!is_bootstrap_point(&Point::Specific(slot, vec![99; 32])));
            let fixture = Fixture::new();
            let mut store = SqLiteBlockStore::new(&fixture.0.join("chain.db")).unwrap();
            store.save_block(&[header(1, 10, 1, 0)], &"00".repeat(32)).unwrap();
            let mut observer = ChainObserver::new(
                ChainSink::Store {
                    store: Box::new(store),
                    pending: vec![header(2, 20, 2, 1)],
                    shelley_genesis_hash: "00".repeat(32),
                },
                false,
            );
            observer.on_rollback(&point).unwrap();
            if let ChainSink::Store { store, pending, .. } = &mut observer.sink {
                assert!(pending.is_empty());
                assert_eq!(store.get_tip_slot_number().unwrap(), 0);
            }
        }
    }

    #[tokio::test]
    async fn returned_intersection_rolls_back_before_request_next() {
        for redb in [false, true] {
            let fixture = Fixture::new();
            let path = fixture.0.join("chain.db");
            let mut store: Box<dyn BlockStore + Send> = if redb {
                Box::new(RedbBlockStore::new(&path).unwrap())
            } else {
                Box::new(SqLiteBlockStore::new(&path).unwrap())
            };
            store
                .save_block(
                    &[header(1, 10, 1, 0), header(2, 20, 2, 1), header(3, 100, 3, 2)],
                    &"00".repeat(32),
                )
                .unwrap();
            let mut observer = ChainObserver::new(
                ChainSink::Store {
                    store,
                    pending: Vec::new(),
                    shelley_genesis_hash: "00".repeat(32),
                },
                false,
            );
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (client_bearer, server_bearer) = tokio::join!(
                Bearer::connect_tcp(listener.local_addr().unwrap()),
                Bearer::accept_tcp(&listener)
            );
            let mut client_plexer = Plexer::new(client_bearer.unwrap());
            let mut client = chainsync::Client::new(client_plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC));
            let client_plexer = client_plexer.spawn();
            let mut server_plexer = Plexer::new(server_bearer.unwrap().0);
            let mut server =
                chainsync::Server::<HeaderContent>::new(server_plexer.subscribe_server(PROTOCOL_N2N_CHAIN_SYNC));
            let server_plexer = server_plexer.spawn();
            let server_future = async {
                assert!(matches!(
                    server.recv_while_idle().await.unwrap(),
                    Some(chainsync::ClientRequest::Intersect(_))
                ));
                server
                    .send_intersect_found(
                        Point::Specific(20, vec![2; 32]),
                        Tip(Point::Specific(100, vec![3; 32]), 3),
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    server.recv_while_idle().await.unwrap(),
                    Some(chainsync::ClientRequest::RequestNext)
                ));
            };
            {
                let driver = do_chainsync(&mut client, &mut observer);
                tokio::pin!(driver);
                tokio::select! {
                    result = &mut driver => panic!("driver ended before peer stalled: {result:?}"),
                    result = tokio::time::timeout(Duration::from_secs(3), server_future) => result.unwrap(),
                }
            }
            client_plexer.abort().await;
            server_plexer.abort().await;
            drop(observer);
            let mut reopened: Box<dyn BlockStore + Send> = if redb {
                Box::new(RedbBlockStore::new(&path).unwrap())
            } else {
                Box::new(SqLiteBlockStore::new(&path).unwrap())
            };
            assert_eq!(reopened.get_tip_slot_number().unwrap(), 20);
            assert!(
                reopened
                    .find_block_by_hash(&hex::encode([3; 32]))
                    .unwrap()
                    .unwrap()
                    .orphaned
            );
        }
    }

    fn legacy_get_intersect_blocks(block_store: &mut dyn BlockStore) -> Vec<Point> {
        let mut chain_blocks = Vec::new();
        let blocks = block_store.load_blocks().unwrap();
        for (i, (slot, hash)) in blocks.iter().enumerate() {
            if i == 0 || i.is_power_of_two() {
                chain_blocks.push(Point::Specific(*slot, hash.clone()));
            }
        }
        chain_blocks.extend(bootstrap_points());
        chain_blocks.push(Point::Origin);
        chain_blocks
    }

    fn numbered_header(number: u64, slot: u64, prev_hash: Vec<u8>) -> BlockHeader {
        let mut hash = vec![0u8; 32];
        hash[24..].copy_from_slice(&number.to_be_bytes());
        let mut hdr = header(number, slot, 1, 0);
        hdr.hash = hash;
        hdr.prev_hash = prev_hash;
        hdr
    }

    #[test]
    fn get_intersect_blocks_matches_legacy_across_empty_post_genesis_and_forked_stores() {
        let genesis = "00".repeat(32);
        for use_redb in [false, true] {
            let fixture = Fixture::new();
            let path = fixture.0.join(if use_redb { "intersect.redb" } else { "intersect.db" });
            let mut store: Box<dyn BlockStore + Send> = if use_redb {
                Box::new(RedbBlockStore::new(&path).unwrap())
            } else {
                Box::new(SqLiteBlockStore::new(&path).unwrap())
            };

            // 1. Empty store
            let empty_points = get_intersect_blocks(store.as_mut()).unwrap();
            assert_eq!(empty_points, legacy_get_intersect_blocks(store.as_mut()));
            assert_eq!(empty_points.len(), 5);
            assert_eq!(empty_points.last(), Some(&Point::Origin));

            // 2. Post-genesis single block and multi-block chain (starting at block 4,500,000)
            let mut batch = Vec::new();
            let mut prev = vec![0xaa; 32];
            for offset in 0..65u64 {
                let b = numbered_header(4_500_000 + offset, 10_000_000 + offset * 20, prev);
                prev = b.hash.clone();
                batch.push(b);
            }
            store.save_block(&batch[..1], &genesis).unwrap();
            assert_eq!(
                get_intersect_blocks(store.as_mut()).unwrap(),
                legacy_get_intersect_blocks(store.as_mut())
            );
            store.save_block(&batch[1..5], &genesis).unwrap();
            assert_eq!(
                get_intersect_blocks(store.as_mut()).unwrap(),
                legacy_get_intersect_blocks(store.as_mut())
            );
            store.save_block(&batch[5..], &genesis).unwrap();
            assert_eq!(
                get_intersect_blocks(store.as_mut()).unwrap(),
                legacy_get_intersect_blocks(store.as_mut())
            );

            // 3. Fork replacement with shorter suffix (replace from 4_500_020..=4_500_025, orphaning 4_500_026..=4_500_064)
            let mut fork_batch = Vec::new();
            let mut fork_prev = batch[19].hash.clone();
            for offset in 20..=25u64 {
                let mut b = numbered_header(4_500_000 + offset, 10_000_000 + offset * 20 + 7, fork_prev);
                b.hash[0] = 0xfe;
                fork_prev = b.hash.clone();
                fork_batch.push(b);
            }
            store.save_block(&fork_batch, &genesis).unwrap();
            assert_eq!(
                get_intersect_blocks(store.as_mut()).unwrap(),
                legacy_get_intersect_blocks(store.as_mut())
            );

            // 4. Explicit rollback to Specific point and then to Origin
            let rollback_target = Point::Specific(fork_batch[2].slot_number, fork_batch[2].hash.clone());
            store.rollback_to(&rollback_target).unwrap();
            assert_eq!(
                get_intersect_blocks(store.as_mut()).unwrap(),
                legacy_get_intersect_blocks(store.as_mut())
            );

            store.rollback_to(&Point::Origin).unwrap();
            assert_eq!(
                get_intersect_blocks(store.as_mut()).unwrap(),
                legacy_get_intersect_blocks(store.as_mut())
            );
        }
    }

    #[test]
    fn get_intersect_blocks_matches_legacy_on_300k_stores() {
        const BLOCKS: u64 = 300_000;
        for use_redb in [false, true] {
            let fixture = Fixture::new();
            let path = fixture.0.join(if use_redb { "chain300k.redb" } else { "chain300k.db" });
            let mut store: Box<dyn BlockStore + Send> = if use_redb {
                let mut redb = RedbBlockStore::new(&path).unwrap();
                redb.seed_active_chain_for_test(BLOCKS);
                Box::new(redb)
            } else {
                let mut sqlite = SqLiteBlockStore::new(&path).unwrap();
                sqlite.seed_active_chain_for_test(BLOCKS);
                Box::new(sqlite)
            };

            let points = get_intersect_blocks(store.as_mut()).unwrap();
            let legacy = legacy_get_intersect_blocks(store.as_mut());
            assert_eq!(points, legacy);
            // 20 active Point::Specific + 4 BOOTSTRAP_POINTS + Point::Origin = 25 points
            assert_eq!(points.len(), 25);
            for (idx, &offset) in blockstore::INTERSECT_BLOCK_OFFSETS.iter().enumerate() {
                let expected_number = BLOCKS - offset;
                let mut expected_hash = vec![0u8; 32];
                expected_hash[24..].copy_from_slice(&expected_number.to_be_bytes());
                assert_eq!(points[idx], Point::Specific(expected_number * 20, expected_hash));
            }
            assert_eq!(&points[20..24], bootstrap_points().as_slice());
            assert_eq!(points[24], Point::Origin);
        }
    }

    #[derive(Clone)]
    struct TestLogWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for TestLogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| std::io::Error::other("log lock poisoned"))?
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn with_captured_logs<T>(f: impl FnOnce() -> T) -> (T, String) {
        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = TestLogWriter(logs.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();
        let output = tracing::subscriber::with_default(subscriber, f);
        let captured = String::from_utf8(
            logs.lock()
                .map_or_else(|poison| poison.into_inner().clone(), |buf| buf.clone()),
        )
        .unwrap();
        (output, captured)
    }

    fn encode_shelley_header(prev_hash: Option<[u8; 32]>) -> Vec<u8> {
        let mut cbor = Vec::new();
        let mut encoder = minicbor::Encoder::new(&mut cbor);
        encoder.array(2).unwrap();
        encoder.array(15).unwrap();
        encoder.u64(42).unwrap();
        encoder.u64(4200).unwrap();
        match prev_hash {
            Some(prev) => {
                encoder.bytes(&prev).unwrap();
            }
            None => {
                encoder.null().unwrap();
            }
        }
        encoder.bytes(&[0x11; 32]).unwrap();
        encoder.bytes(&[0x22; 32]).unwrap();
        encoder.array(2).unwrap();
        encoder.bytes(&[0x33; 64]).unwrap();
        encoder.bytes(&[0x44; 80]).unwrap();
        encoder.array(2).unwrap();
        encoder.bytes(&[0x55; 64]).unwrap();
        encoder.bytes(&[0x66; 80]).unwrap();
        encoder.u64(1024).unwrap();
        encoder.bytes(&[0x77; 32]).unwrap();
        encoder.bytes(&[0x88; 32]).unwrap();
        encoder.u64(7).unwrap();
        encoder.u64(99).unwrap();
        encoder.bytes(&[0x99; 64]).unwrap();
        encoder.u64(6).unwrap();
        encoder.u64(2).unwrap();
        encoder.bytes(&[0xaa; 448]).unwrap();
        cbor
    }

    fn encode_babbage_header(prev_hash: Option<[u8; 32]>) -> Vec<u8> {
        let mut cbor = Vec::new();
        let mut encoder = minicbor::Encoder::new(&mut cbor);
        encoder.array(2).unwrap();
        encoder.array(10).unwrap();
        encoder.u64(84).unwrap();
        encoder.u64(8400).unwrap();
        match prev_hash {
            Some(prev) => {
                encoder.bytes(&prev).unwrap();
            }
            None => {
                encoder.null().unwrap();
            }
        }
        encoder.bytes(&[0x21; 32]).unwrap();
        encoder.bytes(&[0x23; 32]).unwrap();
        encoder.array(2).unwrap();
        encoder.bytes(&[0x34; 64]).unwrap();
        encoder.bytes(&[0x45; 80]).unwrap();
        encoder.u64(2048).unwrap();
        encoder.bytes(&[0x56; 32]).unwrap();
        encoder.array(4).unwrap();
        encoder.bytes(&[0x67; 32]).unwrap();
        encoder.u64(12).unwrap();
        encoder.u64(140).unwrap();
        encoder.bytes(&[0x78; 64]).unwrap();
        encoder.array(2).unwrap();
        encoder.u64(9).unwrap();
        encoder.u64(1).unwrap();
        encoder.bytes(&[0xbb; 448]).unwrap();
        cbor
    }

    fn encode_byron_header() -> Vec<u8> {
        let mut cbor = Vec::new();
        let mut encoder = minicbor::Encoder::new(&mut cbor);
        encoder.array(5).unwrap();
        encoder.u32(764_824_073).unwrap();
        encoder.bytes(&[0x01; 32]).unwrap();
        encoder.array(4).unwrap();
        encoder.array(3).unwrap();
        encoder.u32(0).unwrap();
        encoder.bytes(&[0x02; 32]).unwrap();
        encoder.bytes(&[0x03; 32]).unwrap();
        encoder.array(2).unwrap();
        encoder.u8(3).unwrap();
        encoder.bytes(&[0x04; 32]).unwrap();
        encoder.bytes(&[0x05; 32]).unwrap();
        encoder.bytes(&[0x06; 32]).unwrap();
        encoder.array(4).unwrap();
        encoder.array(2).unwrap();
        encoder.u64(1).unwrap();
        encoder.u64(2).unwrap();
        encoder.bytes(&[0x07; 64]).unwrap();
        encoder.array(1).unwrap();
        encoder.u64(10).unwrap();
        encoder.array(2).unwrap();
        encoder.u8(0).unwrap();
        encoder.bytes(&[0x08; 64]).unwrap();
        encoder.array(4).unwrap();
        encoder.array(3).unwrap();
        encoder.u16(1).unwrap();
        encoder.u16(0).unwrap();
        encoder.u8(0).unwrap();
        encoder.array(2).unwrap();
        encoder.str("cardano-sl").unwrap();
        encoder.u32(1).unwrap();
        encoder.map(0).unwrap();
        encoder.bytes(&[0x09; 32]).unwrap();
        cbor
    }

    #[test]
    fn on_roll_forward_populates_all_shelley_compatible_fields_and_prev_hash_variants() {
        with_captured_logs(|| {
            for variant in 1..=4 {
                for prev_hash in [Some([0x10; 32]), None] {
                    let cbor = encode_shelley_header(prev_hash);
                    let content = HeaderContent {
                        variant,
                        byron_prefix: None,
                        cbor: cbor.clone(),
                    };
                    let (sender, receiver) = tokio::sync::watch::channel(None);
                    let mut observer = ChainObserver::new(ChainSink::Tip(sender), true);

                    let (continuation, block_number) =
                        observer.on_roll_forward(&content, &Tip(Point::Origin, 100)).unwrap();
                    assert_eq!(continuation, Continuation::Proceed);
                    assert_eq!(block_number, Some(42));

                    let actual = receiver.borrow().clone().expect("expected Shelley BlockHeader");
                    let expected = BlockHeader {
                        block_number: 42,
                        slot_number: 4200,
                        hash: pallas_crypto::hash::Hasher::<256>::hash(&cbor).to_vec(),
                        prev_hash: prev_hash.map_or_else(Vec::new, |prev| prev.to_vec()),
                        node_vkey: vec![0x11; 32],
                        node_vrf_vkey: vec![0x22; 32],
                        block_vrf_0: vec![],
                        block_vrf_1: vec![],
                        eta_vrf_0: vec![0x33; 64],
                        eta_vrf_1: vec![0x44; 80],
                        leader_vrf_0: vec![0x55; 64],
                        leader_vrf_1: vec![0x66; 80],
                        block_size: 1024,
                        block_body_hash: vec![0x77; 32],
                        pool_opcert: vec![0x88; 32],
                        unknown_0: 7,
                        unknown_1: 99,
                        unknown_2: vec![0x99; 64],
                        protocol_major_version: 6,
                        protocol_minor_version: 2,
                    };
                    assert_eq!(actual, expected);

                    let (at_tip, at_tip_block) = observer.on_roll_forward(&content, &Tip(Point::Origin, 42)).unwrap();
                    assert_eq!(at_tip, Continuation::DropOut);
                    assert_eq!(at_tip_block, Some(42));
                }
            }
        });
    }

    #[test]
    fn on_roll_forward_populates_all_babbage_compatible_fields_and_prev_hash_variants() {
        with_captured_logs(|| {
            let vrf_0 = [0x34; 64];
            let expected_eta_vrf_0 =
                pallas_crypto::hash::Hasher::<256>::hash(&[b"N".as_slice(), &vrf_0].concat()).to_vec();
            let expected_leader_vrf_0 =
                pallas_crypto::hash::Hasher::<256>::hash(&[b"L".as_slice(), &vrf_0].concat()).to_vec();

            for variant in [5, 6] {
                for prev_hash in [Some([0x20; 32]), None] {
                    let cbor = encode_babbage_header(prev_hash);
                    let content = HeaderContent {
                        variant,
                        byron_prefix: None,
                        cbor: cbor.clone(),
                    };
                    let (sender, receiver) = tokio::sync::watch::channel(None);
                    let mut observer = ChainObserver::new(ChainSink::Tip(sender), false);

                    let (continuation, block_number) =
                        observer.on_roll_forward(&content, &Tip(Point::Origin, 100)).unwrap();
                    assert_eq!(continuation, Continuation::Proceed);
                    assert_eq!(block_number, Some(84));

                    let actual = receiver.borrow().clone().expect("expected Babbage BlockHeader");
                    let expected = BlockHeader {
                        block_number: 84,
                        slot_number: 8400,
                        hash: pallas_crypto::hash::Hasher::<256>::hash(&cbor).to_vec(),
                        prev_hash: prev_hash.map_or_else(Vec::new, |prev| prev.to_vec()),
                        node_vkey: vec![0x21; 32],
                        node_vrf_vkey: vec![0x23; 32],
                        block_vrf_0: vrf_0.to_vec(),
                        block_vrf_1: vec![0x45; 80],
                        eta_vrf_0: expected_eta_vrf_0.clone(),
                        eta_vrf_1: vec![],
                        leader_vrf_0: expected_leader_vrf_0.clone(),
                        leader_vrf_1: vec![],
                        block_size: 2048,
                        block_body_hash: vec![0x56; 32],
                        pool_opcert: vec![0x67; 32],
                        unknown_0: 12,
                        unknown_1: 140,
                        unknown_2: vec![0x78; 64],
                        protocol_major_version: 9,
                        protocol_minor_version: 1,
                    };
                    assert_eq!(actual, expected);
                }
            }
        });
    }

    #[test]
    fn on_roll_forward_skips_byron_prefix_and_rejects_decoded_byron_variant_zero() {
        let ((), logs) = with_captured_logs(|| {
            let (sender, receiver) = tokio::sync::watch::channel(None);
            let mut observer = ChainObserver::new(ChainSink::Tip(sender), false);

            let prefixed_byron = HeaderContent {
                variant: 0,
                byron_prefix: Some((1, 42)),
                cbor: vec![0xff],
            };
            let (continuation, block_number) = observer
                .on_roll_forward(&prefixed_byron, &Tip(Point::Origin, 100))
                .unwrap();
            assert_eq!(continuation, Continuation::Proceed);
            assert_eq!(block_number, None);
            assert!(receiver.borrow().is_none());

            let byron_cbor = encode_byron_header();
            assert!(matches!(
                MultiEraHeader::decode(0, None, &byron_cbor).unwrap(),
                MultiEraHeader::Byron(_)
            ));
            let decoded_byron = HeaderContent {
                variant: 0,
                byron_prefix: None,
                cbor: byron_cbor,
            };
            let err = observer
                .on_roll_forward(&decoded_byron, &Tip(Point::Origin, 100))
                .unwrap_err();
            assert!(matches!(
                err,
                Error::PallasTraverse(pallas_traverse::Error::InvalidEra(pallas_traverse::Era::Byron))
            ));
            assert!(receiver.borrow().is_none());
        });
        assert!(logs.contains("skipping byron block!"), "unexpected logs: {logs}");
    }

    #[derive(Clone)]
    struct WireHeader {
        content: HeaderContent,
        point: Point,
        hash: Vec<u8>,
        slot: u64,
    }

    fn encoded_shelley_chain(count: u64) -> Vec<WireHeader> {
        let mut chain = Vec::with_capacity(count as usize);
        let mut prev = [0u8; 32];
        for number in 1..=count {
            let slot = number * 20;
            let mut e = minicbor::Encoder::new(Vec::new());
            e.array(2)
                .unwrap()
                .array(15)
                .unwrap()
                .u64(number)
                .unwrap()
                .u64(slot)
                .unwrap()
                .bytes(&prev)
                .unwrap()
                .bytes(&[11; 32])
                .unwrap()
                .bytes(&[12; 32])
                .unwrap();
            for marker in [number as u8, number.wrapping_add(10) as u8] {
                e.array(2)
                    .unwrap()
                    .bytes(&[marker; 64])
                    .unwrap()
                    .bytes(&[marker; 80])
                    .unwrap();
            }
            e.u64(1)
                .unwrap()
                .bytes(&[13; 32])
                .unwrap()
                .bytes(&[14; 32])
                .unwrap()
                .u64(0)
                .unwrap()
                .u64(0)
                .unwrap()
                .bytes(&[15; 64])
                .unwrap()
                .u64(2)
                .unwrap()
                .u64(0)
                .unwrap()
                .bytes(&[16; 448])
                .unwrap();
            let cbor = e.into_writer();
            let hash = MultiEraHeader::decode(1, None, &cbor).unwrap().hash().to_vec();
            prev.copy_from_slice(&hash);
            chain.push(WireHeader {
                content: HeaderContent {
                    variant: 1,
                    byron_prefix: None,
                    cbor,
                },
                point: Point::Specific(slot, hash.clone()),
                hash,
                slot,
            });
        }
        chain
    }

    async fn spawn_delay_proxy(
        upstream: std::net::SocketAddr,
        rtt: Duration,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let one_way = rtt / 2;
        let handle = tokio::spawn(async move {
            let Ok((client, _)) = listener.accept().await else {
                return;
            };
            let _ = client.set_nodelay(true);
            let Ok(server) = tokio::net::TcpStream::connect(upstream).await else {
                return;
            };
            let _ = server.set_nodelay(true);
            let (c_read, c_write) = client.into_split();
            let (s_read, s_write) = server.into_split();

            async fn forward(
                mut reader: tokio::net::tcp::OwnedReadHalf,
                mut writer: tokio::net::tcp::OwnedWriteHalf,
                delay: Duration,
            ) {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
                let reader_task = tokio::spawn(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    loop {
                        match reader.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if tx
                                    .send((tokio::time::Instant::now() + delay, buf[..n].to_vec()))
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                });
                while let Some((deliver_at, data)) = rx.recv().await {
                    if !delay.is_zero() {
                        tokio::time::sleep_until(deliver_at).await;
                    }
                    if writer.write_all(&data).await.is_err() {
                        break;
                    }
                }
                let _ = writer.shutdown().await;
                reader_task.abort();
            }

            let _ = tokio::join!(forward(c_read, s_write, one_way), forward(s_read, c_write, one_way));
        });
        (local_addr, handle)
    }

    #[tokio::test]
    async fn stop_at_tip_pipelines_catchup_and_sends_done_without_overshoot() {
        let headers = encoded_shelley_chain(150);
        for use_redb in [false, true] {
            let fixture = Fixture::new();
            let path = fixture.0.join(if use_redb { "pipelined.redb" } else { "pipelined.db" });
            let store: Box<dyn BlockStore + Send> = if use_redb {
                Box::new(RedbBlockStore::new(&path).unwrap())
            } else {
                Box::new(SqLiteBlockStore::new(&path).unwrap())
            };
            let mut observer = ChainObserver::new(
                ChainSink::Store {
                    store,
                    pending: Vec::new(),
                    shelley_genesis_hash: "00".repeat(32),
                },
                true,
            );

            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (client_bearer, server_bearer) = tokio::join!(
                Bearer::connect_tcp(listener.local_addr().unwrap()),
                Bearer::accept_tcp(&listener)
            );
            let mut client_plexer = Plexer::new(client_bearer.unwrap());
            let mut client = chainsync::Client::new(client_plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC));
            let client_plexer = client_plexer.spawn();

            let mut server_plexer = Plexer::new(server_bearer.unwrap().0);
            let server_channel = server_plexer.subscribe_server(PROTOCOL_N2N_CHAIN_SYNC);
            let server_plexer = server_plexer.spawn();

            let server_headers = headers.clone();
            let server_task = tokio::spawn(async move {
                let tip = Tip(
                    server_headers.last().unwrap().point.clone(),
                    server_headers.len() as u64,
                );
                let mut buf = pallas_network::multiplexer::ChannelBuffer::new(server_channel);
                let msg: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                assert!(matches!(msg, chainsync::Message::FindIntersect(_)));
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::IntersectFound(
                    Point::Origin,
                    tip.clone(),
                ))
                .await
                .unwrap();

                // Probe request #1 -> RollBackward(Origin, tip)
                let msg: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                assert!(matches!(msg, chainsync::Message::RequestNext));
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::RollBackward(
                    Point::Origin,
                    tip.clone(),
                ))
                .await
                .unwrap();

                // Probe request #2 -> first RollForward establishes local_height = 1
                let msg: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                assert!(matches!(msg, chainsync::Message::RequestNext));
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::RollForward(
                    server_headers[0].content.clone(),
                    tip.clone(),
                ))
                .await
                .unwrap();

                // Client should now pipeline a window burst before receiving header #2!
                let mut queued = 0usize;
                while queued < 32 {
                    let msg: chainsync::Message<HeaderContent> =
                        tokio::time::timeout(Duration::from_secs(2), buf.recv_full_msg())
                            .await
                            .expect("expected pipelined RequestNext burst")
                            .unwrap();
                    assert!(matches!(msg, chainsync::Message::RequestNext));
                    queued += 1;
                }
                let max_queued = queued;

                for hdr in &server_headers[1..] {
                    if queued == 0 {
                        let msg: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                        assert!(matches!(msg, chainsync::Message::RequestNext));
                    } else {
                        queued -= 1;
                    }
                    buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::RollForward(
                        hdr.content.clone(),
                        tip.clone(),
                    ))
                    .await
                    .unwrap();
                }

                let done: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                assert!(matches!(done, chainsync::Message::Done));
                max_queued
            });

            do_chainsync(&mut client, &mut observer).await.unwrap();
            assert_eq!(client.in_flight(), 0);
            let max_queued = server_task.await.unwrap();
            assert!(max_queued >= 32, "expected pipelined burst >= 32, got {max_queued}");

            client_plexer.abort().await;
            server_plexer.abort().await;
            drop(observer);

            let mut reopened: Box<dyn BlockStore + Send> = if use_redb {
                Box::new(RedbBlockStore::new(&path).unwrap())
            } else {
                Box::new(SqLiteBlockStore::new(&path).unwrap())
            };
            assert_eq!(reopened.get_tip_slot_number().unwrap(), headers.last().unwrap().slot);
            assert!(reopened
                .find_block_by_hash(&hex::encode(&headers.last().unwrap().hash))
                .unwrap()
                .is_some());
        }
    }

    #[tokio::test]
    async fn stop_at_tip_flushes_pending_and_exits_cleanly_on_mid_flight_tip_shrink() {
        let headers = encoded_shelley_chain(20);
        for shrink_via_rollback in [false, true] {
            let fixture = Fixture::new();
            let path = fixture.0.join("shrink.db");
            let store = Box::new(SqLiteBlockStore::new(&path).unwrap());
            let mut observer = ChainObserver::new(
                ChainSink::Store {
                    store,
                    pending: Vec::new(),
                    shelley_genesis_hash: "00".repeat(32),
                },
                true,
            );
            // Suppress periodic 5s flush so headers 1..5 stay in `pending` until tip completion.
            observer.last_log_time = Instant::now();

            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (client_bearer, server_bearer) = tokio::join!(
                Bearer::connect_tcp(listener.local_addr().unwrap()),
                Bearer::accept_tcp(&listener)
            );
            let mut client_plexer = Plexer::new(client_bearer.unwrap());
            let mut client = chainsync::Client::new(client_plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC));
            let client_plexer = client_plexer.spawn();
            let mut server_plexer = Plexer::new(server_bearer.unwrap().0);
            let mut server =
                chainsync::Server::<HeaderContent>::new(server_plexer.subscribe_server(PROTOCOL_N2N_CHAIN_SYNC));
            let server_plexer = server_plexer.spawn();

            let server_headers = headers.clone();
            let server_task = tokio::spawn(async move {
                let initial_tip = Tip(server_headers[19].point.clone(), 20);
                let shrunken_tip = Tip(server_headers[4].point.clone(), 5);

                assert!(matches!(
                    server.recv_while_idle().await.unwrap(),
                    Some(chainsync::ClientRequest::Intersect(_))
                ));
                server
                    .send_intersect_found(Point::Origin, initial_tip.clone())
                    .await
                    .unwrap();

                assert!(matches!(
                    server.recv_while_idle().await.unwrap(),
                    Some(chainsync::ClientRequest::RequestNext)
                ));
                server
                    .send_roll_backward(Point::Origin, initial_tip.clone())
                    .await
                    .unwrap();

                if shrink_via_rollback {
                    for hdr in &server_headers[..6] {
                        assert!(matches!(
                            server.recv_while_idle().await.unwrap(),
                            Some(chainsync::ClientRequest::RequestNext)
                        ));
                        server
                            .send_roll_forward(hdr.content.clone(), initial_tip.clone())
                            .await
                            .unwrap();
                    }
                    // Peer rolls back its chain to block 5 (which is now tip) while extra requests remain queued.
                    assert!(matches!(
                        server.recv_while_idle().await.unwrap(),
                        Some(chainsync::ClientRequest::RequestNext)
                    ));
                    server
                        .send_roll_backward(server_headers[4].point.clone(), shrunken_tip)
                        .await
                        .unwrap();
                    assert!(matches!(
                        server.recv_while_idle().await.unwrap(),
                        Some(chainsync::ClientRequest::RequestNext)
                    ));
                    server.send_await_reply().await.unwrap();
                } else {
                    for hdr in &server_headers[..4] {
                        assert!(matches!(
                            server.recv_while_idle().await.unwrap(),
                            Some(chainsync::ClientRequest::RequestNext)
                        ));
                        server
                            .send_roll_forward(hdr.content.clone(), initial_tip.clone())
                            .await
                            .unwrap();
                    }
                    assert!(matches!(
                        server.recv_while_idle().await.unwrap(),
                        Some(chainsync::ClientRequest::RequestNext)
                    ));
                    server
                        .send_roll_forward(server_headers[4].content.clone(), shrunken_tip)
                        .await
                        .unwrap();
                    assert!(matches!(
                        server.recv_while_idle().await.unwrap(),
                        Some(chainsync::ClientRequest::RequestNext)
                    ));
                    server.send_await_reply().await.unwrap();
                }
            });

            tokio::time::timeout(Duration::from_secs(3), do_chainsync(&mut client, &mut observer))
                .await
                .expect("do_chainsync must not hang on stationary shrunken tip")
                .unwrap();
            server_task.await.unwrap();
            client_plexer.abort().await;
            server_plexer.abort().await;
            observer.disconnected();
            drop(observer);

            let mut reopened = SqLiteBlockStore::new(&path).unwrap();
            assert_eq!(reopened.get_tip_slot_number().unwrap(), headers[4].slot);
        }
    }

    #[tokio::test]
    async fn follow_tip_tapers_to_one_at_tip_and_sendtip_keeps_single_request_in_flight() {
        let headers = encoded_shelley_chain(40);

        // 1. Continuous store sync (`FollowTip` with window 64) pipelines catch-up and tapers to 1 at tip.
        {
            let fixture = Fixture::new();
            let store = Box::new(SqLiteBlockStore::new(&fixture.0.join("follow.db")).unwrap());
            let mut observer = ChainObserver::new(
                ChainSink::Store {
                    store,
                    pending: Vec::new(),
                    shelley_genesis_hash: "00".repeat(32),
                },
                false,
            );
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (client_bearer, server_bearer) = tokio::join!(
                Bearer::connect_tcp(listener.local_addr().unwrap()),
                Bearer::accept_tcp(&listener)
            );
            let mut client_plexer = Plexer::new(client_bearer.unwrap());
            let mut client = chainsync::Client::new(client_plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC));
            let client_plexer = client_plexer.spawn();
            let mut server_plexer = Plexer::new(server_bearer.unwrap().0);
            let mut buf = pallas_network::multiplexer::ChannelBuffer::new(
                server_plexer.subscribe_server(PROTOCOL_N2N_CHAIN_SYNC),
            );
            let server_plexer = server_plexer.spawn();

            let server_headers = headers.clone();
            let server_future = async move {
                let tip = Tip(
                    server_headers.last().unwrap().point.clone(),
                    server_headers.len() as u64,
                );
                let _: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::IntersectFound(
                    Point::Origin,
                    tip.clone(),
                ))
                .await
                .unwrap();

                let _: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::RollBackward(
                    Point::Origin,
                    tip.clone(),
                ))
                .await
                .unwrap();

                let _: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::RollForward(
                    server_headers[0].content.clone(),
                    tip.clone(),
                ))
                .await
                .unwrap();

                // Verify pipelined catch-up burst (39 remaining headers -> 39 pipelined RequestNext).
                for _ in 0..39 {
                    let msg: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                    assert!(matches!(msg, chainsync::Message::RequestNext));
                }
                for hdr in &server_headers[1..] {
                    buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::RollForward(
                        hdr.content.clone(),
                        tip.clone(),
                    ))
                    .await
                    .unwrap();
                }

                // At tip, FollowTip sends exactly 1 live RequestNext and pauses after AwaitReply.
                let live_req: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                assert!(matches!(live_req, chainsync::Message::RequestNext));
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::AwaitReply)
                    .await
                    .unwrap();
                assert!(
                    tokio::time::timeout(
                        Duration::from_millis(50),
                        buf.recv_full_msg::<chainsync::Message<HeaderContent>>(),
                    )
                    .await
                    .is_err(),
                    "FollowTip must hold at 1 active request while awaiting live tip"
                );
            };

            {
                let driver = do_chainsync(&mut client, &mut observer);
                tokio::pin!(driver);
                tokio::select! {
                    res = &mut driver => panic!("continuous FollowTip exited unexpectedly: {res:?}"),
                    res = tokio::time::timeout(Duration::from_secs(3), server_future) => res.unwrap(),
                }
            }
            client_plexer.abort().await;
            server_plexer.abort().await;
        }

        // 2. `sendtip` (`ChainSink::Tip`) keeps at most 1 request in flight even when behind tip.
        {
            let (sender, receiver) = tokio::sync::watch::channel(None);
            let mut observer = ChainObserver::new(ChainSink::Tip(sender), false);
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let (client_bearer, server_bearer) = tokio::join!(
                Bearer::connect_tcp(listener.local_addr().unwrap()),
                Bearer::accept_tcp(&listener)
            );
            let mut client_plexer = Plexer::new(client_bearer.unwrap());
            let mut client = chainsync::Client::new(client_plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC));
            let client_plexer = client_plexer.spawn();
            let mut server_plexer = Plexer::new(server_bearer.unwrap().0);
            let mut buf = pallas_network::multiplexer::ChannelBuffer::new(
                server_plexer.subscribe_server(PROTOCOL_N2N_CHAIN_SYNC),
            );
            let server_plexer = server_plexer.spawn();

            let server_headers = headers.clone();
            let server_future = async move {
                let intersect_tip = Tip(server_headers[0].point.clone(), 1);
                let far_tip = Tip(server_headers[39].point.clone(), 40);

                // `intersect_tip()` performs FindIntersect([Origin]) then FindIntersect([tip_point]).
                let _: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::IntersectFound(
                    Point::Origin,
                    intersect_tip.clone(),
                ))
                .await
                .unwrap();
                let _: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::IntersectFound(
                    server_headers[0].point.clone(),
                    far_tip.clone(),
                ))
                .await
                .unwrap();

                let _: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::RollBackward(
                    server_headers[0].point.clone(),
                    far_tip.clone(),
                ))
                .await
                .unwrap();

                for hdr in &server_headers[1..=3] {
                    let req: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                    assert!(matches!(req, chainsync::Message::RequestNext));
                    // Verify no second pipelined RequestNext was sent alongside it!
                    assert!(
                        tokio::time::timeout(
                            Duration::from_millis(20),
                            buf.recv_full_msg::<chainsync::Message<HeaderContent>>(),
                        )
                        .await
                        .is_err(),
                        "sendtip must keep at most 1 RequestNext in flight"
                    );
                    buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::RollForward(
                        hdr.content.clone(),
                        far_tip.clone(),
                    ))
                    .await
                    .unwrap();
                }

                let req: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                assert!(matches!(req, chainsync::Message::RequestNext));
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::AwaitReply)
                    .await
                    .unwrap();
            };

            {
                let driver = do_chainsync(&mut client, &mut observer);
                tokio::pin!(driver);
                tokio::select! {
                    res = &mut driver => panic!("sendtip exited unexpectedly: {res:?}"),
                    res = tokio::time::timeout(Duration::from_secs(3), server_future) => res.unwrap(),
                }
            }
            assert_eq!(receiver.borrow().as_ref().unwrap().block_number, 4);
            client_plexer.abort().await;
            server_plexer.abort().await;
        }
    }

    #[tokio::test]
    async fn delayed_peer_5ms_and_20ms_rtt_exceed_stop_and_wait_ceiling() {
        let headers = encoded_shelley_chain(250);
        for (rtt_ms, blocks) in [(5u64, 250usize), (20u64, 200usize)] {
            let rtt = Duration::from_millis(rtt_ms);
            let slice = headers[..blocks].to_vec();
            let fixture = Fixture::new();
            let path = fixture.0.join(format!("wan-{rtt_ms}ms.db"));
            let store = Box::new(SqLiteBlockStore::new(&path).unwrap());
            let mut observer = ChainObserver::new(
                ChainSink::Store {
                    store,
                    pending: Vec::new(),
                    shelley_genesis_hash: "00".repeat(32),
                },
                true,
            );

            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let server_addr = listener.local_addr().unwrap();
            let server_headers = slice.clone();
            let server_task = tokio::spawn(async move {
                let (bearer, _) = Bearer::accept_tcp(&listener).await.unwrap();
                let mut plexer = Plexer::new(bearer);
                let mut buf =
                    pallas_network::multiplexer::ChannelBuffer::new(plexer.subscribe_server(PROTOCOL_N2N_CHAIN_SYNC));
                let plexer = plexer.spawn();

                let tip = Tip(
                    server_headers.last().unwrap().point.clone(),
                    server_headers.len() as u64,
                );
                let msg: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                assert!(matches!(msg, chainsync::Message::FindIntersect(_)));
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::IntersectFound(
                    Point::Origin,
                    tip.clone(),
                ))
                .await
                .unwrap();

                let msg: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                assert!(matches!(msg, chainsync::Message::RequestNext));
                buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::RollBackward(
                    Point::Origin,
                    tip.clone(),
                ))
                .await
                .unwrap();

                let mut queued = 0usize;
                let mut max_in_flight = 0usize;
                for hdr in &server_headers {
                    if queued == 0 {
                        let msg: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                        assert!(matches!(msg, chainsync::Message::RequestNext));
                        queued = 1;
                    }
                    loop {
                        let next_msg = std::pin::pin!(buf.recv_full_msg::<chainsync::Message<HeaderContent>>());
                        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                        match Future::poll(next_msg, &mut cx) {
                            std::task::Poll::Ready(Ok(chainsync::Message::RequestNext)) => queued += 1,
                            std::task::Poll::Ready(other) => panic!("unexpected server message: {other:?}"),
                            std::task::Poll::Pending => break,
                        }
                    }
                    max_in_flight = max_in_flight.max(queued);
                    queued -= 1;
                    buf.send_msg_chunks(&chainsync::Message::<HeaderContent>::RollForward(
                        hdr.content.clone(),
                        tip.clone(),
                    ))
                    .await
                    .unwrap();
                }
                assert_eq!(queued, 0);
                let done: chainsync::Message<HeaderContent> = buf.recv_full_msg().await.unwrap();
                assert!(matches!(done, chainsync::Message::Done));
                plexer.abort().await;
                max_in_flight
            });

            let (proxy_addr, proxy_task) = spawn_delay_proxy(server_addr, rtt).await;
            let bearer = Bearer::connect_tcp(proxy_addr).await.unwrap();
            let mut client_plexer = Plexer::new(bearer);
            let mut client = chainsync::Client::new(client_plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC));
            let client_plexer = client_plexer.spawn();

            let started = Instant::now();
            do_chainsync(&mut client, &mut observer).await.unwrap();
            let elapsed = started.elapsed();

            let max_in_flight = server_task.await.unwrap();
            client_plexer.abort().await;
            proxy_task.abort();
            drop(observer);

            let rate = blocks as f64 / elapsed.as_secs_f64();
            let stop_and_wait_ceiling = 1000.0 / rtt_ms as f64;
            assert!(
                max_in_flight > 1,
                "expected pipelined max_in_flight > 1 at {rtt_ms}ms RTT, got {max_in_flight}"
            );
            assert!(
                rate > stop_and_wait_ceiling,
                "expected pipelined throughput > {stop_and_wait_ceiling:.1} hdr/s at {rtt_ms}ms RTT, got {rate:.1} hdr/s ({blocks} blocks in {elapsed:?})"
            );

            let mut reopened = SqLiteBlockStore::new(&path).unwrap();
            assert_eq!(reopened.get_tip_slot_number().unwrap(), slice.last().unwrap().slot);
        }
    }
}
