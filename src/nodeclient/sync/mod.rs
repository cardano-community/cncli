use std::cmp::max;
use std::future::Future;
use std::ops::{Deref, Sub};
use std::path::Path;
use std::time::{Duration, Instant};

use pallas_crypto::hash::Hasher;
use pallas_network::facades::{KeepAliveLoop, DEFAULT_KEEP_ALIVE_INTERVAL_SEC};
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

mod pipeline;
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

#[derive(Clone)]
pub(crate) enum HeaderBytes<const CAP: usize> {
    Inline { len: u8, buf: [u8; CAP] },
    Heap(Vec<u8>),
}

impl<const CAP: usize> HeaderBytes<CAP> {
    pub(crate) const fn new() -> Self {
        const { assert!(CAP <= u8::MAX as usize) };
        Self::Inline {
            len: 0,
            buf: [0u8; CAP],
        }
    }

    pub(crate) fn from_slice(slice: &[u8]) -> Self {
        const { assert!(CAP <= u8::MAX as usize) };
        if slice.len() <= CAP {
            let mut buf = [0u8; CAP];
            buf[..slice.len()].copy_from_slice(slice);
            Self::Inline {
                len: slice.len() as u8,
                buf,
            }
        } else {
            Self::Heap(slice.to_vec())
        }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..usize::from(*len)],
            Self::Heap(vec) => vec.as_slice(),
        }
    }

    #[cfg(test)]
    pub(crate) const fn is_spilled(&self) -> bool {
        matches!(self, Self::Heap(_))
    }
}

impl<const CAP: usize> Default for HeaderBytes<CAP> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const CAP: usize> Deref for HeaderBytes<CAP> {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl<const CAP: usize> AsRef<[u8]> for HeaderBytes<CAP> {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl<const CAP: usize> std::borrow::Borrow<[u8]> for HeaderBytes<CAP> {
    fn borrow(&self) -> &[u8] {
        self.as_slice()
    }
}

impl<const CAP: usize> std::fmt::Debug for HeaderBytes<CAP> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_slice(), f)
    }
}

impl<const CAP: usize, const OTHER_CAP: usize> PartialEq<HeaderBytes<OTHER_CAP>> for HeaderBytes<CAP> {
    fn eq(&self, other: &HeaderBytes<OTHER_CAP>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const CAP: usize> Eq for HeaderBytes<CAP> {}

impl<const CAP: usize> PartialEq<[u8]> for HeaderBytes<CAP> {
    fn eq(&self, other: &[u8]) -> bool {
        self.as_slice() == other
    }
}

impl<const CAP: usize> PartialEq<&[u8]> for HeaderBytes<CAP> {
    fn eq(&self, other: &&[u8]) -> bool {
        self.as_slice() == *other
    }
}

impl<const CAP: usize> PartialEq<Vec<u8>> for HeaderBytes<CAP> {
    fn eq(&self, other: &Vec<u8>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub(crate) struct BlockHeader {
    pub block_number: u64,
    pub slot_number: u64,
    pub hash: [u8; 32],
    pub prev_hash: HeaderBytes<32>,
    pub node_vkey: HeaderBytes<32>,
    pub node_vrf_vkey: HeaderBytes<32>,
    pub block_vrf_0: HeaderBytes<64>,
    pub block_vrf_1: HeaderBytes<80>,
    pub eta_vrf_0: HeaderBytes<64>,
    pub eta_vrf_1: HeaderBytes<80>,
    pub leader_vrf_0: HeaderBytes<64>,
    pub leader_vrf_1: HeaderBytes<80>,
    pub block_size: u64,
    pub block_body_hash: [u8; 32],
    pub pool_opcert: HeaderBytes<32>,
    pub unknown_0: u64,
    pub unknown_1: u64,
    pub unknown_2: HeaderBytes<64>,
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

const VRF_TAG_NONCE: u8 = 0x4E;
const VRF_TAG_LEADER: u8 = 0x4C;

fn cbor_array_expect_item(
    d: &mut minicbor::Decoder<'_>,
    len: Option<u64>,
    index: u32,
) -> Result<(), minicbor::decode::Error> {
    match len {
        Some(total) => {
            if u64::from(index) >= total {
                return Err(minicbor::decode::Error::missing_value(i64::from(index)));
            }
            Ok(())
        }
        None => {
            if d.datatype()? == minicbor::data::Type::Break {
                return Err(minicbor::decode::Error::missing_value(i64::from(index)));
            }
            Ok(())
        }
    }
}

fn cbor_array_finish(
    d: &mut minicbor::Decoder<'_>,
    len: Option<u64>,
    consumed: u64,
) -> Result<(), minicbor::decode::Error> {
    match len {
        Some(total) => {
            for _ in consumed..total {
                d.skip()?;
            }
            Ok(())
        }
        None => {
            while d.datatype()? != minicbor::data::Type::Break {
                d.skip()?;
            }
            d.skip()
        }
    }
}

fn decode_hash_32(d: &mut minicbor::Decoder<'_>) -> Result<[u8; 32], minicbor::decode::Error> {
    let mut out = [0u8; 32];
    let mut written = 0usize;
    for chunk in d.bytes_iter()? {
        let chunk = chunk?;
        let next = written
            .checked_add(chunk.len())
            .filter(|&total| total <= 32)
            .ok_or_else(|| minicbor::decode::Error::message("Invalid hash size"))?;
        out[written..next].copy_from_slice(chunk);
        written = next;
    }
    if written != 32 {
        return Err(minicbor::decode::Error::message("Invalid hash size"));
    }
    Ok(out)
}

fn decode_optional_hash_32(d: &mut minicbor::Decoder<'_>) -> Result<HeaderBytes<32>, minicbor::decode::Error> {
    if d.datatype()? == minicbor::data::Type::Null {
        d.skip()?;
        return Ok(HeaderBytes::new());
    }
    let buf = decode_hash_32(d)?;
    Ok(HeaderBytes::Inline { len: 32, buf })
}

fn decode_header_bytes<const CAP: usize>(
    d: &mut minicbor::Decoder<'_>,
) -> Result<HeaderBytes<CAP>, minicbor::decode::Error> {
    const { assert!(CAP <= u8::MAX as usize) };
    let mut buf = [0u8; CAP];
    let mut written = 0usize;
    let mut spilled: Option<Vec<u8>> = None;
    for chunk in d.bytes_iter()? {
        let chunk = chunk?;
        if let Some(vec) = &mut spilled {
            vec.extend_from_slice(chunk);
        } else if written + chunk.len() <= CAP {
            buf[written..written + chunk.len()].copy_from_slice(chunk);
            written += chunk.len();
        } else {
            let mut vec = Vec::with_capacity(written + chunk.len());
            vec.extend_from_slice(&buf[..written]);
            vec.extend_from_slice(chunk);
            spilled = Some(vec);
        }
    }
    Ok(match spilled {
        Some(vec) => HeaderBytes::Heap(vec),
        None => HeaderBytes::Inline {
            len: written as u8,
            buf,
        },
    })
}

fn validate_cbor_bytes(d: &mut minicbor::Decoder<'_>) -> Result<(), minicbor::decode::Error> {
    for chunk in d.bytes_iter()? {
        let _ = chunk?;
    }
    Ok(())
}

fn decode_vrf_cert(
    d: &mut minicbor::Decoder<'_>,
) -> Result<(HeaderBytes<64>, HeaderBytes<80>), minicbor::decode::Error> {
    let cert_len = d.array()?;
    cbor_array_expect_item(d, cert_len, 0)?;
    let output = decode_header_bytes::<64>(d)?;
    cbor_array_expect_item(d, cert_len, 1)?;
    let proof = decode_header_bytes::<80>(d)?;
    cbor_array_finish(d, cert_len, 2)?;
    Ok((output, proof))
}

fn validate_vrf_cert(d: &mut minicbor::Decoder<'_>) -> Result<(), minicbor::decode::Error> {
    let cert_len = d.array()?;
    cbor_array_expect_item(d, cert_len, 0)?;
    validate_cbor_bytes(d)?;
    cbor_array_expect_item(d, cert_len, 1)?;
    validate_cbor_bytes(d)?;
    cbor_array_finish(d, cert_len, 2)
}

fn tagged_vrf_digest(tag: u8, vrf_output: &[u8]) -> HeaderBytes<64> {
    let digest: [u8; 32] = if vrf_output.len() <= 64 {
        let mut tagged = [0u8; 65];
        tagged[0] = tag;
        tagged[1..1 + vrf_output.len()].copy_from_slice(vrf_output);
        *Hasher::<256>::hash(&tagged[..1 + vrf_output.len()])
    } else {
        let mut hasher = Hasher::<256>::new();
        hasher.input(&[tag]);
        hasher.input(vrf_output);
        *hasher.finalize()
    };
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(&digest);
    HeaderBytes::Inline { len: 32, buf }
}

fn decode_shelley_header(cbor: &[u8], skip_eta_vrf: bool) -> Result<BlockHeader, minicbor::decode::Error> {
    let mut d = minicbor::Decoder::new(cbor);
    let start = d.position();
    let outer_len = d.array()?;
    cbor_array_expect_item(&mut d, outer_len, 0)?;

    let body_len = d.array()?;
    cbor_array_expect_item(&mut d, body_len, 0)?;
    let block_number = d.u64()?;
    cbor_array_expect_item(&mut d, body_len, 1)?;
    let slot_number = d.u64()?;
    cbor_array_expect_item(&mut d, body_len, 2)?;
    let prev_hash = decode_optional_hash_32(&mut d)?;
    cbor_array_expect_item(&mut d, body_len, 3)?;
    let node_vkey = decode_header_bytes::<32>(&mut d)?;
    cbor_array_expect_item(&mut d, body_len, 4)?;
    let node_vrf_vkey = decode_header_bytes::<32>(&mut d)?;
    cbor_array_expect_item(&mut d, body_len, 5)?;
    let (eta_vrf_0, eta_vrf_1) = if skip_eta_vrf {
        validate_vrf_cert(&mut d)?;
        (HeaderBytes::new(), HeaderBytes::new())
    } else {
        decode_vrf_cert(&mut d)?
    };
    cbor_array_expect_item(&mut d, body_len, 6)?;
    let (leader_vrf_0, leader_vrf_1) = decode_vrf_cert(&mut d)?;
    cbor_array_expect_item(&mut d, body_len, 7)?;
    let block_size = d.u64()?;
    cbor_array_expect_item(&mut d, body_len, 8)?;
    let block_body_hash = decode_hash_32(&mut d)?;
    cbor_array_expect_item(&mut d, body_len, 9)?;
    let pool_opcert = decode_header_bytes::<32>(&mut d)?;
    cbor_array_expect_item(&mut d, body_len, 10)?;
    let unknown_0 = d.u64()?;
    cbor_array_expect_item(&mut d, body_len, 11)?;
    let unknown_1 = d.u64()?;
    cbor_array_expect_item(&mut d, body_len, 12)?;
    let unknown_2 = decode_header_bytes::<64>(&mut d)?;
    cbor_array_expect_item(&mut d, body_len, 13)?;
    let protocol_major_version = d.u64()?;
    cbor_array_expect_item(&mut d, body_len, 14)?;
    let protocol_minor_version = d.u64()?;
    cbor_array_finish(&mut d, body_len, 15)?;

    cbor_array_expect_item(&mut d, outer_len, 1)?;
    validate_cbor_bytes(&mut d)?;
    cbor_array_finish(&mut d, outer_len, 2)?;
    let end = d.position();

    Ok(BlockHeader {
        block_number,
        slot_number,
        hash: *Hasher::<256>::hash(&cbor[start..end]),
        prev_hash,
        node_vkey,
        node_vrf_vkey,
        block_vrf_0: HeaderBytes::new(),
        block_vrf_1: HeaderBytes::new(),
        eta_vrf_0,
        eta_vrf_1,
        leader_vrf_0,
        leader_vrf_1,
        block_size,
        block_body_hash,
        pool_opcert,
        unknown_0,
        unknown_1,
        unknown_2,
        protocol_major_version,
        protocol_minor_version,
    })
}

fn decode_babbage_header(cbor: &[u8], skip_eta_vrf: bool) -> Result<BlockHeader, minicbor::decode::Error> {
    let mut d = minicbor::Decoder::new(cbor);
    let start = d.position();
    let outer_len = d.array()?;
    cbor_array_expect_item(&mut d, outer_len, 0)?;

    let body_len = d.array()?;
    cbor_array_expect_item(&mut d, body_len, 0)?;
    let block_number = d.u64()?;
    cbor_array_expect_item(&mut d, body_len, 1)?;
    let slot_number = d.u64()?;
    cbor_array_expect_item(&mut d, body_len, 2)?;
    let prev_hash = decode_optional_hash_32(&mut d)?;
    cbor_array_expect_item(&mut d, body_len, 3)?;
    let node_vkey = decode_header_bytes::<32>(&mut d)?;
    cbor_array_expect_item(&mut d, body_len, 4)?;
    let node_vrf_vkey = decode_header_bytes::<32>(&mut d)?;
    cbor_array_expect_item(&mut d, body_len, 5)?;
    let (block_vrf_0, block_vrf_1) = decode_vrf_cert(&mut d)?;
    cbor_array_expect_item(&mut d, body_len, 6)?;
    let block_size = d.u64()?;
    cbor_array_expect_item(&mut d, body_len, 7)?;
    let block_body_hash = decode_hash_32(&mut d)?;

    cbor_array_expect_item(&mut d, body_len, 8)?;
    let opcert_len = d.array()?;
    cbor_array_expect_item(&mut d, opcert_len, 0)?;
    let pool_opcert = decode_header_bytes::<32>(&mut d)?;
    cbor_array_expect_item(&mut d, opcert_len, 1)?;
    let unknown_0 = d.u64()?;
    cbor_array_expect_item(&mut d, opcert_len, 2)?;
    let unknown_1 = d.u64()?;
    cbor_array_expect_item(&mut d, opcert_len, 3)?;
    let unknown_2 = decode_header_bytes::<64>(&mut d)?;
    cbor_array_finish(&mut d, opcert_len, 4)?;

    cbor_array_expect_item(&mut d, body_len, 9)?;
    let (protocol_major_version, protocol_minor_version) = d.decode::<(u64, u64)>()?;
    cbor_array_finish(&mut d, body_len, 10)?;

    cbor_array_expect_item(&mut d, outer_len, 1)?;
    validate_cbor_bytes(&mut d)?;
    cbor_array_finish(&mut d, outer_len, 2)?;
    let end = d.position();

    let eta_vrf_0 = if skip_eta_vrf {
        HeaderBytes::new()
    } else {
        tagged_vrf_digest(VRF_TAG_NONCE, block_vrf_0.as_slice())
    };
    let leader_vrf_0 = tagged_vrf_digest(VRF_TAG_LEADER, block_vrf_0.as_slice());

    Ok(BlockHeader {
        block_number,
        slot_number,
        hash: *Hasher::<256>::hash(&cbor[start..end]),
        prev_hash,
        node_vkey,
        node_vrf_vkey,
        block_vrf_0,
        block_vrf_1,
        eta_vrf_0,
        eta_vrf_1: HeaderBytes::new(),
        leader_vrf_0,
        leader_vrf_1: HeaderBytes::new(),
        block_size,
        block_body_hash,
        pool_opcert,
        unknown_0,
        unknown_1,
        unknown_2,
        protocol_major_version,
        protocol_minor_version,
    })
}

fn decode_multi_era_fallback(variant: u8, cbor: &[u8], skip_eta_vrf: bool) -> Result<Option<BlockHeader>, Error> {
    let multi_era_header = MultiEraHeader::decode(variant, None, cbor)?;
    let nonce_vrf_output = multi_era_header.nonce_vrf_output()?;
    let leader_vrf_output = multi_era_header.leader_vrf_output()?;
    let header = match &multi_era_header {
        MultiEraHeader::EpochBoundary(_epoch_boundary_header) => {
            warn!("skipping epoch boundary header!");
            return Ok(None);
        }
        MultiEraHeader::Byron(_byron_header) => {
            warn!("skipping byron block header!");
            return Ok(None);
        }
        MultiEraHeader::ShelleyCompatible(header) => {
            let body = &header.header_body;
            BlockHeader {
                block_number: multi_era_header.number(),
                slot_number: multi_era_header.slot(),
                hash: *multi_era_header.hash(),
                prev_hash: multi_era_header
                    .previous_hash()
                    .map_or_else(HeaderBytes::new, |prev| HeaderBytes::from_slice(prev.as_slice())),
                node_vkey: HeaderBytes::from_slice(multi_era_header.issuer_vkey().unwrap_or_default()),
                node_vrf_vkey: HeaderBytes::from_slice(multi_era_header.vrf_vkey().unwrap_or_default()),
                block_vrf_0: HeaderBytes::new(),
                block_vrf_1: HeaderBytes::new(),
                eta_vrf_0: if skip_eta_vrf {
                    HeaderBytes::new()
                } else {
                    HeaderBytes::from_slice(&nonce_vrf_output)
                },
                eta_vrf_1: if skip_eta_vrf {
                    HeaderBytes::new()
                } else {
                    HeaderBytes::from_slice(&body.nonce_vrf.1)
                },
                leader_vrf_0: HeaderBytes::from_slice(&leader_vrf_output),
                leader_vrf_1: HeaderBytes::from_slice(&body.leader_vrf.1),
                block_size: body.block_body_size,
                block_body_hash: *body.block_body_hash,
                pool_opcert: HeaderBytes::from_slice(&body.operational_cert_hot_vkey),
                unknown_0: body.operational_cert_sequence_number,
                unknown_1: body.operational_cert_kes_period,
                unknown_2: HeaderBytes::from_slice(&body.operational_cert_sigma),
                protocol_major_version: body.protocol_major,
                protocol_minor_version: body.protocol_minor,
            }
        }
        MultiEraHeader::BabbageCompatible(header) => {
            let body = &header.header_body;
            let opcert = &body.operational_cert;
            BlockHeader {
                block_number: multi_era_header.number(),
                slot_number: multi_era_header.slot(),
                hash: *multi_era_header.hash(),
                prev_hash: multi_era_header
                    .previous_hash()
                    .map_or_else(HeaderBytes::new, |prev| HeaderBytes::from_slice(prev.as_slice())),
                node_vkey: HeaderBytes::from_slice(multi_era_header.issuer_vkey().unwrap_or_default()),
                node_vrf_vkey: HeaderBytes::from_slice(multi_era_header.vrf_vkey().unwrap_or_default()),
                block_vrf_0: HeaderBytes::from_slice(&body.vrf_result.0),
                block_vrf_1: HeaderBytes::from_slice(&body.vrf_result.1),
                eta_vrf_0: if skip_eta_vrf {
                    HeaderBytes::new()
                } else {
                    HeaderBytes::from_slice(&nonce_vrf_output)
                },
                eta_vrf_1: HeaderBytes::new(),
                leader_vrf_0: HeaderBytes::from_slice(&leader_vrf_output),
                leader_vrf_1: HeaderBytes::new(),
                block_size: body.block_body_size,
                block_body_hash: *body.block_body_hash,
                pool_opcert: HeaderBytes::from_slice(&opcert.operational_cert_hot_vkey),
                unknown_0: opcert.operational_cert_sequence_number,
                unknown_1: opcert.operational_cert_kes_period,
                unknown_2: HeaderBytes::from_slice(&opcert.operational_cert_sigma),
                protocol_major_version: body.protocol_version.0,
                protocol_minor_version: body.protocol_version.1,
            }
        }
        MultiEraHeader::Dijkstra(header) => {
            let body = &header.header_body;
            let opcert = &body.operational_cert;
            BlockHeader {
                block_number: multi_era_header.number(),
                slot_number: multi_era_header.slot(),
                hash: *multi_era_header.hash(),
                prev_hash: multi_era_header
                    .previous_hash()
                    .map_or_else(HeaderBytes::new, |prev| HeaderBytes::from_slice(prev.as_slice())),
                node_vkey: HeaderBytes::from_slice(multi_era_header.issuer_vkey().unwrap_or_default()),
                node_vrf_vkey: HeaderBytes::from_slice(multi_era_header.vrf_vkey().unwrap_or_default()),
                block_vrf_0: HeaderBytes::from_slice(&body.vrf_result.0),
                block_vrf_1: HeaderBytes::from_slice(&body.vrf_result.1),
                eta_vrf_0: if skip_eta_vrf {
                    HeaderBytes::new()
                } else {
                    HeaderBytes::from_slice(&nonce_vrf_output)
                },
                eta_vrf_1: HeaderBytes::new(),
                leader_vrf_0: HeaderBytes::from_slice(&leader_vrf_output),
                leader_vrf_1: HeaderBytes::new(),
                block_size: body.block_body_size,
                block_body_hash: *body.block_body_hash,
                pool_opcert: HeaderBytes::from_slice(&opcert.operational_cert_hot_vkey),
                unknown_0: opcert.operational_cert_sequence_number,
                unknown_1: opcert.operational_cert_kes_period,
                unknown_2: HeaderBytes::from_slice(&opcert.operational_cert_sigma),
                protocol_major_version: u64::from(body.header_version_info.highest_supported_major_version),
                protocol_minor_version: u64::from(body.header_version_info.self_reported_software_tag),
            }
        }
        _ => return Err(pallas_traverse::Error::UnknownEra(u16::from(variant)).into()),
    };
    Ok(Some(header))
}

impl ChainObserver {
    fn on_roll_forward(&mut self, content: &HeaderContent, tip: &Tip) -> Result<(Continuation, Option<u64>), Error> {
        if content.byron_prefix.is_some() {
            warn!("skipping byron block!");
            return Ok((Continuation::Proceed, None));
        }

        let skip_eta_vrf = matches!(self.sink, ChainSink::Tip(_));
        let header = match content.variant {
            1..=4 => {
                decode_shelley_header(&content.cbor, skip_eta_vrf).map_err(pallas_traverse::Error::invalid_cbor)?
            }
            5..=6 => {
                decode_babbage_header(&content.cbor, skip_eta_vrf).map_err(pallas_traverse::Error::invalid_cbor)?
            }
            variant => {
                let Some(header) = decode_multi_era_fallback(variant, &content.cbor, skip_eta_vrf)? else {
                    return Ok((Continuation::Proceed, None));
                };
                header
            }
        };

        let block_number = header.block_number;
        let continuation = self.on_header(header, tip)?;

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
                        .position(|header| header.slot_number == *slot && header.hash.as_slice() == hash.as_slice())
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

async fn do_chainsync(
    client: &mut pipeline::PipelinedChainSyncClient,
    observer: &mut ChainObserver,
) -> Result<(), Error> {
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
                pipeline::Pipeline::stop_at_tip(pipeline::DEFAULT_PIPELINE_WINDOW)
                    .with_min_refill(SYNC_PIPELINE_MIN_REFILL)
            } else {
                pipeline::Pipeline::follow_tip(pipeline::DEFAULT_PIPELINE_WINDOW)
                    .with_min_refill(SYNC_PIPELINE_MIN_REFILL)
            };
            pipeline.reset_after_intersect(&tip);
            pipeline
        }
        ChainSink::Tip(_) => {
            client.intersect_tip().await?;
            pipeline::Pipeline::follow_tip(1)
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

// ponytail: pinned Pallas 6d82c914 abort never suspends; replace this guard if abort gains an await.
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

struct SyncPeer {
    plexer: pallas_network::multiplexer::RunningPlexer,
    keepalive: pallas_network::facades::KeepAliveHandle,
    chainsync: pipeline::PipelinedChainSyncClient,
    _blockfetch: blockfetch::Client,
    _txsubmission: txsubmission::Client,
    _peersharing: peersharing::Client,
}

async fn connect_peer(
    host: &str,
    port: u16,
    network_magic: u64,
    finish_on_tip: bool,
) -> Result<(SyncPeer, Option<FinishKeepAlive>), Error> {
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
    let mut blockfetch = blockfetch::Client::new(bf_channel);
    blockfetch.disable_size_limits();
    Ok((
        SyncPeer {
            plexer: cleanup
                .plexer
                .take()
                .ok_or_else(|| Error::Reporter("missing peer transport".into()))?,
            keepalive,
            chainsync: pipeline::PipelinedChainSyncClient::new(cs_channel),
            _blockfetch: blockfetch,
            _txsubmission: txsubmission::Client::new(txsub_channel),
            _peersharing: peersharing::Client::new(peersharing_channel),
        },
        finish,
    ))
}

fn retryable_plexer(error: &pallas_network::multiplexer::Error) -> bool {
    !matches!(
        error,
        pallas_network::multiplexer::Error::Decoding(_) | pallas_network::multiplexer::Error::Encoding(_)
    )
}

fn retryable(error: &Error) -> bool {
    match error {
        Error::Io(_) | Error::Timeout(_) => true,
        Error::ChainSync(chainsync::ClientError::Plexer(error)) => retryable_plexer(error),
        Error::ChainSync(chainsync::ClientError::InvalidInbound) => true,
        Error::HandshakeProtocol(handshake::Error::Plexer(error)) => retryable_plexer(error),
        Error::HandshakeProtocol(handshake::Error::InvalidInbound) => true,
        Error::KeepAlive(keepalive::ClientError::Plexer(error)) => retryable_plexer(error),
        Error::KeepAlive(keepalive::ClientError::InvalidInbound | keepalive::ClientError::KeepAliveCookieMismatch) => {
            true
        }
        Error::Peer(pallas_network::facades::Error::PlexerFailure(error)) => retryable_plexer(error),
        Error::Peer(pallas_network::facades::Error::ConnectFailure(_)) => true,
        Error::Peer(pallas_network::facades::Error::KeepAliveClientLoop(error)) => match error {
            keepalive::ClientError::Plexer(error) => retryable_plexer(error),
            keepalive::ClientError::InvalidInbound | keepalive::ClientError::KeepAliveCookieMismatch => true,
            _ => false,
        },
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
    peer: SyncPeer,
    finish: Option<FinishKeepAlive>,
    observer: &mut ChainObserver,
) -> Result<(), Error> {
    let SyncPeer {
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
            pending: Vec::with_capacity(1024),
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
                let SyncPeer {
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
            assert_eq!(pending[0].hash, [2; 32]);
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
            let mut client =
                pipeline::PipelinedChainSyncClient::new(client_plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC));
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

    fn numbered_header(number: u64, slot: u64, prev_hash: &[u8]) -> BlockHeader {
        let mut hash = [0u8; 32];
        hash[24..].copy_from_slice(&number.to_be_bytes());
        let mut hdr = header(number, slot, 1, 0);
        hdr.hash = hash;
        hdr.prev_hash = HeaderBytes::from_slice(prev_hash);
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
            let mut prev = [0xaa; 32];
            for offset in 0..65u64 {
                let b = numbered_header(4_500_000 + offset, 10_000_000 + offset * 20, &prev);
                prev = b.hash;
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
            let mut fork_prev = batch[19].hash;
            for offset in 20..=25u64 {
                let mut b = numbered_header(4_500_000 + offset, 10_000_000 + offset * 20 + 7, &fork_prev);
                b.hash[0] = 0xfe;
                fork_prev = b.hash;
                fork_batch.push(b);
            }
            store.save_block(&fork_batch, &genesis).unwrap();
            assert_eq!(
                get_intersect_blocks(store.as_mut()).unwrap(),
                legacy_get_intersect_blocks(store.as_mut())
            );

            // 4. Explicit rollback to Specific point and then to Origin
            let rollback_target = Point::Specific(fork_batch[2].slot_number, fork_batch[2].hash.to_vec());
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

    pub(super) const SHELLEY_HEADER_HEX: &str = "828f1a004723dd1a007949425820c175f470d30216341423a98a6087175642250acec7d9f53a311cf2e0a1c9c7b258208b53207629f9a30e4b2015044f337c01735abe67243c19470c9dae8c7b732798582090561cf5fb4eada778f0564060b9b5138fbfa50c0e74fc496956c8c3507301a6825840d266d923d59fc8a1b7e964dab2b6db804b494c202586eae8e2db929ca2361d9f01154c4a78b95a2e6bf19ebe98e775f894ad53971bd1ceeee125ee8473747d60585011614e11e284d28aa303da9ca3a37bfde35f931d308ae3da36e381ac42910d36dc26d91bfa726d7b4a7ae1fb263e037e8f9e80e3411a8754863b8b5601047b9e04d0f72f00206ea616c6cffc75fc48018258405620f9239d562aed34442b72c8bc840bb9a5ef897b470132430a02cd0ce69052a6ebb17896177180c1d88afed3d7614878549c5573c0f281d5dad2f29bda5a6d5850f349597045cc5f65a9724770f971e6964e09fd85db8e36ef789f390afd4629a3f5e96b4e5ee8280ec26236a6323cbc16867a1868645566e0607d7a474fd7d06b44c3afbcd85a41098a80ba6faeb7400b190596582000ef8e1bebe7d404a910c7c467fb5aafbc7dee7fcaac94cb9693e08ea9dd7d2a5820674617ebe299bcba144026e4342e9f54c861165c1dde1373fd1206e654f985b800183758405befdeffa73bc8b4a1cd22aa2c896f189a698175e5bfc4a562e3a15b5f6580953e6fcc72a37386816031e36fdf19718351417f01af02c7314fbe9f2792b29e0c02005901c0c597caba74923b7901d5b8162f27338413b12941e411e9371b06a01375b8690aab067a42dde22db909bf77db373ca8645b751711256ba5f360e2935f64d14104cfdfb6c7865c6f4219e67af060cdcf4dc3d874ede00c394e9ecac7ba1f663b367e0f482e1bfaff08808d6567590cd6bf43c849ebacfb5fb185f4592ff3bf0a479d5a1f3f19f819b59f662cad2b6ff2187ec94b4c5fac6b8375b02d6b52d229ae24b389ff2d72b584f47f77cbc62a43f1880e486fda30ac1600f475dc4857e66090fe7399f4e3bff4929ea1c1929371846a34391473c79f9409f05f65fe8d2acb6f5eceb84474555d163db96d809aa77b9c2f80156d0356e75204ab5032e833bbacecf407038c8a28da4900c1c63a5bb32672dd345c37e1c866b15da5d2c41ab76c214bc8e3efd9e34cf092f1166edc2de2b03ccaca01b2c0261bfaf3f166f3937c21128c3ebb96ceefab6c80897da9f096a7cc113c4b9c0cd8b97fe3d29f6a2c9960005d2f1ce2e8bfeca9b1f8ebe80637f59133692e11ad9f9c557c10102472aef7f472d72920bbff7a7f4e344988c2d5f98482fbbae7a081d7f10b55b33a7c4dea90483223bea2093cb068b2db39973dd06700ea4eb65fa3210d7d53430c9c";
    const ALLEGRA_HEADER_HEX: &str = "828f1a004f3c641a011e1523582008d4d3e0caf55d66233e1e3421f97ea7423c2a82666e22ae216e464ff431a85058203593d74edc6c343c9e9b9d329f8356aedda414992f2f97c2bef93cf606b7b87a58205cd4a875fd1317f8176a910c6705cfdc80308d031c9a3fa6b1bc2b4b4d5621468258407b7d4c4bb23bf66c8aca7ce4830b9f1cadaee5061f89fa57995a8d07ec59f126730368e2b03c754b143a38a31c7a39ca830fb6de287129a27496a48602d39df058500c8cdf0ccba508d39bb915018c420dd057cd5d94fd2cf17b1c3a5f4522581dbdecc54e9de4d1e61d12b4d09db5a5be92b145d1b63e563ee8039af378b69b2e81669daca047d5e34750c34542e3503f0c825840000607436ed04d36164ca57f0f70bfe10ddc3f276540750dff3c0ca399047292c3355e4a488d0f13e548134661056f434f4c966c52f20c6580252c8a25601ded5850cb50509a5659569e8a1881d77dc335a781b245a14a499a7c04cdb9f6ee04be3ab3bf096c42a6c817198477bd2f10a426f7a7cf70d579d2238fecc3ca4597f8793ca02b02574ceb45fe9892997509ed0f1908ae5820dc6af41ca2a4eeb3d2969e559ddb65d2672f1b9aaf901fe4af425407952e290958209d0d3abaefdf5a2ccad0832a80759b8f8eb3c0629e9dc8bda3d44ebf658ab97601188d584051977ef95fbb458fa81ddc7e1ca6345e3f5fc70ae5b80b47d95fd39ed2940d1751ca7ce6dd24901265c299bf1994b3830ca10e995d7fde4beab807cbce03470604005901c0750da95fc1de2debd8cbde31d7f658bb41170695319a9468cde8cf21a93124f7db032571299748da724cbfda88d5f79fd89ac2b3fbd0748e25129ec2e74da20f96364f691ca551f8a7e71305d225a810783947759bf28d580a51244029c290e7c27e1d249f52ed39ac65f66529240ab76e36a4001df5a24b971557475379b24a695a9529646eeb7f1681a3d215fd6fe550654a1e7b06089b68f525b0aba6d91adf229eef5af4a3d602c1d29ba5f18c8a93bd6c950134f37ccf0ebf1b78fa2909f98ed560220de39302f56453b979da7843f6b0cacbe1a33739aa272f193bf9de69d083c2c885c1e226c0e0a35a2400059cead716cfa8064fb98f20162b2b3586c5dd29ac557ad542c610dd6576669823c757353fd03208313d8715268b32ef8ab62e02edaad3ea9c96de888d5933ccfc13e757f92bba98b23a5deb1cb860550f272f685a5bb9b88e2f6bbf227c049f90aea4540347bdac041b09bb75c83352fcea02f91c648156aeada5877eb3adba690c073a6fc1372a48ce8115ba3537243938ce366078d07c2f9dfdd92db07e0047b8d78d32fb4b55fec8810fd9d128c88df3c5d435dc82e163f9275dac718d06f680a3be8db4dc8dd512b059b1631191f2";
    const MARY_HEADER_HEX: &str = "828f1a0055b4ac1a01a1eabe5820e9aac7ed907b246dda5548cf8d78269ddc5006368eac3d6d953800e4531ba7855820cca475e401893077582e74e5f694e741e5ec78df16f5ca4f979a2f297d02c54e58202a20b39a975102c19ea1d145df120579a2595ce6d696753424b13eeceb157fdf825840ec7d0f21df996a302d64f5700d24c11595d95cf30e755295575d9a33bdc9e0a49f777c501e0018161595b8d417e2ef3643f0315dc5f1ff63a2806a7c5c635eb85850aeba5ff94a58858ba358c540ec6fc7cccf4e55af1b45ea0b6f67a20d5def696d3d42cfb1571fe6b282bba6480d407b933d90228f4d9a5a1aa1a7da41e4464e5a9163c8a4ea5b1c95f41dffd9b905680982584000063af76ceade8a17009a28ae666fc90d59b42e0c0a37d4f4537755a66bf2b76d8b7dac1b8bba2b09a5784ca6878d95cee62b6e9987cf3c8d7d22f71526313f5850e584c25e328ce17b61038b33295e1317bf1b0b6b193a9e6f9d9ab455047dd6b5163db4d0a54de492e61a5fc36757880556369522326b2439e14ccc7bdf78eee3f0edae0d2900c38910a0d64d8f8d6509194c4958207cdc18ac07604d453229464652123b6b51c137abe9279e2eef9c0621d504423d58206dc1e500ee69ee4f02d67254ca3fb8ede4c592f4dc145ba4a9a001225913ad5d0418af58407d82457cde034555f832f7a2e01623b0b5f519d54b643e87add08cd6192a161a05dd0da2979d9b547ffcff442372d30e1df19e3c2e5179e4a04de4931fc1430204005901c0b37b5e3b093ef3082bdd548bd5f931f6621a2eca32a6358b38a42a296f2bd4c5600839e7e504fa340812e45337065007fcd5e1e41e1c4ecbec52c33895d187034b970683ab069478692cf6b98fcac79530c2c9bfe2295203e228a8809ba3f9208084a984e5588274ed0a26c6942ef729df8faaf644f7173c68ab986bfdc20f6108d7b3586c7bca66c5e9caedb0b021a23f2131b8f37a030be68e56d52761d8be70493151d0c6c1905e33701b8e7d1ada6a08e4fb410c8c5fda62fccba93d5da1d01477969f12ed67e981961b1a3cbd6cf981bdd593ff28fdb753a5f11ceb62621dc2e87472def58d90742c8a26b5b64573cbbfd32d317b3d77e08c3883f75b148af2784e0c1b5cc84b5b3266cab7bda13c3a893e05ef85d8b063ad239aca2c6018c10ce411aa8bd96abb0be37dd3b629d4aa4ddcded309a6a4cf8e1771aa97b943ffe352719145859c78e07409ff8893802bc1e492486566892c5c48b508423aee0890b940bab42014f9f6d29165a1fb8b53098f995a45e112a0bc66d3d9ce11ddb31739878295fe07db1e66b425cc52a5d73e9088ac1cedf6f3cb832b5fba8ef878cfb5e61813d2d56c6219ef54e2ce0f29c6ffae6f4a776a2ddc70a08be9d5";
    const ALONZO_HEADER_HEX: &str = "828f1a002f4d0e1a0296858f5820d30abbd390db20acda7e05e70044061b1ba7e9cefd789af35260429ca6e391645820781e538858ec87f656af2dbfffb98fe3badd0a309fca113d775482612b78942d5820cfb54fe3a3b579561ff9664ab36c88b3086f2d8990992a4d6a8f806fc5e2a49e82584062d44549307620bc8a9e375597329295916aa2ef166a5dff38cf661d6826154b3469e8c8ab2c66f74c668b5f189847e7b8105ffcd89d174dadec4362d395c31f5850df9936d73fdd02cabfc62dbaddfeaa1a95e5c83d395c415bbcf07cf4f04a7368942b682264355cdd7d9cc9b15f198f4c01ba8fd01d3f547eb780821cb1361d4ac3499ddd3f1d02220e2c626ba2b68f0f8258400002989ecd9e680e6f6308b86b3fed378610ccbf0174e802eb4224ef7589cc2cf0391e9a1a68e136731cb743913fa021f8174f652d9b9600508f3946b65363a558502f55169f9831afd749f5da3fe5b02080f8cd6078b608a4d927f608bdd3cb6dbb9fe285b3e1d3c7d565aea6683601077e91951e686cbb1bc2321407e127e42d604eaf8f503729f038fcb03f8c5e02630e19448f5820e4894d26c6ada8db76daaed07bf86346b5966b12c2d8e335ea724ce390b58c9e58208afaa44c9c8a288adbfb71d8fa90f3970d633cf043ef98e942544ad69fd8af490219013b58409c91f73b007a068787cab5ee7b086eaae3e2d659f7accb86bd13c066af055e0e7f0fa5a8d739995bc510a0cbf090b50f7698fe53a6c565cdbd3d784050a9600f06005901c019235c693d7bc3d7cb1298353b8d64c6877f7f79d8a03528f60bf8809ae8c5e82cd6ed7c41407df24a3513ac663f0fcc4693137d6ebe1934607056f0fcca150a5cf80071c3ddec1862da3b38b2688a341de5501ac2d238bc77577c4befccd2213e866b4a7fac486a79c31fdf925d75eaadc96dd26cf9c7b2abbf50623176e251b35c5cf2fbd795cd9a598c1f4681a6fdeb08632cd107cc58138ad0a29542f1f20127e7b78eaf867d7af8ad3a0b0d84c352793da16154ad8604f02b299136a9976e8a0a6c91c778b9d09da3521ff132c1db713c051ee806502aee88dde0ec81741b40e78c3c2e763f4e4193402706554f32c1599ddd471bde6d37db7cb9afe73626fb75959442d2d63889fe8e8e1ad83192407cdf1b627128b2150f39ea32fa25ecf812592102971a031fb89af5faad1ebb6120bf9e99d9006bc21c427d2cb10a35a8d370e3902325cab4cceff6b4e7a2b8adfef6a629a2b584643ad7e0673fa73af769930f1ab9d62ca6963abcddff6e4370dca8584b10b51ba3fb836c1da6014710501a2483b9745a3498e7db265a808172dd165a1d5a320c12a2451800572df48e0ef3f29b86f35590b219ef3b5bb3aa64770595435816bf2f2c39457f5eab";
    const BABBAGE_HEADER_HEX: &str = "828a19ae991a000fb73c582068e0b30103cba96819b7f7abbe80f4aae6fb35270c3c77c4a8f82d9ab21a920e582063fc404a8f5635aa133818457a406f62d946dd35362ef78429da4953b5125ab15820a9a971c7cc826c53a9a1690ae9c6a46123d85ac90641c859da408cbc7ce6b3eb825840e5b74253ccd2a78e4e5653499151fb1c01e0c009d3b6e80feb4d15c6ef10abe9683b652ca968a1ae124be7b59eb1f4ebfd882671da49101635b1995e1e42a2ef58500ec054de37747089cd4fd9864b2fe17cdb2567adf9ee89a44c29e81fad88d663bd76d6abd65848ba0df146df1f95a6eb16e7d794332323e359442a9f2830d5b5b052e00bcd147c7e5bed987a70580f021903385820219f8b90967156d6ee02e3507ccb413b5a8d87343706cbd9e8fb1e1285e4b3c0845820840ba03379518ab70200edd70a984cd5fcf4ef8f0994c95cc394d3e7243de3f100005840a352185eb0e2783206e23d0aa25b8d799a228266baf65de832cd2b64d666fbdd5649461d3cd30f721bc04e94bb9f97c31335ee39893247eaf9912cfa688785048207005901c0954157d0a93992a0cda655574074541b92a5d12cba0a94dc8dc7c97de407dc6bbb463810a6fec0ae47c7d4d3cddcb51485616e924448e9850369efdf9f248d0ff052309c26385a7bff045e39d4afdb90cc114b06215ee4c2ba026b9109aecf87e0547eeab8973a3f5903403fea20416357881a2226733dafd3700154992ad454f75383438acab170e4fca6691d40ed986df32b006d9408cb70a1265c52673cb7c361b646b8a1e47b92b015dd82743ce75680caa0b3337dbec280b91d4fcf31e97630d09977f264eb4c4794647734532a36538896e640982f52649f808a26e71782232617c944e8ab2bf62e59772123b68d136b3a06c0d3263fbfc51f4225a18d788b4f45b62741472e72d107be72e63265cf83f389b4ced1b5246e5f4b1c2aeb35d7f60b1e417940b917f0ad9cc7962f28dcd243cac00b7a4c2d233a1e3dc0749d5430d777d41425c9cac7f7232f620f0ed8e5f400b7c2a1508e5e61adcd2d5bf76d9db9576cd1d87ba1912567b493c7e20756e970a731a05ee20ef2db22f8b7959323025072ecdb163adb96878bea9aee92b67556ae38ee764e37ce65d74c5c4255ec86defaf48cd31d9ab7b868606f050c816119d7c00dbbf66c248cbfc4a2";
    pub(super) const CONWAY_HEADER_HEX: &str = "828a1a0010afaa1a0150d7925820a22f65265e7a71cfc3b637d6aefe8f8241d562f5b1b787ff36697ae4c3886f185820e856c84a3d90c8526891bd58d957afadc522de37b14ae04c395db8a7a1b08c4a582015587d5633be324f8de97168399ab59d7113f0a74bc7412b81f7cc1007491671825840af9ff8cb146880eba1b12beb72d86be46fbc98f6b88110cd009bd6746d255a14bb0637e3a29b7204bff28236c1b9f73e501fed1eb5634bd741be120332d25e5e5850a9f1de24d01ba43b025a3351b25de50cc77f931ed8cdd0be632ad1a437ec9cf327b24eb976f91dbf68526f15bacdf8f0c1ea4a2072df9412796b34836a816760f4909b98c0e76b160d9aec6b2da060071903705820b5858c659096fcc19f2f3baef5fdd6198641a623bd43e792157b5ea3a2ecc85c8458200ca1ec2c1c2af308bd9e7a86eb12d603a26157752f3f71c337781c456e6ed0c90018a558408e554b644a2b25cb5892d07a26c273893829f1650ec33bf6809d953451c519c32cfd48d044cd897a17cdef154d5f5c9b618d9b54f8c49e170082c08c236524098209005901c05a96b747789ef6678b2f4a2a7caca92e270f736e9b621686f95dd1332005102faee21ed50cf6fa6c67e38b33df686c79c91d55f30769f7c964d98aa84cbefe0a808ee6f45faaf9badcc3f746e6a51df1aa979195871fd5ffd91037ea216803be7e7fccbf4c13038c459c7a14906ab57f3306fe155af7877c88866eede7935f642f6a72f1368c33ed5cc7607c995754af787a5af486958edb531c0ae65ce9fdce423ad88925e13ef78700950093ae707bb1100299a66a5bb15137f7ba62132ba1c9b74495aac50e1106bacb5db2bed4592f66b610c2547f485d061c6c149322b0c92bdde644eb672267fdab5533157ff398b9e16dd6a06edfd67151e18a3ac93fc28a51f9a73f8b867f5f432b1d9b5ae454ef63dea7e1a78631cf3fee1ba82db61726701ac5db1c4fee4bb6316768c82c0cdc4ebd58ccc686be882f9608592b3c718e4b5d356982a6b83433fe76d37394eff9f3a8e4773e3bab9a8b93b4ea90fa33bfbcf0dc5a21bfe64be2eefaa82c0494ab729e50596110f60ae9ad64b3eb9ddb54001b03cc264b65634c071d3b24a44322f39a9eae239fd886db8d429969433cb2d0a82d7877f174b0e154262f1af44ce5bc053b62daadd2926f957440ff39";
    const BYRON_HEADER_HEX: &str = "851a2d964a0958205c196e7394ace0449ba5a51c919369699b13896e97432894b4f0354dce8670b68483015820d09f2306c1cd4756c1a7ff3adb5dc8d7cadedf882dbcc06e098c381078449a495820080a7075fdd79c20f6da7aeeaa8a9765a0f83175851f3bb1af583bd99f84358b82035820d36a2619a672494604e11bb447cbcf5231e9f2ba25c2169177edc941bd50ad6c5820afc0da64183bf2664f3d4eec7238d524ba607faeeab24fc100eb861dba69971b58204e66280cd94d591072349bec0a3090a53aa945562efb6d08d56e53654b0e4098848218cf19545b58401bc97a2fe02c297880ce8ecfd997fe4c1ec09ee10feeee9f686760166b05281d6283468ffd93becb0c956ccddd642df9b1244c915911185fa49355f6f22bfab9811a0044850a820282840058401bc97a2fe02c297880ce8ecfd997fe4c1ec09ee10feeee9f686760166b05281d6283468ffd93becb0c956ccddd642df9b1244c915911185fa49355f6f22bfab9584061261a95b7613ee6bf2067dad77b70349729b0c50d57bc1cf30de0db4a1e73a885d0054af7c23fc6c37919dba41c602a57e2d0f9329a7954b867338d6fb2c9455840e03e62f083df5576360e60a32e22bbb07b3c8df4fcab8079f1d6f61af3954d242ba8a06516c395939f24096f3df14e103a7d9c2b80a68a9363cf1f27c7a4e30758409f9cbaa9ae2751fc9d97e7dae0cef3e2c6d740627818b735e39eadf92f83a04dc36d42c42d258450f13c0ba3e1470ede42a1f0d239a99ea284bcaa031a514a098483020000826a63617264616e6f2d736c01a058204ba92aa320c60acc9ad7b9a64f2eda55c4d2ec28e604faf186708b4f0c4e8edf";

    #[derive(Default, Clone)]
    struct CaptureBlockStore(std::sync::Arc<std::sync::Mutex<Vec<BlockHeader>>>);

    impl BlockStore for CaptureBlockStore {
        fn save_block(&mut self, pending_blocks: &[BlockHeader], _genesis: &str) -> Result<(), blockstore::Error> {
            self.0.lock().unwrap().extend_from_slice(pending_blocks);
            Ok(())
        }
        fn rollback_to(&mut self, _point: &Point) -> Result<(), blockstore::Error> {
            Ok(())
        }
        fn load_blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>, blockstore::Error> {
            Ok(Vec::new())
        }
        fn load_intersect_blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>, blockstore::Error> {
            Ok(Vec::new())
        }
        fn find_block_by_hash(&mut self, _hash_start: &str) -> Result<Option<blockstore::Block>, blockstore::Error> {
            Ok(None)
        }
        fn get_tip_slot_number(&mut self) -> Result<u64, blockstore::Error> {
            Ok(0)
        }
        fn get_eta_v_before_slot(&mut self, _slot: u64) -> Result<pallas_crypto::hash::Hash<32>, blockstore::Error> {
            unreachable!()
        }
        fn get_prev_hash_before_slot(
            &mut self,
            _slot: u64,
        ) -> Result<Option<pallas_crypto::hash::Hash<32>>, blockstore::Error> {
            unreachable!()
        }
        fn save_slots(
            &mut self,
            _epoch: u64,
            _pool_id: &str,
            _slot_qty: u64,
            _slots: &str,
            _hash: &str,
        ) -> Result<(), blockstore::Error> {
            Ok(())
        }
        fn get_current_slots(&mut self, _epoch: u64, _pool_id: &str) -> Result<(u64, String), blockstore::Error> {
            unreachable!()
        }
        fn get_previous_slots(&mut self, _epoch: u64, _pool_id: &str) -> Result<Option<String>, blockstore::Error> {
            Ok(None)
        }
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

                    let captured = CaptureBlockStore::default();
                    let mut store_observer = ChainObserver::new(
                        ChainSink::Store {
                            store: Box::new(captured.clone()),
                            pending: Vec::with_capacity(2),
                            shelley_genesis_hash: "00".repeat(32),
                        },
                        true,
                    );
                    let (continuation, block_number) = store_observer
                        .on_roll_forward(&content, &Tip(Point::Origin, 100))
                        .unwrap();
                    assert_eq!(continuation, Continuation::Proceed);
                    assert_eq!(block_number, Some(42));
                    store_observer.flush().unwrap();

                    let actual_store = captured.0.lock().unwrap().pop().expect("expected Shelley BlockHeader");
                    let expected_store = BlockHeader {
                        block_number: 42,
                        slot_number: 4200,
                        hash: *pallas_crypto::hash::Hasher::<256>::hash(&cbor),
                        prev_hash: prev_hash.map_or_else(HeaderBytes::new, |prev| HeaderBytes::from_slice(&prev)),
                        node_vkey: HeaderBytes::from_slice(&[0x11; 32]),
                        node_vrf_vkey: HeaderBytes::from_slice(&[0x22; 32]),
                        block_vrf_0: HeaderBytes::new(),
                        block_vrf_1: HeaderBytes::new(),
                        eta_vrf_0: HeaderBytes::from_slice(&[0x33; 64]),
                        eta_vrf_1: HeaderBytes::from_slice(&[0x44; 80]),
                        leader_vrf_0: HeaderBytes::from_slice(&[0x55; 64]),
                        leader_vrf_1: HeaderBytes::from_slice(&[0x66; 80]),
                        block_size: 1024,
                        block_body_hash: [0x77; 32],
                        pool_opcert: HeaderBytes::from_slice(&[0x88; 32]),
                        unknown_0: 7,
                        unknown_1: 99,
                        unknown_2: HeaderBytes::from_slice(&[0x99; 64]),
                        protocol_major_version: 6,
                        protocol_minor_version: 2,
                    };
                    assert_eq!(actual_store, expected_store);

                    let (sender, receiver) = tokio::sync::watch::channel(None);
                    let mut tip_observer = ChainObserver::new(ChainSink::Tip(sender), true);
                    let (continuation, block_number) = tip_observer
                        .on_roll_forward(&content, &Tip(Point::Origin, 100))
                        .unwrap();
                    assert_eq!(continuation, Continuation::Proceed);
                    assert_eq!(block_number, Some(42));

                    let actual_tip = receiver.borrow().clone().expect("expected Shelley tip BlockHeader");
                    let mut expected_tip = expected_store.clone();
                    expected_tip.eta_vrf_0 = HeaderBytes::new();
                    expected_tip.eta_vrf_1 = HeaderBytes::new();
                    assert_eq!(actual_tip, expected_tip);

                    let (at_tip, at_tip_block) =
                        tip_observer.on_roll_forward(&content, &Tip(Point::Origin, 42)).unwrap();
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
            let expected_eta_vrf_0 = HeaderBytes::from_slice(
                pallas_crypto::hash::Hasher::<256>::hash(&[b"N".as_slice(), &vrf_0].concat()).as_slice(),
            );
            let expected_leader_vrf_0 = HeaderBytes::from_slice(
                pallas_crypto::hash::Hasher::<256>::hash(&[b"L".as_slice(), &vrf_0].concat()).as_slice(),
            );

            for variant in [5, 6] {
                for prev_hash in [Some([0x20; 32]), None] {
                    let cbor = encode_babbage_header(prev_hash);
                    let content = HeaderContent {
                        variant,
                        byron_prefix: None,
                        cbor: cbor.clone(),
                    };

                    let captured = CaptureBlockStore::default();
                    let mut store_observer = ChainObserver::new(
                        ChainSink::Store {
                            store: Box::new(captured.clone()),
                            pending: Vec::with_capacity(2),
                            shelley_genesis_hash: "00".repeat(32),
                        },
                        false,
                    );
                    let (continuation, block_number) = store_observer
                        .on_roll_forward(&content, &Tip(Point::Origin, 100))
                        .unwrap();
                    assert_eq!(continuation, Continuation::Proceed);
                    assert_eq!(block_number, Some(84));
                    store_observer.flush().unwrap();

                    let actual_store = captured.0.lock().unwrap().pop().expect("expected Babbage BlockHeader");
                    let expected_store = BlockHeader {
                        block_number: 84,
                        slot_number: 8400,
                        hash: *pallas_crypto::hash::Hasher::<256>::hash(&cbor),
                        prev_hash: prev_hash.map_or_else(HeaderBytes::new, |prev| HeaderBytes::from_slice(&prev)),
                        node_vkey: HeaderBytes::from_slice(&[0x21; 32]),
                        node_vrf_vkey: HeaderBytes::from_slice(&[0x23; 32]),
                        block_vrf_0: HeaderBytes::from_slice(&vrf_0),
                        block_vrf_1: HeaderBytes::from_slice(&[0x45; 80]),
                        eta_vrf_0: expected_eta_vrf_0.clone(),
                        eta_vrf_1: HeaderBytes::new(),
                        leader_vrf_0: expected_leader_vrf_0.clone(),
                        leader_vrf_1: HeaderBytes::new(),
                        block_size: 2048,
                        block_body_hash: [0x56; 32],
                        pool_opcert: HeaderBytes::from_slice(&[0x67; 32]),
                        unknown_0: 12,
                        unknown_1: 140,
                        unknown_2: HeaderBytes::from_slice(&[0x78; 64]),
                        protocol_major_version: 9,
                        protocol_minor_version: 1,
                    };
                    assert_eq!(actual_store, expected_store);

                    let (sender, receiver) = tokio::sync::watch::channel(None);
                    let mut tip_observer = ChainObserver::new(ChainSink::Tip(sender), false);
                    let (continuation, block_number) = tip_observer
                        .on_roll_forward(&content, &Tip(Point::Origin, 100))
                        .unwrap();
                    assert_eq!(continuation, Continuation::Proceed);
                    assert_eq!(block_number, Some(84));

                    let actual_tip = receiver.borrow().clone().expect("expected Babbage tip BlockHeader");
                    let mut expected_tip = expected_store.clone();
                    expected_tip.eta_vrf_0 = HeaderBytes::new();
                    assert_eq!(actual_tip, expected_tip);
                }
            }
        });
    }

    #[test]
    fn on_roll_forward_matches_multi_era_header_bit_for_bit_across_shelley_to_conway_real_headers() {
        let fixtures = [
            ("shelley", 1u8, SHELLEY_HEADER_HEX),
            ("allegra", 2u8, ALLEGRA_HEADER_HEX),
            ("mary", 3u8, MARY_HEADER_HEX),
            ("alonzo", 4u8, ALONZO_HEADER_HEX),
            ("babbage", 5u8, BABBAGE_HEADER_HEX),
            ("conway", 6u8, CONWAY_HEADER_HEX),
        ];

        with_captured_logs(|| {
            for (era_name, variant, hex_cbor) in fixtures {
                let cbor = hex::decode(hex_cbor).unwrap();
                let reference = decode_multi_era_fallback(variant, &cbor, false)
                    .unwrap()
                    .expect("expected post-Byron reference header");

                let content = HeaderContent {
                    variant,
                    byron_prefix: None,
                    cbor,
                };
                let captured = CaptureBlockStore::default();
                let mut store_observer = ChainObserver::new(
                    ChainSink::Store {
                        store: Box::new(captured.clone()),
                        pending: Vec::with_capacity(1),
                        shelley_genesis_hash: "00".repeat(32),
                    },
                    false,
                );
                let (_, number) = store_observer
                    .on_roll_forward(&content, &Tip(Point::Origin, u64::MAX))
                    .unwrap();
                assert_eq!(number, Some(reference.block_number), "{era_name}");
                store_observer.flush().unwrap();
                let actual = captured.0.lock().unwrap().pop().unwrap();
                assert_eq!(actual, reference, "mismatch on real {era_name} header");
                assert!(!actual.prev_hash.is_spilled(), "{era_name}");
                assert!(!actual.node_vkey.is_spilled(), "{era_name}");
                assert!(!actual.node_vrf_vkey.is_spilled(), "{era_name}");
                assert!(!actual.block_vrf_0.is_spilled(), "{era_name}");
                assert!(!actual.block_vrf_1.is_spilled(), "{era_name}");
                assert!(!actual.eta_vrf_0.is_spilled(), "{era_name}");
                assert!(!actual.eta_vrf_1.is_spilled(), "{era_name}");
                assert!(!actual.leader_vrf_0.is_spilled(), "{era_name}");
                assert!(!actual.leader_vrf_1.is_spilled(), "{era_name}");
                assert!(!actual.pool_opcert.is_spilled(), "{era_name}");
                assert!(!actual.unknown_2.is_spilled(), "{era_name}");

                let (tip_tx, tip_rx) = tokio::sync::watch::channel(None);
                let mut tip_observer = ChainObserver::new(ChainSink::Tip(tip_tx), false);
                tip_observer
                    .on_roll_forward(&content, &Tip(Point::Origin, u64::MAX))
                    .unwrap();
                let tip_actual = tip_rx.borrow().clone().unwrap();
                let tip_reference = decode_multi_era_fallback(variant, &content.cbor, true)
                    .unwrap()
                    .unwrap();
                assert_eq!(tip_actual, tip_reference, "tip mismatch on real {era_name} header");
                assert!(tip_actual.eta_vrf_0.is_empty(), "{era_name}");
                assert!(tip_actual.eta_vrf_1.is_empty(), "{era_name}");
            }
        });
    }

    #[test]
    fn on_roll_forward_handles_indefinite_cbor_trailing_tokens_spilled_fields_and_malformed_inputs() {
        with_captured_logs(|| {
            // 1. Trailing CBOR tokens after the outer header array must never alter BlockHeader.hash.
            for (variant, base_cbor) in [
                (1u8, hex::decode(SHELLEY_HEADER_HEX).unwrap()),
                (6u8, hex::decode(CONWAY_HEADER_HEX).unwrap()),
            ] {
                let mut with_trailing = base_cbor.clone();
                with_trailing.extend_from_slice(&[0x19, 0x12, 0x34, 0x63, b'f', b'o', b'o', 0xf6]);
                let expected_hash = *Hasher::<256>::hash(&base_cbor);
                let decoded_clean = if variant <= 4 {
                    decode_shelley_header(&base_cbor, false).unwrap()
                } else {
                    decode_babbage_header(&base_cbor, false).unwrap()
                };
                let decoded_trailing = if variant <= 4 {
                    decode_shelley_header(&with_trailing, false).unwrap()
                } else {
                    decode_babbage_header(&with_trailing, false).unwrap()
                };
                assert_eq!(decoded_clean.hash, expected_hash);
                assert_eq!(decoded_trailing, decoded_clean);
                let pallas_ref = decode_multi_era_fallback(variant, &with_trailing, false)
                    .unwrap()
                    .unwrap();
                assert_eq!(decoded_trailing, pallas_ref);
            }

            // 2. Indefinite-length CBOR arrays, indefinite byte strings (including 448-byte KES signature),
            // Null prev_hash, and oversized byte fields spilling cleanly to HeaderBytes::Heap.
            let oversized_vkey = vec![0xab; 48];
            let oversized_vrf0 = vec![0xcd; 96];
            let oversized_vrf1 = vec![0xef; 112];
            let oversized_sigma = vec![0x99; 96];
            let kes_sig = [0x77u8; 448];

            let mut indef_babbage = Vec::new();
            {
                let mut e = minicbor::Encoder::new(&mut indef_babbage);
                e.begin_array().unwrap();
                e.begin_array().unwrap();
                e.u64(500).unwrap();
                e.u64(50_000).unwrap();
                e.null().unwrap();
                e.begin_bytes().unwrap();
                e.bytes(&oversized_vkey[..24]).unwrap();
                e.bytes(&oversized_vkey[24..]).unwrap();
                e.end().unwrap();
                e.bytes(&[0x22; 32]).unwrap();
                e.begin_array().unwrap();
                e.bytes(&oversized_vrf0).unwrap();
                e.bytes(&oversized_vrf1).unwrap();
                e.end().unwrap();
                e.u64(4096).unwrap();
                e.begin_bytes().unwrap();
                e.bytes(&[0x33; 16]).unwrap();
                e.bytes(&[0x33; 16]).unwrap();
                e.end().unwrap();
                e.begin_array().unwrap();
                e.bytes(&[0x44; 32]).unwrap();
                e.u64(3).unwrap();
                e.u64(50).unwrap();
                e.bytes(&oversized_sigma).unwrap();
                e.u64(999).unwrap(); // extra unknown trailing element in opcert array
                e.end().unwrap();
                e.array(2).unwrap().u64(10).unwrap().u64(0).unwrap();
                e.bool(true).unwrap(); // extra unknown trailing element in header_body array
                e.end().unwrap();
                // Indefinite-length 448-byte KES body_signature split across chunks
                e.begin_bytes().unwrap();
                e.bytes(&kes_sig[..200]).unwrap();
                e.bytes(&kes_sig[200..400]).unwrap();
                e.bytes(&kes_sig[400..]).unwrap();
                e.end().unwrap();
                e.end().unwrap();
            }

            let decoded_indef = decode_babbage_header(&indef_babbage, false).unwrap();
            let pallas_indef = decode_multi_era_fallback(6, &indef_babbage, false).unwrap().unwrap();
            assert_eq!(decoded_indef, pallas_indef);
            assert!(decoded_indef.prev_hash.is_empty());
            assert!(decoded_indef.node_vkey.is_spilled());
            assert!(decoded_indef.block_vrf_0.is_spilled());
            assert!(decoded_indef.block_vrf_1.is_spilled());
            assert!(decoded_indef.unknown_2.is_spilled());
            assert_eq!(decoded_indef.node_vkey.as_slice(), oversized_vkey.as_slice());

            // 3. Real Byron main-block header without byron_prefix still returns InvalidEra(Era::Byron).
            let real_byron = HeaderContent {
                variant: 0,
                byron_prefix: None,
                cbor: hex::decode(BYRON_HEADER_HEX).unwrap(),
            };
            let (tx, _rx) = tokio::sync::watch::channel(None);
            let mut observer = ChainObserver::new(ChainSink::Tip(tx), false);
            let err = observer
                .on_roll_forward(&real_byron, &Tip(Point::Origin, 100))
                .unwrap_err();
            assert!(matches!(
                err,
                Error::PallasTraverse(pallas_traverse::Error::InvalidEra(pallas_traverse::Era::Byron))
            ));

            // 4. Malformed CBOR rejection parity across Shelley and Conway variants.
            let mut bad_prev_hash = Vec::new();
            {
                let mut e = minicbor::Encoder::new(&mut bad_prev_hash);
                e.array(2).unwrap().array(10).unwrap().u64(1).unwrap().u64(1).unwrap();
                e.bytes(&[0xaa; 31]).unwrap(); // wrong hash size (31 != 32)
            }
            let mut non_bytes_sig = encode_babbage_header(None);
            let sig_hdr_idx = non_bytes_sig.len() - 451; // replace 0x59 0x01 0xc0 bytes header with text string 0x79
            non_bytes_sig[sig_hdr_idx] = 0x79;

            let mut unclosed_indef_sig = encode_babbage_header(None);
            unclosed_indef_sig.truncate(unclosed_indef_sig.len() - 451);
            unclosed_indef_sig.extend_from_slice(&[0x5f, 0x44, 1, 2, 3, 4]); // missing 0xff break

            let mut bad_shelley_nonce_on_tip = encode_shelley_header(None);
            // Corrupt nonce_vrf array element on ChainSink::Tip to prove skipped nonce_vrf still validates CBOR
            let nonce_idx = bad_shelley_nonce_on_tip
                .windows(3)
                .position(|w| w == [0x82, 0x58, 0x40])
                .unwrap();
            bad_shelley_nonce_on_tip[nonce_idx + 1] = 0x18; // u8 instead of bytes

            let mut undefined_prev_hash = encode_babbage_header(None);
            // Replace CBOR Null (0xf6) at prev_hash with CBOR Undefined (0xf7), which Option<Hash<32>> rejects
            let null_idx = undefined_prev_hash.iter().position(|&b| b == 0xf6).unwrap();
            undefined_prev_hash[null_idx] = 0xf7;

            let malformed_cases: &[(u8, &[u8])] = &[
                (1, &[]),
                (6, &[]),
                (1, &[0x81]),
                (6, &[0x82, 0x8a, 0x01]),
                (6, &bad_prev_hash),
                (6, &undefined_prev_hash),
                (6, &non_bytes_sig),
                (6, &unclosed_indef_sig),
                (1, &bad_shelley_nonce_on_tip),
                (1, &encode_shelley_header(None)[..200]),
                (6, &encode_babbage_header(None)[..150]),
            ];

            for &(variant, bad_cbor) in malformed_cases {
                assert!(
                    matches!(
                        MultiEraHeader::decode(variant, None, bad_cbor),
                        Err(pallas_traverse::Error::InvalidCbor(_))
                    ),
                    "expected MultiEraHeader::decode InvalidCbor for variant={variant}"
                );
                let content = HeaderContent {
                    variant,
                    byron_prefix: None,
                    cbor: bad_cbor.to_vec(),
                };
                for is_tip in [false, true] {
                    let result = if is_tip {
                        let (s, _r) = tokio::sync::watch::channel(None);
                        let mut obs = ChainObserver::new(ChainSink::Tip(s), false);
                        obs.on_roll_forward(&content, &Tip(Point::Origin, 1000))
                    } else {
                        let mut obs = ChainObserver::new(
                            ChainSink::Store {
                                store: Box::new(CaptureBlockStore::default()),
                                pending: Vec::with_capacity(1),
                                shelley_genesis_hash: "00".repeat(32),
                            },
                            false,
                        );
                        obs.on_roll_forward(&content, &Tip(Point::Origin, 1000))
                    };
                    assert!(
                        matches!(
                            result,
                            Err(Error::PallasTraverse(pallas_traverse::Error::InvalidCbor(_)))
                        ),
                        "expected InvalidCbor for variant={variant} is_tip={is_tip}, got {result:?}"
                    );
                }
            }
        });
    }

    #[test]
    fn zero_heap_allocations_per_header_across_all_post_byron_eras_and_single_vec_for_1024_batch() {
        struct NoopStore;
        impl BlockStore for NoopStore {
            fn save_block(&mut self, _pending: &[BlockHeader], _genesis: &str) -> Result<(), blockstore::Error> {
                Ok(())
            }
            fn rollback_to(&mut self, _point: &Point) -> Result<(), blockstore::Error> {
                Ok(())
            }
            fn load_blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>, blockstore::Error> {
                Ok(Vec::new())
            }
            fn load_intersect_blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>, blockstore::Error> {
                Ok(Vec::new())
            }
            fn find_block_by_hash(&mut self, _hash: &str) -> Result<Option<blockstore::Block>, blockstore::Error> {
                Ok(None)
            }
            fn get_tip_slot_number(&mut self) -> Result<u64, blockstore::Error> {
                Ok(0)
            }
            fn get_eta_v_before_slot(
                &mut self,
                _slot: u64,
            ) -> Result<pallas_crypto::hash::Hash<32>, blockstore::Error> {
                unreachable!()
            }
            fn get_prev_hash_before_slot(
                &mut self,
                _slot: u64,
            ) -> Result<Option<pallas_crypto::hash::Hash<32>>, blockstore::Error> {
                unreachable!()
            }
            fn save_slots(
                &mut self,
                _epoch: u64,
                _pool_id: &str,
                _slot_qty: u64,
                _slots: &str,
                _hash: &str,
            ) -> Result<(), blockstore::Error> {
                Ok(())
            }
            fn get_current_slots(&mut self, _epoch: u64, _pool_id: &str) -> Result<(u64, String), blockstore::Error> {
                unreachable!()
            }
            fn get_previous_slots(&mut self, _epoch: u64, _pool_id: &str) -> Result<Option<String>, blockstore::Error> {
                Ok(None)
            }
        }

        let era_contents: Vec<(&str, HeaderContent)> = [
            ("shelley", 1u8, SHELLEY_HEADER_HEX),
            ("allegra", 2u8, ALLEGRA_HEADER_HEX),
            ("mary", 3u8, MARY_HEADER_HEX),
            ("alonzo", 4u8, ALONZO_HEADER_HEX),
            ("babbage", 5u8, BABBAGE_HEADER_HEX),
            ("conway", 6u8, CONWAY_HEADER_HEX),
        ]
        .into_iter()
        .map(|(name, variant, hex_str)| {
            (
                name,
                HeaderContent {
                    variant,
                    byron_prefix: None,
                    cbor: hex::decode(hex_str).unwrap(),
                },
            )
        })
        .collect();

        let far_tip = Tip(Point::Origin, u64::MAX);

        let suppress_log = Instant::now()
            .checked_add(Duration::from_secs(3600))
            .unwrap_or_else(Instant::now);

        // 1. Verify 0 heap allocations per header across Shelley..=Conway on both ChainSink::Store and ChainSink::Tip.
        let mut store_observer = ChainObserver {
            sink: ChainSink::Store {
                store: Box::new(NoopStore),
                pending: Vec::with_capacity(1024),
                shelley_genesis_hash: "00".repeat(32),
            },
            last_log_time: suppress_log,
            exit_when_tip_reached: false,
        };
        let (tip_tx, _tip_rx) = tokio::sync::watch::channel(Some(header(0, 0, 0, 0)));
        let mut tip_observer = ChainObserver {
            sink: ChainSink::Tip(tip_tx),
            last_log_time: suppress_log,
            exit_when_tip_reached: false,
        };
        // Warm up the watch channel once outside measurement so first-lock platform initialization
        // (e.g. macOS synchronization primitives) does not skew per-header allocation counts.
        tip_observer.on_roll_forward(&era_contents[0].1, &far_tip).unwrap();

        for (era_name, content) in &era_contents {
            store_observer.last_log_time = suppress_log;
            let (res, store_allocs) =
                crate::test_alloc::measure_allocations(|| store_observer.on_roll_forward(content, &far_tip));
            res.unwrap();
            assert_eq!(store_allocs, 0, "ChainSink::Store allocated on {era_name}");

            tip_observer.last_log_time = suppress_log;
            let (res, tip_allocs) =
                crate::test_alloc::measure_allocations(|| tip_observer.on_roll_forward(content, &far_tip));
            res.unwrap();
            assert_eq!(tip_allocs, 0, "ChainSink::Tip allocated on {era_name}");
        }

        // 2. Verify buffering 1,024 headers in ChainSink::Store retains 1 Vec<BlockHeader> allocation.
        let conway_content = &era_contents[5].1;
        let box_store: Box<dyn BlockStore + Send> = Box::new(NoopStore);
        let genesis = "00".repeat(32);
        let (_, batch_allocs) = crate::test_alloc::measure_allocations(|| {
            let mut batch_observer = ChainObserver {
                sink: ChainSink::Store {
                    store: box_store,
                    pending: Vec::with_capacity(1024),
                    shelley_genesis_hash: genesis,
                },
                last_log_time: suppress_log,
                exit_when_tip_reached: false,
            };
            for _ in 0..1024 {
                batch_observer.last_log_time = suppress_log;
                batch_observer.on_roll_forward(conway_content, &far_tip).unwrap();
            }
        });
        assert_eq!(
            batch_allocs, 1,
            "expected exactly 1 Vec<BlockHeader> allocation for 1,024 buffered headers, got {batch_allocs}"
        );

        // 3. Measure 100,000 Conway headers in release/opt-level=2 mode and verify 0 allocations across all 100k.
        const BENCH_HEADERS: usize = 100_000;
        let started = Instant::now();
        let (_, total_100k_allocs) = crate::test_alloc::measure_allocations(|| {
            for _ in 0..BENCH_HEADERS {
                store_observer.last_log_time = suppress_log;
                std::hint::black_box(store_observer.on_roll_forward(conway_content, &far_tip).unwrap());
            }
        });
        let elapsed = started.elapsed();
        eprintln!(
            "100,000 Conway headers on_roll_forward (ChainSink::Store): {:?} ({total_100k_allocs} heap allocations)",
            elapsed
        );
        assert_eq!(total_100k_allocs, 0);

        // 4. Measure combined 100,000 Conway header on_roll_forward + Redb ChainRecord serialization with 0 allocations.
        let mut prev_eta_v = pallas_crypto::hash::Hash::from([0x11; 32]);
        let combined_started = Instant::now();
        let (_, combined_100k_allocs) = crate::test_alloc::measure_allocations(|| {
            for _ in 0..BENCH_HEADERS {
                store_observer.last_log_time = suppress_log;
                store_observer.on_roll_forward(conway_content, &far_tip).unwrap();
                if let ChainSink::Store { pending, .. } = &mut store_observer.sink {
                    let hdr = pending.last().unwrap();
                    let (next_eta_v, encoded_len) =
                        crate::nodeclient::blockstore::redb::encode_header_chain_record_for_test(hdr, prev_eta_v);
                    prev_eta_v = next_eta_v;
                    std::hint::black_box(encoded_len);
                    pending.clear();
                }
            }
        });
        let combined_elapsed = combined_started.elapsed();
        eprintln!(
            "100,000 Conway headers on_roll_forward + Redb ChainRecord encode: {:?} ({combined_100k_allocs} heap allocations)",
            combined_elapsed
        );
        assert_eq!(combined_100k_allocs, 0);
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
            let mut client =
                pipeline::PipelinedChainSyncClient::new(client_plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC));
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
            let mut client =
                pipeline::PipelinedChainSyncClient::new(client_plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC));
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
            let mut client =
                pipeline::PipelinedChainSyncClient::new(client_plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC));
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
            let mut client =
                pipeline::PipelinedChainSyncClient::new(client_plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC));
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
            let mut client =
                pipeline::PipelinedChainSyncClient::new(client_plexer.subscribe_client(PROTOCOL_N2N_CHAIN_SYNC));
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

    #[test]
    fn dijkstra_node12_headers_decode_with_exact_praos2_hashes_and_version_info() {
        let cases = [
            (
                "dijkstra-node12-empty.block",
                include_str!("../../../tests/data/dijkstra/dijkstra-node12-empty.block"),
                59u64,
                1u64,
                "ef1f7af884c9c9f56bd128758b4183f4f47c00b559957e1c9bb407f3e1ab53ff",
            ),
            (
                "dijkstra-node12-payment.block",
                include_str!("../../../tests/data/dijkstra/dijkstra-node12-payment.block"),
                116u64,
                30u64,
                "d299d0efd16fc5fa11ffb53dee6b44b5b71bc0009db84c24d9b871ca19f9aff0",
            ),
            (
                "dijkstra-node12-subtx.block",
                include_str!("../../../tests/data/dijkstra/dijkstra-node12-subtx.block"),
                189u64,
                64u64,
                "2cc49b62ff5b0539952b403e9e88e3bca8e9d8a94f7e0ced71186bfc031da86e",
            ),
        ];

        for (name, hex_str, expected_slot, expected_number, expected_hash) in cases {
            let block_cbor = hex::decode(hex_str.trim()).expect("valid fixture hex");
            let block = pallas_traverse::MultiEraBlock::decode(&block_cbor).expect("decode node 12.0.1 block");
            let header_cbor = block.header().cbor().to_vec();

            let full = decode_multi_era_fallback(7, &header_cbor, false)
                .expect("decode dijkstra header")
                .expect("dijkstra header should not be skipped");
            assert_eq!(full.slot_number, expected_slot, "{name}");
            assert_eq!(full.block_number, expected_number, "{name}");
            assert_eq!(hex::encode(full.hash), expected_hash, "{name}");
            assert_eq!(full.protocol_major_version, 12, "{name}");
            assert_eq!(full.protocol_minor_version, 786_704, "{name}");
            assert_eq!(full.eta_vrf_0.len(), 32, "{name}");
            assert_eq!(full.leader_vrf_0.len(), 32, "{name}");

            let tip_only = decode_multi_era_fallback(7, &header_cbor, true)
                .expect("decode dijkstra header for tip")
                .expect("dijkstra header should not be skipped");
            assert_eq!(hex::encode(tip_only.hash), expected_hash, "{name}");
            assert!(tip_only.eta_vrf_0.is_empty(), "{name}");
            assert_eq!(tip_only.leader_vrf_0, full.leader_vrf_0, "{name}");

            let captured = CaptureBlockStore::default();
            let mut observer = ChainObserver::new(
                ChainSink::Store {
                    store: Box::new(captured.clone()),
                    pending: Vec::new(),
                    shelley_genesis_hash: "00".repeat(32),
                },
                false,
            );
            let content = HeaderContent {
                variant: 7,
                byron_prefix: None,
                cbor: header_cbor,
            };
            let (_, number) = observer
                .on_roll_forward(&content, &Tip(Point::Origin, expected_number))
                .expect("on_roll_forward dijkstra");
            assert_eq!(number, Some(expected_number), "{name}");
            observer.flush().expect("flush dijkstra");
            let saved = captured.0.lock().unwrap();
            assert_eq!(saved.len(), 1, "{name}");
            assert_eq!(saved[0], full, "{name}");
        }
    }

    #[test]
    fn retryable_rejects_multiplexer_decoding_and_encoding_errors() {
        use pallas_network::multiplexer;

        let non_retryable = [
            Error::ChainSync(chainsync::ClientError::Plexer(multiplexer::Error::Decoding(
                "size limit exceeded".into(),
            ))),
            Error::ChainSync(chainsync::ClientError::Plexer(multiplexer::Error::Encoding(
                "encode failed".into(),
            ))),
            Error::HandshakeProtocol(handshake::Error::Plexer(multiplexer::Error::Decoding(
                "bad handshake".into(),
            ))),
            Error::HandshakeProtocol(handshake::Error::Plexer(multiplexer::Error::Encoding(
                "bad handshake".into(),
            ))),
            Error::KeepAlive(keepalive::ClientError::Plexer(multiplexer::Error::Decoding(
                "bad keepalive".into(),
            ))),
            Error::KeepAlive(keepalive::ClientError::Plexer(multiplexer::Error::Encoding(
                "bad keepalive".into(),
            ))),
            Error::Peer(pallas_network::facades::Error::PlexerFailure(
                multiplexer::Error::Decoding("bad frame".into()),
            )),
            Error::Peer(pallas_network::facades::Error::PlexerFailure(
                multiplexer::Error::Encoding("bad frame".into()),
            )),
            Error::Peer(pallas_network::facades::Error::KeepAliveClientLoop(
                keepalive::ClientError::Plexer(multiplexer::Error::Decoding("bad keepalive".into())),
            )),
            Error::Peer(pallas_network::facades::Error::KeepAliveClientLoop(
                keepalive::ClientError::Plexer(multiplexer::Error::Encoding("bad keepalive".into())),
            )),
        ];
        for error in &non_retryable {
            assert!(!retryable(error), "expected non-retryable for {error:?}");
        }

        let still_retryable = [
            Error::ChainSync(chainsync::ClientError::Plexer(multiplexer::Error::EmptyBearer)),
            Error::HandshakeProtocol(handshake::Error::Plexer(multiplexer::Error::AgentDequeue)),
            Error::KeepAlive(keepalive::ClientError::Plexer(multiplexer::Error::EmptyBearer)),
            Error::Peer(pallas_network::facades::Error::PlexerFailure(
                multiplexer::Error::EmptyBearer,
            )),
            Error::Peer(pallas_network::facades::Error::KeepAliveClientLoop(
                keepalive::ClientError::Plexer(multiplexer::Error::AgentDequeue),
            )),
        ];
        for error in &still_retryable {
            assert!(retryable(error), "expected retryable for {error:?}");
        }
    }
}
