use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use bech32::{Bech32, Hrp};
use minicbor::data::{Tag, Type};
use pallas_network::facades::NodeClient;
use pallas_network::miniprotocols::handshake;
use pallas_network::miniprotocols::localstate::queries_v16::{
    self, BlockQuery, HardForkQuery, LedgerQuery, Request, StakeSnapshots, Stakes,
};
use pallas_network::miniprotocols::localstate::{ClientError, Message, State};
use pallas_network::miniprotocols::localtxsubmission::SMaybe;
use pallas_network::miniprotocols::{PROTOCOL_N2C_HANDSHAKE, PROTOCOL_N2C_STATE_QUERY};
use pallas_network::multiplexer::{self, AgentChannel, Bearer, ChannelBuffer, Plexer, RunningPlexer};
use thiserror::Error;
use tracing::debug;

type RawCbor = queries_v16::Proposals;

const CBOR_BREAK: u8 = 0xff;
const CBOR_TAG_EMBEDDED: u64 = 24;
const MAX_SKIP_DEPTH: usize = 1024;
const INLINE_CREDENTIAL_CAP: usize = 29;
const INLINE_POOL_CAP: usize = 28;
const STAKE_KEY_STACK_CAP: usize = 64;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

#[derive(Clone, Debug)]
enum CompactBytes<const N: usize> {
    Inline { len: u8, buf: [u8; N] },
    Heap(Box<[u8]>),
}

impl<const N: usize> CompactBytes<N> {
    fn from_slice(bytes: &[u8]) -> Self {
        if bytes.len() <= N {
            let mut buf = [0u8; N];
            buf[..bytes.len()].copy_from_slice(bytes);
            Self::Inline {
                len: bytes.len() as u8,
                buf,
            }
        } else {
            Self::Heap(Box::from(bytes))
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..usize::from(*len)],
            Self::Heap(bytes) => bytes,
        }
    }
}

impl<const N: usize> PartialEq for CompactBytes<N> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const N: usize> Eq for CompactBytes<N> {}

impl<const N: usize> Hash for CompactBytes<N> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

impl<const N: usize> PartialOrd for CompactBytes<N> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<const N: usize> Ord for CompactBytes<N> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_slice().cmp(other.as_slice())
    }
}

trait AsyncByteSource {
    async fn fill_buf(&mut self) -> Result<&[u8], Error>;
    fn consume(&mut self, amt: usize);
}

struct SegmentSource {
    channel: AgentChannel,
    chunk: Vec<u8>,
    pos: usize,
}

impl SegmentSource {
    fn new(channel: AgentChannel) -> Self {
        Self {
            channel,
            chunk: Vec::new(),
            pos: 0,
        }
    }

    fn has_buffered_bytes(&self) -> bool {
        self.pos < self.chunk.len()
    }

    fn into_channel(self) -> AgentChannel {
        self.channel
    }
}

impl AsyncByteSource for SegmentSource {
    async fn fill_buf(&mut self) -> Result<&[u8], Error> {
        while self.pos >= self.chunk.len() {
            // Release the consumed segment allocation immediately before waiting.
            self.chunk = Vec::new();
            self.pos = 0;
            self.chunk = self
                .channel
                .dequeue_chunk()
                .await
                .map_err(|err| Error::ClientFailure(ClientError::Plexer(err)))?;
        }
        Ok(&self.chunk[self.pos..])
    }

    fn consume(&mut self, amt: usize) {
        self.pos += amt;
        if self.pos >= self.chunk.len() {
            self.chunk = Vec::new();
            self.pos = 0;
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum SkipFrame {
    Definite(u128),
    IndefArray,
    IndefMap { expecting_value: bool },
}

struct CborStream<S> {
    source: S,
    skip_stack: Vec<SkipFrame>,
    scratch: Vec<u8>,
}

impl<S: AsyncByteSource> CborStream<S> {
    fn new(source: S) -> Self {
        Self {
            source,
            skip_stack: Vec::new(),
            scratch: Vec::new(),
        }
    }

    fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }

    fn into_source(self) -> S {
        self.source
    }

    async fn peek_u8(&mut self) -> Result<u8, Error> {
        let buf = self.source.fill_buf().await?;
        buf.first()
            .copied()
            .ok_or_else(|| Error::CborDecode(minicbor::decode::Error::end_of_input()))
    }

    async fn read_u8(&mut self) -> Result<u8, Error> {
        let b = self.peek_u8().await?;
        self.source.consume(1);
        Ok(b)
    }

    async fn read_exact(&mut self, mut dst: &mut [u8]) -> Result<(), Error> {
        while !dst.is_empty() {
            let buf = self.source.fill_buf().await?;
            if buf.is_empty() {
                return Err(Error::CborDecode(minicbor::decode::Error::end_of_input()));
            }
            let take = buf.len().min(dst.len());
            dst[..take].copy_from_slice(&buf[..take]);
            self.source.consume(take);
            dst = &mut dst[take..];
        }
        Ok(())
    }

    async fn read_arg(&mut self, info: u8) -> Result<u64, Error> {
        match info {
            0..=23 => Ok(u64::from(info)),
            24 => Ok(u64::from(self.read_u8().await?)),
            25 => {
                let mut buf = [0u8; 2];
                self.read_exact(&mut buf).await?;
                Ok(u64::from(u16::from_be_bytes(buf)))
            }
            26 => {
                let mut buf = [0u8; 4];
                self.read_exact(&mut buf).await?;
                Ok(u64::from(u32::from_be_bytes(buf)))
            }
            27 => {
                let mut buf = [0u8; 8];
                self.read_exact(&mut buf).await?;
                Ok(u64::from_be_bytes(buf))
            }
            other => Err(Error::CborDecode(
                minicbor::decode::Error::type_mismatch(Type::Unknown(other))
                    .with_message("invalid CBOR additional info"),
            )),
        }
    }

    async fn u64(&mut self) -> Result<u64, Error> {
        let initial = self.read_u8().await?;
        if (initial >> 5) != 0 {
            return Err(Error::CborDecode(
                minicbor::decode::Error::type_mismatch(cbor_type_hint(initial)).with_message("expected u64"),
            ));
        }
        self.read_arg(initial & 0x1f).await
    }

    async fn u16(&mut self) -> Result<u16, Error> {
        let value = self.u64().await?;
        u16::try_from(value).map_err(|_| Error::CborDecode(minicbor::decode::Error::message("u16 overflow")))
    }

    async fn u8(&mut self) -> Result<u8, Error> {
        let value = self.u64().await?;
        u8::try_from(value).map_err(|_| Error::CborDecode(minicbor::decode::Error::message("u8 overflow")))
    }

    async fn array(&mut self) -> Result<Option<u64>, Error> {
        let initial = self.read_u8().await?;
        if (initial >> 5) != 4 {
            return Err(Error::CborDecode(
                minicbor::decode::Error::type_mismatch(cbor_type_hint(initial)).with_message("expected array"),
            ));
        }
        match initial & 0x1f {
            31 => Ok(None),
            info => Ok(Some(self.read_arg(info).await?)),
        }
    }

    async fn expect_array(&mut self, expected: u64) -> Result<(), Error> {
        let actual = self.array().await?.unwrap_or(0);
        if actual != expected {
            return Err(Error::UnexpectedArrayLength { expected, actual });
        }
        Ok(())
    }

    async fn map(&mut self) -> Result<Option<u64>, Error> {
        let initial = self.read_u8().await?;
        if (initial >> 5) != 5 {
            return Err(Error::CborDecode(
                minicbor::decode::Error::type_mismatch(cbor_type_hint(initial)).with_message("expected map"),
            ));
        }
        match initial & 0x1f {
            31 => Ok(None),
            info => Ok(Some(self.read_arg(info).await?)),
        }
    }

    async fn map_entry(&mut self, remaining: &mut Option<u64>) -> Result<bool, Error> {
        if let Some(count) = remaining {
            if *count == 0 {
                return Ok(false);
            }
            *count -= 1;
            Ok(true)
        } else if self.peek_u8().await? == CBOR_BREAK {
            self.source.consume(1);
            Ok(false)
        } else {
            Ok(true)
        }
    }

    async fn tag(&mut self) -> Result<Tag, Error> {
        let initial = self.read_u8().await?;
        if (initial >> 5) != 6 {
            return Err(Error::CborDecode(
                minicbor::decode::Error::type_mismatch(cbor_type_hint(initial)).with_message("expected tag"),
            ));
        }
        Ok(Tag::new(self.read_arg(initial & 0x1f).await?))
    }

    async fn expect_break(&mut self) -> Result<(), Error> {
        let initial = self.read_u8().await?;
        if initial != CBOR_BREAK {
            return Err(Error::CborDecode(
                minicbor::decode::Error::type_mismatch(cbor_type_hint(initial)).with_message("expected break"),
            ));
        }
        Ok(())
    }

    async fn definite_bytes_len(&mut self) -> Result<u64, Error> {
        let initial = self.read_u8().await?;
        let info = initial & 0x1f;
        if (initial >> 5) != 2 || info == 31 {
            return Err(Error::CborDecode(
                minicbor::decode::Error::type_mismatch(cbor_type_hint(initial))
                    .with_message("expected bytes (definite length)"),
            ));
        }
        self.read_arg(info).await
    }

    async fn definite_text_len(&mut self) -> Result<u64, Error> {
        let initial = self.read_u8().await?;
        let info = initial & 0x1f;
        if (initial >> 5) != 3 || info == 31 {
            return Err(Error::CborDecode(
                minicbor::decode::Error::type_mismatch(cbor_type_hint(initial))
                    .with_message("expected text (definite length)"),
            ));
        }
        self.read_arg(info).await
    }

    async fn bytes_mode(&mut self) -> Result<BytesSourceMode, Error> {
        let initial = self.read_u8().await?;
        if (initial >> 5) != 2 {
            return Err(Error::CborDecode(
                minicbor::decode::Error::type_mismatch(cbor_type_hint(initial)).with_message("expected bytes"),
            ));
        }
        match initial & 0x1f {
            31 => Ok(BytesSourceMode::Indefinite {
                chunk_remaining: 0,
                done: false,
            }),
            info => Ok(BytesSourceMode::Definite {
                remaining: self.read_arg(info).await?,
            }),
        }
    }

    async fn read_stake_key_stack<'a>(
        &'a mut self,
        network_id: u8,
        stack_buf: &'a mut [u8; STAKE_KEY_STACK_CAP],
    ) -> Result<&'a [u8], Error> {
        self.expect_array(2).await?;
        let prefix = match self.u8().await? {
            0 => 0xe0,
            1 => 0xf0,
            value => return Err(Error::Snapshot(format!("Unknown address type: {}", value))),
        } | network_id;
        let len = self.definite_bytes_len().await?;
        if let Ok(len_usize) = usize::try_from(len) {
            if len_usize < STAKE_KEY_STACK_CAP {
                stack_buf[0] = prefix;
                self.read_exact(&mut stack_buf[1..1 + len_usize]).await?;
                return Ok(&stack_buf[..1 + len_usize]);
            }
        }
        let mut remaining = usize::try_from(len)
            .map_err(|_| Error::CborDecode(minicbor::decode::Error::message("stake key length overflow")))?;
        self.scratch.clear();
        self.scratch.push(prefix);
        while remaining > 0 {
            let buf = self.source.fill_buf().await?;
            if buf.is_empty() {
                return Err(Error::CborDecode(minicbor::decode::Error::end_of_input()));
            }
            let take = buf.len().min(remaining);
            self.scratch.extend_from_slice(&buf[..take]);
            self.source.consume(take);
            remaining -= take;
        }
        Ok(&self.scratch)
    }

    async fn stake_key_compact(&mut self, network_id: u8) -> Result<CompactBytes<INLINE_CREDENTIAL_CAP>, Error> {
        let mut stack_buf = [0u8; STAKE_KEY_STACK_CAP];
        let slice = self.read_stake_key_stack(network_id, &mut stack_buf).await?;
        Ok(CompactBytes::from_slice(slice))
    }

    async fn pool_id_compact(&mut self) -> Result<CompactBytes<INLINE_POOL_CAP>, Error> {
        let len = self.definite_bytes_len().await?;
        if let Ok(len_usize) = usize::try_from(len) {
            if len_usize <= INLINE_POOL_CAP {
                let mut buf = [0u8; INLINE_POOL_CAP];
                self.read_exact(&mut buf[..len_usize]).await?;
                return Ok(CompactBytes::Inline {
                    len: len_usize as u8,
                    buf,
                });
            }
        }
        let mut remaining = usize::try_from(len)
            .map_err(|_| Error::CborDecode(minicbor::decode::Error::message("pool id length overflow")))?;
        self.scratch.clear();
        while remaining > 0 {
            let buf = self.source.fill_buf().await?;
            if buf.is_empty() {
                return Err(Error::CborDecode(minicbor::decode::Error::end_of_input()));
            }
            let take = buf.len().min(remaining);
            self.scratch.extend_from_slice(&buf[..take]);
            self.source.consume(take);
            remaining -= take;
        }
        Ok(CompactBytes::from_slice(&self.scratch))
    }

    async fn skip_raw_bytes(&mut self, mut remaining: u64) -> Result<(), Error> {
        while remaining > 0 {
            let buf = self.source.fill_buf().await?;
            if buf.is_empty() {
                return Err(Error::CborDecode(minicbor::decode::Error::end_of_input()));
            }
            let take = (buf.len() as u64).min(remaining) as usize;
            self.source.consume(take);
            remaining -= take as u64;
        }
        Ok(())
    }

    async fn skip_utf8_bytes(&mut self, mut remaining: u64) -> Result<(), Error> {
        let mut tail = [0u8; 4];
        let mut tail_len = 0usize;
        while remaining > 0 {
            let buf = self.source.fill_buf().await?;
            if buf.is_empty() {
                return Err(Error::CborDecode(minicbor::decode::Error::end_of_input()));
            }
            let take = (buf.len() as u64).min(remaining) as usize;
            let mut slice = &buf[..take];

            while tail_len > 0 && !slice.is_empty() {
                tail[tail_len] = slice[0];
                tail_len += 1;
                slice = &slice[1..];
                match std::str::from_utf8(&tail[..tail_len]) {
                    Ok(_) => tail_len = 0,
                    Err(err) if err.error_len().is_some() => {
                        return Err(Error::CborDecode(minicbor::decode::Error::custom(err)));
                    }
                    Err(_) => {}
                }
            }

            if !slice.is_empty() {
                match std::str::from_utf8(slice) {
                    Ok(_) => {}
                    Err(err) if err.error_len().is_some() => {
                        return Err(Error::CborDecode(minicbor::decode::Error::custom(err)));
                    }
                    Err(err) => {
                        let incomplete = &slice[err.valid_up_to()..];
                        tail[..incomplete.len()].copy_from_slice(incomplete);
                        tail_len = incomplete.len();
                    }
                }
            }

            self.source.consume(take);
            remaining -= take as u64;
        }

        if tail_len > 0 {
            if let Err(err) = std::str::from_utf8(&tail[..tail_len]) {
                return Err(Error::CborDecode(minicbor::decode::Error::custom(err)));
            }
        }
        Ok(())
    }

    fn consume_parent_slot(&mut self) -> Result<(), Error> {
        match self.skip_stack.last_mut() {
            Some(SkipFrame::Definite(remaining)) => {
                if *remaining <= 1 {
                    self.skip_stack.pop();
                } else {
                    *remaining -= 1;
                }
                Ok(())
            }
            Some(SkipFrame::IndefArray) => Ok(()),
            Some(SkipFrame::IndefMap { expecting_value }) => {
                *expecting_value = !*expecting_value;
                Ok(())
            }
            None => Err(Error::CborDecode(minicbor::decode::Error::message(
                "internal CBOR skip stack underflow",
            ))),
        }
    }

    fn push_skip_frame(&mut self, frame: SkipFrame) -> Result<(), Error> {
        if let SkipFrame::Definite(items) = frame {
            if items == 0 {
                return Ok(());
            }
            if let Some(SkipFrame::Definite(existing)) = self.skip_stack.last_mut() {
                *existing = existing.saturating_add(items);
                return Ok(());
            }
        }
        if self.skip_stack.len() >= MAX_SKIP_DEPTH {
            return Err(Error::CborDecode(minicbor::decode::Error::message(
                "CBOR container nesting exceeds maximum skip depth",
            )));
        }
        self.skip_stack.push(frame);
        Ok(())
    }

    async fn skip_values(&mut self, count: u64) -> Result<(), Error> {
        if count == 0 {
            return Ok(());
        }
        self.skip_stack.clear();
        self.skip_stack.push(SkipFrame::Definite(u128::from(count)));

        while let Some(&top) = self.skip_stack.last() {
            if matches!(top, SkipFrame::Definite(0)) {
                self.skip_stack.pop();
                continue;
            }

            let initial = self.read_u8().await?;
            if initial == CBOR_BREAK {
                match self.skip_stack.last() {
                    Some(SkipFrame::IndefArray) | Some(SkipFrame::IndefMap { expecting_value: false }) => {
                        self.skip_stack.pop();
                        continue;
                    }
                    _ => {
                        return Err(Error::CborDecode(
                            minicbor::decode::Error::type_mismatch(Type::Break).with_message("unexpected break"),
                        ));
                    }
                }
            }

            let major = initial >> 5;
            let info = initial & 0x1f;

            if info == 31 {
                match major {
                    2 => {
                        self.consume_parent_slot()?;
                        while self.peek_u8().await? != CBOR_BREAK {
                            let chunk_len = self.definite_bytes_len().await?;
                            self.skip_raw_bytes(chunk_len).await?;
                        }
                        self.source.consume(1);
                    }
                    3 => {
                        self.consume_parent_slot()?;
                        while self.peek_u8().await? != CBOR_BREAK {
                            let chunk_len = self.definite_text_len().await?;
                            self.skip_utf8_bytes(chunk_len).await?;
                        }
                        self.source.consume(1);
                    }
                    4 => {
                        self.consume_parent_slot()?;
                        self.push_skip_frame(SkipFrame::IndefArray)?;
                    }
                    5 => {
                        self.consume_parent_slot()?;
                        self.push_skip_frame(SkipFrame::IndefMap { expecting_value: false })?;
                    }
                    _ => {
                        return Err(Error::CborDecode(
                            minicbor::decode::Error::type_mismatch(cbor_type_hint(initial))
                                .with_message("malformed indefinite CBOR header"),
                        ));
                    }
                }
                continue;
            }

            let arg = self.read_arg(info).await?;
            match major {
                0 | 1 | 7 => {
                    self.consume_parent_slot()?;
                }
                2 => {
                    self.consume_parent_slot()?;
                    self.skip_raw_bytes(arg).await?;
                }
                3 => {
                    self.consume_parent_slot()?;
                    self.skip_utf8_bytes(arg).await?;
                }
                4 => {
                    self.consume_parent_slot()?;
                    self.push_skip_frame(SkipFrame::Definite(u128::from(arg)))?;
                }
                5 => {
                    self.consume_parent_slot()?;
                    self.push_skip_frame(SkipFrame::Definite(u128::from(arg) * 2))?;
                }
                6 => {
                    self.consume_parent_slot()?;
                    self.push_skip_frame(SkipFrame::Definite(1))?;
                }
                _ => unreachable!(),
            }
        }

        Ok(())
    }
}

fn cbor_type_hint(initial: u8) -> Type {
    match initial {
        0x00..=0x18 => Type::U8,
        0x19 => Type::U16,
        0x1a => Type::U32,
        0x1b => Type::U64,
        0x20..=0x37 => Type::I8,
        0x38..=0x3b => Type::Int,
        0x40..=0x5b => Type::Bytes,
        0x5f => Type::BytesIndef,
        0x60..=0x7b => Type::String,
        0x7f => Type::StringIndef,
        0x80..=0x9b => Type::Array,
        0x9f => Type::ArrayIndef,
        0xa0..=0xbb => Type::Map,
        0xbf => Type::MapIndef,
        0xc0..=0xdb => Type::Tag,
        0xe0..=0xf3 | 0xf8 => Type::Simple,
        0xf4 | 0xf5 => Type::Bool,
        0xf6 => Type::Null,
        0xf7 => Type::Undefined,
        0xf9 => Type::F16,
        0xfa => Type::F32,
        0xfb => Type::F64,
        0xff => Type::Break,
        other => Type::Unknown(other),
    }
}

#[derive(Clone, Copy, Debug)]
enum BytesSourceMode {
    Definite { remaining: u64 },
    Indefinite { chunk_remaining: u64, done: bool },
}

struct Tag24ByteSource<'a, S> {
    outer: &'a mut CborStream<S>,
    mode: BytesSourceMode,
}

impl<'a, S: AsyncByteSource> Tag24ByteSource<'a, S> {
    fn new(outer: &'a mut CborStream<S>, mode: BytesSourceMode) -> Self {
        Self { outer, mode }
    }

    async fn finish(self) -> Result<(), Error> {
        match self.mode {
            BytesSourceMode::Definite { remaining } => {
                if remaining != 0 {
                    return Err(Error::Snapshot("Trailing snapshot CBOR data".into()));
                }
                Ok(())
            }
            BytesSourceMode::Indefinite {
                chunk_remaining,
                mut done,
            } => {
                if chunk_remaining != 0 {
                    return Err(Error::Snapshot("Trailing snapshot CBOR data".into()));
                }
                while !done {
                    if self.outer.peek_u8().await? == CBOR_BREAK {
                        self.outer.source_mut().consume(1);
                        done = true;
                    } else {
                        let len = self.outer.definite_bytes_len().await?;
                        if len != 0 {
                            return Err(Error::Snapshot("Trailing snapshot CBOR data".into()));
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

impl<S: AsyncByteSource> AsyncByteSource for Tag24ByteSource<'_, S> {
    async fn fill_buf(&mut self) -> Result<&[u8], Error> {
        match &mut self.mode {
            BytesSourceMode::Definite { remaining } => {
                if *remaining == 0 {
                    return Ok(&[]);
                }
                let buf = self.outer.source_mut().fill_buf().await?;
                let take = (buf.len() as u64).min(*remaining) as usize;
                Ok(&buf[..take])
            }
            BytesSourceMode::Indefinite { chunk_remaining, done } => {
                while *chunk_remaining == 0 && !*done {
                    if self.outer.peek_u8().await? == CBOR_BREAK {
                        self.outer.source_mut().consume(1);
                        *done = true;
                        return Ok(&[]);
                    }
                    *chunk_remaining = self.outer.definite_bytes_len().await?;
                }
                if *done {
                    return Ok(&[]);
                }
                let buf = self.outer.source_mut().fill_buf().await?;
                let take = (buf.len() as u64).min(*chunk_remaining) as usize;
                Ok(&buf[..take])
            }
        }
    }

    fn consume(&mut self, amt: usize) {
        match &mut self.mode {
            BytesSourceMode::Definite { remaining } => {
                *remaining -= amt as u64;
            }
            BytesSourceMode::Indefinite { chunk_remaining, .. } => {
                *chunk_remaining -= amt as u64;
            }
        }
        self.outer.source_mut().consume(amt);
    }
}

#[cfg(unix)]
async fn connect_bearer(socket_path: &Path) -> Result<Bearer, pallas_network::facades::Error> {
    Bearer::connect_unix(socket_path)
        .await
        .map_err(pallas_network::facades::Error::ConnectFailure)
}

#[cfg(windows)]
async fn connect_bearer(socket_path: &Path) -> Result<Bearer, pallas_network::facades::Error> {
    let pipe_name = socket_path.as_os_str().to_os_string();
    tokio::task::spawn_blocking(move || Bearer::connect_named_pipe(pipe_name))
        .await
        .map_err(|err| pallas_network::facades::Error::ConnectFailure(std::io::Error::other(err)))?
        .map_err(pallas_network::facades::Error::ConnectFailure)
}

struct ResultEnvelopeState {
    outer_indef: bool,
    extra_list_items: Option<u64>,
}

struct NodeSnapshotSession {
    plexer: RunningPlexer,
    _handshake: handshake::N2CClient,
    state: State,
    outer: Option<CborStream<SegmentSource>>,
    envelope: Option<ResultEnvelopeState>,
}

impl NodeSnapshotSession {
    async fn connect_and_query(socket_path: &Path, network_magic: u64) -> Result<Self, Error> {
        let bearer = connect_bearer(socket_path).await?;
        let mut plexer = Plexer::new(bearer);
        let hs_channel = plexer.subscribe_client(PROTOCOL_N2C_HANDSHAKE);
        let sq_channel = plexer.subscribe_client(PROTOCOL_N2C_STATE_QUERY);
        let running = plexer.spawn();

        let mut hs_client = handshake::Client::new(hs_channel);
        let versions = handshake::n2c::VersionTable::v10_and_above(network_magic);
        match hs_client.handshake(versions).await {
            Ok(handshake::Confirmation::Accepted(_, _)) => {}
            Ok(handshake::Confirmation::Rejected(_)) => {
                running.abort().await;
                return Err(pallas_network::facades::Error::IncompatibleVersion.into());
            }
            Ok(handshake::Confirmation::QueryReply(_)) => {
                running.abort().await;
                return Err(pallas_network::facades::Error::HandshakeProtocol(handshake::Error::InvalidInbound).into());
            }
            Err(err) => {
                running.abort().await;
                return Err(pallas_network::facades::Error::HandshakeProtocol(err).into());
            }
        }

        let mut sq_buf = ChannelBuffer::new(sq_channel);
        let mut state = State::Idle;

        let setup_result: Result<(), Error> = async {
            state = State::Acquiring;
            sq_buf
                .send_msg_chunks(&Message::Acquire(None))
                .await
                .map_err(ClientError::Plexer)?;
            match sq_buf.recv_full_msg::<Message>().await.map_err(ClientError::Plexer)? {
                Message::Acquired => {}
                Message::Failure(failure) => {
                    state = State::Idle;
                    return Err(ClientError::from(failure).into());
                }
                _ => return Err(ClientError::InvalidInbound.into()),
            }

            let era_request = Request::LedgerQuery(LedgerQuery::HardForkQuery(HardForkQuery::GetCurrentEra));
            state = State::Querying;
            sq_buf
                .send_msg_chunks(&Message::Query(RawCbor::from_encode(era_request)))
                .await
                .map_err(ClientError::Plexer)?;
            let era_cbor = match sq_buf.recv_full_msg::<Message>().await.map_err(ClientError::Plexer)? {
                Message::Result(result) => {
                    state = State::Acquired;
                    result
                }
                _ => return Err(ClientError::InvalidInbound.into()),
            };
            let era: queries_v16::Era = era_cbor.into_decode().map_err(ClientError::InvalidCbor)?;
            debug!("Current era: {}", era);

            let snapshot_request = Request::LedgerQuery(LedgerQuery::BlockQuery(
                era,
                BlockQuery::GetCBOR(Box::new(BlockQuery::DebugNewEpochState)),
            ));
            state = State::Querying;
            sq_buf
                .send_msg_chunks(&Message::Query(RawCbor::from_encode(snapshot_request)))
                .await
                .map_err(ClientError::Plexer)?;
            Ok(())
        }
        .await;

        if let Err(err) = setup_result {
            if matches!(state, State::Idle) {
                let _ = sq_buf.send_msg_chunks(&Message::Done).await;
                tokio::task::yield_now().await;
            }
            drop(sq_buf);
            running.abort().await;
            return Err(err);
        }

        let channel = sq_buf.unwrap();
        Ok(Self {
            plexer: running,
            _handshake: hs_client,
            state,
            outer: Some(CborStream::new(SegmentSource::new(channel))),
            envelope: None,
        })
    }

    async fn open_payload(&mut self) -> Result<Tag24ByteSource<'_, SegmentSource>, Error> {
        let outer = self
            .outer
            .as_mut()
            .ok_or_else(|| Error::Snapshot("Missing snapshot channel stream".into()))?;

        let outer_len = outer
            .array()
            .await
            .map_err(|err| map_wire_envelope_error(err, "malformed Message::Result array"))?;
        if outer_len == Some(0) {
            return Err(
                ClientError::Plexer(multiplexer::Error::Decoding("empty localstate message array".into())).into(),
            );
        }

        let label = outer
            .u16()
            .await
            .map_err(|err| map_wire_envelope_error(err, "malformed localstate message tag"))?;
        if label != 4 {
            return match label {
                0..=3 | 5..=9 => Err(ClientError::InvalidInbound.into()),
                _ => Err(ClientError::Plexer(multiplexer::Error::Decoding(
                    "unknown variant for localstate message".into(),
                ))
                .into()),
            };
        }

        let outer_indef = match outer_len {
            Some(2) => false,
            None => true,
            Some(_) => {
                return Err(ClientError::Plexer(multiplexer::Error::Decoding(
                    "unexpected Message::Result array length".into(),
                ))
                .into());
            }
        };

        let list_len = outer.array().await?;
        let extra_list_items = match list_len {
            Some(0) => {
                if outer_indef {
                    outer.expect_break().await?;
                }
                if outer.source_mut().has_buffered_bytes() {
                    return Err(Error::Snapshot("Trailing snapshot CBOR data".into()));
                }
                self.state = State::Acquired;
                return Err(Error::Snapshot("Node returned no snapshot CBOR".into()));
            }
            Some(n) => Some(n - 1),
            None => {
                if outer.peek_u8().await? == CBOR_BREAK {
                    outer.source_mut().consume(1);
                    if outer_indef {
                        outer.expect_break().await?;
                    }
                    if outer.source_mut().has_buffered_bytes() {
                        return Err(Error::Snapshot("Trailing snapshot CBOR data".into()));
                    }
                    self.state = State::Acquired;
                    return Err(Error::Snapshot("Node returned no snapshot CBOR".into()));
                }
                None
            }
        };

        let tag = outer.tag().await?;
        if tag.as_u64() != CBOR_TAG_EMBEDDED {
            return Err(Error::CborDecode(
                minicbor::decode::Error::tag_mismatch(tag).with_message("expected CBOR tag 24"),
            ));
        }

        let mode = outer.bytes_mode().await?;
        self.envelope = Some(ResultEnvelopeState {
            outer_indef,
            extra_list_items,
        });
        Ok(Tag24ByteSource::new(outer, mode))
    }

    async fn finish_envelope(&mut self) -> Result<(), Error> {
        let envelope = self
            .envelope
            .take()
            .ok_or_else(|| Error::Snapshot("Missing Message::Result envelope state".into()))?;
        let outer = self
            .outer
            .as_mut()
            .ok_or_else(|| Error::Snapshot("Missing snapshot channel stream".into()))?;

        match envelope.extra_list_items {
            Some(0) => {}
            Some(remaining) => outer.skip_values(remaining).await?,
            None => {
                while outer.peek_u8().await? != CBOR_BREAK {
                    outer.skip_values(1).await?;
                }
                outer.source_mut().consume(1);
            }
        }

        if envelope.outer_indef {
            outer.expect_break().await?;
        }
        if outer.source_mut().has_buffered_bytes() {
            return Err(Error::Snapshot("Trailing snapshot CBOR data".into()));
        }

        self.state = State::Acquired;
        Ok(())
    }

    async fn close(mut self) -> Result<(), Error> {
        // Release and Done are valid only after the complete Message::Result has been consumed;
        // any in-flight transfer or decode error immediately aborts the owning multiplexer below.
        let cleanup = async {
            if matches!(self.state, State::Acquired | State::Idle) {
                if let Some(outer) = self.outer.take() {
                    let mut buf = ChannelBuffer::new(outer.into_source().into_channel());
                    if matches!(self.state, State::Acquired) {
                        buf.send_msg_chunks(&Message::Release)
                            .await
                            .map_err(ClientError::Plexer)?;
                        self.state = State::Idle;
                    }
                    if matches!(self.state, State::Idle) {
                        buf.send_msg_chunks(&Message::Done).await.map_err(ClientError::Plexer)?;
                        self.state = State::Done;
                        tokio::task::yield_now().await;
                    }
                }
            }
            Ok::<(), Error>(())
        }
        .await;
        drop(self.outer);
        drop(self._handshake);
        self.plexer.abort().await;
        cleanup
    }
}

fn map_wire_envelope_error(err: Error, context: &str) -> Error {
    match err {
        Error::CborDecode(cbor_err) => Error::ClientFailure(ClientError::Plexer(multiplexer::Error::Decoding(
            format!("{context}: {cbor_err}"),
        ))),
        other => other,
    }
}

async fn enter_selected_snapshot<S: AsyncByteSource>(
    decoder: &mut CborStream<S>,
    snapshot: Snapshot,
) -> Result<u64, Error> {
    decoder.expect_array(7).await?;
    decoder.skip_values(3).await?;
    decoder.expect_array(4).await?;
    decoder.skip_values(2).await?;
    decoder.expect_array(4).await?;
    let index = match snapshot {
        Snapshot::Mark => 0,
        Snapshot::Set => 1,
        Snapshot::Go => 2,
    };
    decoder.skip_values(index).await?;
    decoder.expect_array(3).await?;
    Ok(index)
}

async fn skip_remaining_envelope<S: AsyncByteSource>(
    decoder: &mut CborStream<S>,
    snapshot_remaining: u64,
    selected_index: u64,
) -> Result<(), Error> {
    // Remaining items inside SnapShot (3), SnapShots (4 -> 3 - index), EpochState (1), and NewEpochState (3).
    let total_remaining = snapshot_remaining + (3 - selected_index) + 1 + 3;
    decoder.skip_values(total_remaining).await
}

async fn stream_stake_entries<S: AsyncByteSource>(
    decoder: &mut CborStream<S>,
    snapshot: Snapshot,
    network_id: u8,
    hrp: Hrp,
    output: &Path,
    writer: &mut Option<AtomicCsvWriter>,
) -> Result<(), Error> {
    let selected_index = enter_selected_snapshot(decoder, snapshot).await?;
    let mut remaining = decoder.map().await?;
    let csv = writer.insert(AtomicCsvWriter::create(output)?);
    let mut key_buf = [0u8; STAKE_KEY_STACK_CAP];

    while decoder.map_entry(&mut remaining).await? {
        let address = {
            let key = decoder.read_stake_key_stack(network_id, &mut key_buf).await?;
            bech32::encode::<Bech32>(hrp, key)?
        };
        let amount = decoder.u64().await?;
        writeln!(csv.buf_mut(), "{},{},", address, amount)?;
    }

    skip_remaining_envelope(decoder, 2, selected_index).await
}

type PoolTotals = (Vec<(CompactBytes<INLINE_POOL_CAP>, u64)>, u64);

async fn collect_pool_snapshot<S: AsyncByteSource>(
    decoder: &mut CborStream<S>,
    snapshot: Snapshot,
    network_id: u8,
) -> Result<PoolTotals, Error> {
    let selected_index = enter_selected_snapshot(decoder, snapshot).await?;

    let mut stake_remaining = decoder.map().await?;
    let mut amounts: HashMap<CompactBytes<INLINE_CREDENTIAL_CAP>, u64> = HashMap::new();
    while decoder.map_entry(&mut stake_remaining).await? {
        let key = decoder.stake_key_compact(network_id).await?;
        let amount = decoder.u64().await?;
        amounts.insert(key, amount);
    }

    let mut deleg_remaining = decoder.map().await?;
    let mut pools: HashMap<CompactBytes<INLINE_POOL_CAP>, u64> = HashMap::new();
    let mut total = 0u64;
    while decoder.map_entry(&mut deleg_remaining).await? {
        let key = decoder.stake_key_compact(network_id).await?;
        let pool = decoder.pool_id_compact().await?;
        let amount = amounts
            .get(&key)
            .ok_or_else(|| Error::Snapshot("Missing stake amount for delegated address".into()))?;
        let pool_total = pools.entry(pool).or_default();
        *pool_total = pool_total
            .checked_add(*amount)
            .ok_or_else(|| Error::Snapshot("Pool stake overflow".into()))?;
        total = total
            .checked_add(*amount)
            .ok_or_else(|| Error::Snapshot("Total stake overflow".into()))?;
    }
    drop(amounts);

    skip_remaining_envelope(decoder, 1, selected_index).await?;

    let mut pools: Vec<_> = pools.into_iter().filter(|(_, amount)| *amount > 0).collect();
    pools.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok((pools, total))
}

fn write_sorted_pool_csv<T: AsRef<[u8]> + Ord>(
    output: &Path,
    mut pools: Vec<(T, u64)>,
    total: u64,
) -> Result<(), Error> {
    pools.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    write_snapshot_atomic(output, |out| {
        for (pool, amount) in pools {
            writeln!(out, "{},{},{},", hex::encode(pool.as_ref()), amount, total)?;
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

async fn pool_stake_dump_streaming(
    socket_path: &Path,
    network_magic: u64,
    snapshot: Snapshot,
    network_id: u8,
    output: &Path,
) -> Result<(), Error> {
    let mut session = NodeSnapshotSession::connect_and_query(socket_path, network_magic).await?;
    let result = async {
        let payload = session.open_payload().await?;
        let mut decoder = CborStream::new(payload);
        let totals = collect_pool_snapshot(&mut decoder, snapshot, network_id).await?;
        decoder.into_source().finish().await?;
        session.finish_envelope().await?;
        Ok::<PoolTotals, Error>(totals)
    }
    .await;
    let cleanup = session.close().await;
    let (pools, total) = result?;
    cleanup?;

    write_snapshot_atomic(output, |out| {
        for (pool, amount) in pools {
            writeln!(out, "{},{},{},", hex::encode(pool.as_slice()), amount, total)?;
        }
        Ok(())
    })
}

pub(crate) async fn dump(
    socket_path: &Path,
    network_magic: u64,
    name: &str,
    network_id: u8,
    stake_prefix: &str,
    output_file: &str,
) -> Result<(), Error> {
    let snapshot = Snapshot::parse(name)?;
    let hrp = Hrp::parse(stake_prefix)?;
    let output = Path::new(output_file);
    validate_output_path(output)?;

    let mut writer: Option<AtomicCsvWriter> = None;
    let mut session = NodeSnapshotSession::connect_and_query(socket_path, network_magic).await?;
    let result = async {
        let payload = session.open_payload().await?;
        let mut decoder = CborStream::new(payload);
        stream_stake_entries(&mut decoder, snapshot, network_id, hrp, output, &mut writer).await?;
        decoder.into_source().finish().await?;
        session.finish_envelope().await
    }
    .await;
    let cleanup = session.close().await;
    result?;
    cleanup?;

    if let Some(writer) = writer {
        writer.commit()?;
    }
    Ok(())
}

pub(crate) async fn pool_stake_dump(
    socket_path: &Path,
    network_magic: u64,
    name: &str,
    network_id: u8,
    output_file: &str,
) -> Result<(), Error> {
    let snapshot = Snapshot::parse(name)?;
    let output = Path::new(output_file);
    validate_output_path(output)?;

    match fetch_stake_snapshots(socket_path, network_magic).await? {
        DirectStakeSnapshots::Snapshots(snapshots) => write_stake_snapshots(output, snapshots, snapshot),
        DirectStakeSnapshots::Unsupported(err) => {
            debug!("GetStakeSnapshots failed ({err}); falling back to streaming DebugNewEpochState");
            pool_stake_dump_streaming(socket_path, network_magic, snapshot, network_id, output).await
        }
    }
}

fn validate_output_path(output: &Path) -> Result<(), Error> {
    output
        .file_name()
        .map(|_| ())
        .ok_or_else(|| Error::Snapshot("Output path has no filename".into()))
}

struct AtomicCsvWriter {
    output: PathBuf,
    temporary: PathBuf,
    out: Option<BufWriter<File>>,
    committed: bool,
}

impl AtomicCsvWriter {
    fn create(output: &Path) -> Result<Self, Error> {
        let filename = output
            .file_name()
            .ok_or_else(|| Error::Snapshot("Output path has no filename".into()))?;
        let mut temporary_name = std::ffi::OsString::from(".");
        temporary_name.push(filename);
        temporary_name.push(format!(".{}.tmp", uuid::Uuid::now_v7()));
        let temporary = output.with_file_name(temporary_name);
        let file = OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        Ok(Self {
            output: output.to_path_buf(),
            temporary,
            out: Some(BufWriter::new(file)),
            committed: false,
        })
    }

    fn buf_mut(&mut self) -> &mut BufWriter<File> {
        self.out.as_mut().expect("AtomicCsvWriter buffer already closed")
    }

    fn commit(mut self) -> Result<(), Error> {
        let mut out = self.out.take().expect("AtomicCsvWriter buffer already closed");
        let sync_result = (|| {
            out.flush()?;
            out.get_ref().sync_all()?;
            drop(out);
            std::fs::rename(&self.temporary, &self.output)?;
            Ok(())
        })();
        if sync_result.is_ok() {
            self.committed = true;
        } else {
            self.committed = true;
            std::fs::remove_file(&self.temporary)?;
        }
        sync_result
    }
}

impl Drop for AtomicCsvWriter {
    fn drop(&mut self) {
        drop(self.out.take());
        if !self.committed {
            let _ = std::fs::remove_file(&self.temporary);
        }
    }
}

fn write_snapshot_atomic(
    output: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut writer = AtomicCsvWriter::create(output)?;
    write(writer.buf_mut())?;
    writer.commit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    struct SliceChunkSource<'a> {
        bytes: &'a [u8],
        pos: usize,
        chunk_size: usize,
    }

    impl<'a> SliceChunkSource<'a> {
        fn new(bytes: &'a [u8], chunk_size: usize) -> Self {
            Self {
                bytes,
                pos: 0,
                chunk_size: chunk_size.max(1),
            }
        }

        fn has_remaining(&self) -> bool {
            self.pos < self.bytes.len()
        }
    }

    impl AsyncByteSource for SliceChunkSource<'_> {
        async fn fill_buf(&mut self) -> Result<&[u8], Error> {
            if self.pos >= self.bytes.len() {
                return Ok(&[]);
            }
            let end = self.bytes.len().min(self.pos.saturating_add(self.chunk_size));
            Ok(&self.bytes[self.pos..end])
        }

        fn consume(&mut self, amt: usize) {
            self.pos += amt;
        }
    }

    fn poll_ready<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let mut cx = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("slice-backed future unexpectedly yielded Pending"),
        }
    }

    fn write_stake_snapshot_chunked(
        output: &Path,
        bytes: &[u8],
        snapshot: Snapshot,
        network_id: u8,
        hrp: Hrp,
        chunk_size: usize,
    ) -> Result<(), Error> {
        poll_ready(async {
            let mut writer = None;
            let mut decoder = CborStream::new(SliceChunkSource::new(bytes, chunk_size));
            stream_stake_entries(&mut decoder, snapshot, network_id, hrp, output, &mut writer).await?;
            if decoder.into_source().has_remaining() {
                return Err(Error::Snapshot("Trailing snapshot CBOR data".into()));
            }
            if let Some(writer) = writer {
                writer.commit()?;
            }
            Ok(())
        })
    }

    fn write_stake_snapshot(
        output: &Path,
        bytes: &[u8],
        snapshot: Snapshot,
        network_id: u8,
        hrp: Hrp,
    ) -> Result<(), Error> {
        write_stake_snapshot_chunked(output, bytes, snapshot, network_id, hrp, usize::MAX)
    }

    fn write_pool_snapshot_chunked(
        output: &Path,
        bytes: &[u8],
        snapshot: Snapshot,
        network_id: u8,
        chunk_size: usize,
    ) -> Result<(), Error> {
        poll_ready(async {
            let mut decoder = CborStream::new(SliceChunkSource::new(bytes, chunk_size));
            let (pools, total) = collect_pool_snapshot(&mut decoder, snapshot, network_id).await?;
            if decoder.into_source().has_remaining() {
                return Err(Error::Snapshot("Trailing snapshot CBOR data".into()));
            }
            write_snapshot_atomic(output, |out| {
                for (pool, amount) in pools {
                    writeln!(out, "{},{},{},", hex::encode(pool.as_slice()), amount, total)?;
                }
                Ok(())
            })
        })
    }

    fn write_pool_snapshot(output: &Path, bytes: &[u8], snapshot: Snapshot, network_id: u8) -> Result<(), Error> {
        write_pool_snapshot_chunked(output, bytes, snapshot, network_id, usize::MAX)
    }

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

    #[tokio::test]
    async fn invalid_prefix_and_output_path_precede_connection() {
        let socket = PathBuf::from("/nonexistent/cncli-snapshot-test.socket");
        assert!(matches!(
            dump(&socket, 0, "mark", 1, "invalid prefix!", "unused.csv").await,
            Err(Error::Bech32(_))
        ));
        assert!(matches!(
            dump(&socket, 0, "mark", 1, "stake", "").await,
            Err(Error::Snapshot(_))
        ));
        assert!(matches!(
            pool_stake_dump(&socket, 0, "mark", 1, "").await,
            Err(Error::Snapshot(_))
        ));
    }

    fn distinct_snapshots_fixture(indefinite_maps: bool) -> Vec<u8> {
        let mut e = minicbor::Encoder::new(Vec::new());
        e.array(7).unwrap();
        // nesEL, nesBprev, nesBcur with nested containers/tags
        e.u64(512).unwrap();
        e.map(1).unwrap().bytes(&[0xaa; 28]).unwrap().u64(10).unwrap();
        e.begin_map()
            .unwrap()
            .bytes(&[0xbb; 28])
            .unwrap()
            .u64(20)
            .unwrap()
            .end()
            .unwrap();

        // EpochState [AccountState, LedgerState, SnapShots, NonMyopic]
        e.array(4).unwrap();
        e.array(2)
            .unwrap()
            .u64(1_000_000_000)
            .unwrap()
            .u64(2_000_000_000)
            .unwrap();
        // Rich LedgerState exercising nested definite/indefinite containers, tags, strings, floats, simple values
        e.array(3).unwrap();
        e.tag(Tag::new(258)).unwrap().begin_array().unwrap();
        e.bytes(&[0xde; 70]).unwrap();
        e.str("cardano-ledger-utxo-🦀-anchor").unwrap();
        e.begin_bytes()
            .unwrap()
            .bytes(&[1, 2, 3])
            .unwrap()
            .bytes(&[4, 5])
            .unwrap()
            .end()
            .unwrap();
        e.begin_str()
            .unwrap()
            .str("hel")
            .unwrap()
            .str("lo 🌍")
            .unwrap()
            .end()
            .unwrap();
        e.end().unwrap();
        e.begin_map().unwrap();
        e.i64(-999_999).unwrap().bool(true).unwrap();
        e.u64(7).unwrap().null().unwrap();
        e.u64(8).unwrap().f64(1.5).unwrap();
        e.end().unwrap();
        e.tag(Tag::new(24)).unwrap().bytes(&[0x82, 0x01, 0x02]).unwrap();

        // SnapShots: [mark, set, go, feeSS]
        e.array(4).unwrap();
        for (idx, base_amount) in [
            (1u8, 100_000_000u64),
            (2u8, 250_000_000_000u64),
            (3u8, 9_000_000_000_000u64),
        ] {
            e.array(3).unwrap();
            // ssStake: 2 delegators (key hash type 0 and script hash type 1)
            if indefinite_maps {
                e.begin_map().unwrap();
            } else {
                e.map(2).unwrap();
            }
            e.array(2)
                .unwrap()
                .u8(0)
                .unwrap()
                .bytes(&[idx; 28])
                .unwrap()
                .u64(base_amount)
                .unwrap();
            e.array(2)
                .unwrap()
                .u8(1)
                .unwrap()
                .bytes(&[idx + 10; 28])
                .unwrap()
                .u64(base_amount * 2)
                .unwrap();
            if indefinite_maps {
                e.end().unwrap();
                e.begin_map().unwrap();
            } else {
                e.map(2).unwrap();
            }
            // ssDelegations: delegate to two distinct pools (or same pool for Mark to test summing)
            let pool_a = [idx + 0x20; 28];
            let pool_b = if idx == 1 { pool_a } else { [idx + 0x30; 28] };
            e.array(2)
                .unwrap()
                .u8(0)
                .unwrap()
                .bytes(&[idx; 28])
                .unwrap()
                .bytes(&pool_a)
                .unwrap();
            e.array(2)
                .unwrap()
                .u8(1)
                .unwrap()
                .bytes(&[idx + 10; 28])
                .unwrap()
                .bytes(&pool_b)
                .unwrap();
            if indefinite_maps {
                e.end().unwrap();
            }
            // ssPoolParams
            e.map(1).unwrap().bytes(&pool_a).unwrap().str("pool-params").unwrap();
        }
        // feeSS
        e.u64(55_000).unwrap();
        // NonMyopic
        e.array(2).unwrap().map(0).unwrap().u64(0).unwrap();
        // nesRu, nesPd, stashedAVVMAddresses
        e.array(1).unwrap().u8(0).unwrap();
        e.map(0).unwrap();
        e.map(0).unwrap();
        e.into_writer()
    }

    #[tokio::test]
    async fn chunk_splits_across_headers_credentials_indefinite_maps_and_snapshots() {
        let directory = std::env::temp_dir().join(format!("cncli-snapshot-chunks-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&directory).unwrap();
        let stake_out = directory.join("stake.csv");
        let pool_out = directory.join("pool.csv");
        let hrp = Hrp::parse("stake").unwrap();

        for indefinite in [false, true] {
            let payload = distinct_snapshots_fixture(indefinite);
            for snapshot in [Snapshot::Mark, Snapshot::Set, Snapshot::Go] {
                write_stake_snapshot(&stake_out, &payload, snapshot, 1, hrp).unwrap();
                let baseline_stake = std::fs::read_to_string(&stake_out).unwrap();
                write_pool_snapshot(&pool_out, &payload, snapshot, 1).unwrap();
                let baseline_pool = std::fs::read_to_string(&pool_out).unwrap();

                // Split at 1-byte, 2-byte, 7-byte, and 29-byte boundaries to slice every CBOR head,
                // 28-byte credential, UTF-8 multibyte codepoint, and map break token.
                for chunk_size in [1usize, 2, 7, 29, 64] {
                    write_stake_snapshot_chunked(&stake_out, &payload, snapshot, 1, hrp, chunk_size).unwrap();
                    assert_eq!(std::fs::read_to_string(&stake_out).unwrap(), baseline_stake);

                    write_pool_snapshot_chunked(&pool_out, &payload, snapshot, 1, chunk_size).unwrap();
                    assert_eq!(std::fs::read_to_string(&pool_out).unwrap(), baseline_pool);
                }
            }
        }

        // Trailing byte after valid 7-element NewEpochState must fail and preserve prior CSV.
        let mut trailing = distinct_snapshots_fixture(false);
        trailing.push(0x00);
        let prior = b"prior-intact-csv\n";
        std::fs::write(&stake_out, prior).unwrap();
        assert!(write_stake_snapshot_chunked(&stake_out, &trailing, Snapshot::Set, 1, hrp, 3).is_err());
        assert_eq!(std::fs::read(&stake_out).unwrap(), prior);
        assert!(write_pool_snapshot_chunked(&stake_out, &trailing, Snapshot::Set, 1, 3).is_err());
        assert_eq!(std::fs::read(&stake_out).unwrap(), prior);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 2);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pool_stake_rejects_overflows_and_sorts_deterministically() {
        let directory = std::env::temp_dir().join(format!("cncli-pool-overflow-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&directory).unwrap();
        let output = directory.join("pools.csv");
        let previous = b"keep-me\n";
        std::fs::write(&output, previous).unwrap();

        let build_pool_fixture = |amounts: &[([u8; 28], u64)], delegs: &[([u8; 28], [u8; 28])]| {
            let mut e = minicbor::Encoder::new(Vec::new());
            e.array(7).unwrap().u8(0).unwrap().u8(0).unwrap().u8(0).unwrap();
            e.array(4).unwrap().u8(0).unwrap().u8(0).unwrap().array(4).unwrap();
            for i in 0..3 {
                e.array(3).unwrap();
                if i == 0 {
                    e.map(amounts.len() as u64).unwrap();
                    for (cred, amt) in amounts {
                        e.array(2)
                            .unwrap()
                            .u8(0)
                            .unwrap()
                            .bytes(cred)
                            .unwrap()
                            .u64(*amt)
                            .unwrap();
                    }
                    e.map(delegs.len() as u64).unwrap();
                    for (cred, pool) in delegs {
                        e.array(2)
                            .unwrap()
                            .u8(0)
                            .unwrap()
                            .bytes(cred)
                            .unwrap()
                            .bytes(pool)
                            .unwrap();
                    }
                } else {
                    e.map(0).unwrap().map(0).unwrap();
                }
                e.map(0).unwrap();
            }
            for _ in 0..5 {
                e.u8(0).unwrap();
            }
            e.into_writer()
        };

        // Pool stake overflow (same pool receives u64::MAX + 1)
        let overflow_pool = build_pool_fixture(
            &[([1; 28], u64::MAX), ([2; 28], 1)],
            &[([1; 28], [0xaa; 28]), ([2; 28], [0xaa; 28])],
        );
        assert!(matches!(
            write_pool_snapshot(&output, &overflow_pool, Snapshot::Mark, 1),
            Err(Error::Snapshot(msg)) if msg.contains("Pool stake overflow")
        ));
        assert_eq!(std::fs::read(&output).unwrap(), previous);

        // Total stake overflow across two distinct pools
        let overflow_total = build_pool_fixture(
            &[([1; 28], u64::MAX), ([2; 28], 1)],
            &[([1; 28], [0xaa; 28]), ([2; 28], [0xbb; 28])],
        );
        assert!(matches!(
            write_pool_snapshot(&output, &overflow_total, Snapshot::Mark, 1),
            Err(Error::Snapshot(msg)) if msg.contains("Total stake overflow")
        ));
        assert_eq!(std::fs::read(&output).unwrap(), previous);

        // Deterministic sort: descending by stake, tie-breaker ascending by pool bytes
        let sorted = build_pool_fixture(
            &[([1; 28], 50), ([2; 28], 100), ([3; 28], 50)],
            &[([1; 28], [0xbb; 28]), ([2; 28], [0xcc; 28]), ([3; 28], [0xaa; 28])],
        );
        write_pool_snapshot(&output, &sorted, Snapshot::Mark, 1).unwrap();
        let expected = format!(
            "{},100,200,\n{},50,200,\n{},50,200,\n",
            "cc".repeat(28),
            "aa".repeat(28),
            "bb".repeat(28),
        );
        assert_eq!(std::fs::read_to_string(&output).unwrap(), expected);

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    mod unix_n2c_tests {
        use super::*;
        use pallas_network::miniprotocols::localstate::ClientQueryRequest;
        use pallas_network::multiplexer::MAX_SEGMENT_PAYLOAD_LENGTH;
        use tokio::net::UnixListener;

        enum MockReply {
            Valid(Vec<u8>),
            EmptyList,
            DisconnectAfterBytes(Vec<u8>, usize),
            RawResultBody(Vec<u8>),
        }

        fn encode_tag24_result(cbor: &[u8]) -> Vec<u8> {
            let mut result_list = Vec::with_capacity(cbor.len() + 16);
            let mut e = minicbor::Encoder::new(&mut result_list);
            e.array(1).unwrap().tag(Tag::new(24)).unwrap().bytes(cbor).unwrap();
            let mut wire = Vec::with_capacity(result_list.len() + 4);
            let mut me = minicbor::Encoder::new(&mut wire);
            me.array(2).unwrap().u16(4).unwrap();
            wire.extend_from_slice(&result_list);
            wire
        }

        const MAX_PORTABLE_SUN_PATH_LEN: usize = 100;
        const MAX_SOCKET_DIR_LEN: usize = 75;

        fn resolve_unix_socket_dir(base_temp: &Path, prefix: &str) -> PathBuf {
            let uuid_hex = uuid::Uuid::now_v7().simple().to_string();
            let dir_name = format!("{prefix}-{}", &uuid_hex[16..]);
            let candidate = base_temp.join(&dir_name);
            if candidate.as_os_str().len() <= MAX_SOCKET_DIR_LEN {
                candidate
            } else {
                PathBuf::from("/tmp").join(&dir_name)
            }
        }

        pub(super) fn create_unix_socket_dir(prefix: &str) -> PathBuf {
            let dir = resolve_unix_socket_dir(&std::env::temp_dir(), prefix);
            std::fs::create_dir(&dir).unwrap();
            dir
        }

        fn bind_unix_listener(socket_path: &Path) -> UnixListener {
            assert!(
                socket_path.as_os_str().len() < MAX_PORTABLE_SUN_PATH_LEN,
                "Unix socket path ({} bytes) exceeds portable SUN_LEN budget: {}",
                socket_path.as_os_str().len(),
                socket_path.display()
            );
            UnixListener::bind(socket_path).unwrap()
        }

        async fn spawn_mock_n2c_node(
            socket_path: &Path,
            magic: u64,
            reply: MockReply,
            expect_clean_release_done: bool,
        ) -> tokio::task::JoinHandle<()> {
            let listener = bind_unix_listener(socket_path);
            tokio::spawn(async move {
                let (bearer, _) = Bearer::accept_unix(&listener).await.unwrap();
                let mut plexer = Plexer::new(bearer);
                let hs_ch = plexer.subscribe_server(PROTOCOL_N2C_HANDSHAKE);
                let sq_ch = plexer.subscribe_server(PROTOCOL_N2C_STATE_QUERY);
                let running = plexer.spawn();

                let mut hs = handshake::N2CServer::new(hs_ch);
                let accepted = hs
                    .handshake_negotiated(handshake::n2c::VersionTable::v10_and_above(magic))
                    .await
                    .unwrap();
                if accepted.is_none() {
                    running.abort().await;
                    return;
                }

                let mut sq = pallas_network::miniprotocols::localstate::Server::new(sq_ch);
                let acquire = sq.recv_while_idle().await.unwrap();
                assert!(acquire.is_some());
                sq.send_acquired().await.unwrap();

                // Query 1: GetCurrentEra -> Era 6 (Conway)
                match sq.recv_while_acquired().await.unwrap() {
                    ClientQueryRequest::Query(_) => {
                        sq.send_result(RawCbor::from_encode(6u16)).await.unwrap();
                    }
                    other => panic!("expected GetCurrentEra query, got {other:?}"),
                }

                // Query 2: GetCBOR(DebugNewEpochState)
                match sq.recv_while_acquired().await.unwrap() {
                    ClientQueryRequest::Query(_) => {}
                    other => panic!("expected DebugNewEpochState query, got {other:?}"),
                }

                // To stream arbitrary multi-segment / truncated wire frames, send directly via
                // a fresh server protocol or via Server::send_result for structured replies.
                match reply {
                    MockReply::EmptyList => {
                        let empty: Vec<u8> = minicbor::to_vec(Vec::<u8>::new()).unwrap();
                        // Empty CBOR array `0x80`
                        let _ = empty;
                        sq.send_result(RawCbor::from(vec![0x80])).await.unwrap();
                    }
                    MockReply::Valid(nes) => {
                        let mut list = Vec::with_capacity(nes.len() + 16);
                        let mut e = minicbor::Encoder::new(&mut list);
                        e.array(1).unwrap().tag(Tag::new(24)).unwrap().bytes(&nes).unwrap();
                        sq.send_result(RawCbor::from(list)).await.unwrap();
                    }
                    MockReply::RawResultBody(raw_body) => {
                        sq.send_result(RawCbor::from(raw_body)).await.unwrap();
                    }
                    MockReply::DisconnectAfterBytes(nes, cut) => {
                        let wire = encode_tag24_result(&nes);
                        // Drop Server and abort mid-transfer by closing socket directly? Server owns sq_ch,
                        // so we test mid-stream disconnect in raw-channel test below; here send truncated inner bytes.
                        let _ = wire;
                        let mut list = Vec::new();
                        let mut e = minicbor::Encoder::new(&mut list);
                        e.array(1)
                            .unwrap()
                            .tag(Tag::new(24))
                            .unwrap()
                            .bytes(&nes[..cut])
                            .unwrap();
                        sq.send_result(RawCbor::from(list)).await.unwrap();
                    }
                }

                if expect_clean_release_done {
                    assert!(matches!(
                        sq.recv_while_acquired().await.unwrap(),
                        ClientQueryRequest::Release
                    ));
                    assert!(sq.recv_while_idle().await.unwrap().is_none());
                } else {
                    let _ = sq.recv_while_acquired().await;
                }
                running.abort().await;
            })
        }

        #[test]
        fn unix_socket_dir_stays_within_macos_sun_len_limit() {
            for base in [
                Path::new("/tmp"),
                Path::new("/var/folders/24/8k48jl6d249_n_qfxwsl6xvm0000gn/T"),
                Path::new(
                    "/var/folders/24/8k48jl6d249_n_qfxwsl6xvm0000gn/T/deeply/nested/custom/runner/temp/directory",
                ),
            ] {
                let dir = resolve_unix_socket_dir(base, "cncli-n2c");
                let longest_sock = dir.join("indef-bytes.sock");
                assert!(
                    longest_sock.as_os_str().len() < MAX_PORTABLE_SUN_PATH_LEN,
                    "socket path too long ({} bytes): {}",
                    longest_sock.as_os_str().len(),
                    longest_sock.display()
                );
            }
        }

        #[tokio::test]
        async fn n2c_multi_segment_streaming_exact_boundary_and_error_atomicity() {
            let dir = create_unix_socket_dir("cncli-n2c");
            let magic = 764824073u64;

            // Build a multi-segment NewEpochState (> 3 * 65,535 bytes) whose outer Message::Result
            // is padded in LedgerState to an EXACT multiple of MAX_SEGMENT_PAYLOAD_LENGTH (3 * 65,535 = 196,605 bytes)
            // to prove SegmentSource never deadlocks awaiting an extra segment after the exact boundary!
            let base = distinct_snapshots_fixture(true);
            let target_wire_len = MAX_SEGMENT_PAYLOAD_LENGTH * 3;
            let mut padded_nes = {
                // Measure overhead with a 200_000-byte dummy LedgerState first
                let build_with_pad = |pad_len: usize| {
                    let mut e = minicbor::Encoder::new(Vec::new());
                    e.array(7).unwrap().u64(1).unwrap().u64(2).unwrap().u64(3).unwrap();
                    e.array(4).unwrap();
                    e.u64(0).unwrap();
                    e.bytes(&vec![0x55u8; pad_len]).unwrap();
                    // Copy SnapShots..end from distinct_snapshots_fixture? Easier: encode directly!
                    e.array(4).unwrap();
                    for (idx, amt) in [(1u8, 111u64), (2u8, 222u64), (3u8, 333u64)] {
                        e.array(3).unwrap();
                        e.begin_map().unwrap();
                        e.array(2)
                            .unwrap()
                            .u8(0)
                            .unwrap()
                            .bytes(&[idx; 28])
                            .unwrap()
                            .u64(amt)
                            .unwrap();
                        e.end().unwrap();
                        e.begin_map().unwrap();
                        e.array(2)
                            .unwrap()
                            .u8(0)
                            .unwrap()
                            .bytes(&[idx; 28])
                            .unwrap()
                            .bytes(&[idx + 0x10; 28])
                            .unwrap();
                        e.end().unwrap();
                        e.map(0).unwrap();
                    }
                    e.u64(0).unwrap();
                    e.u64(0).unwrap();
                    e.u64(0).unwrap().u64(0).unwrap().u64(0).unwrap();
                    e.into_writer()
                };
                let probe = build_with_pad(100_000);
                let probe_wire_len = encode_tag24_result(&probe).len();
                let exact_pad = 100_000 + target_wire_len - probe_wire_len;
                build_with_pad(exact_pad)
            };
            assert_eq!(encode_tag24_result(&padded_nes).len(), target_wire_len);
            let _ = base;

            // 1. Exact 3-segment boundary Mark, Set, Go over live N2C socket with clean Release + Done
            for (name, expected_amt, pool_byte) in [
                ("mark", 111u64, 0x11u8),
                ("set", 222u64, 0x12u8),
                ("go", 333u64, 0x13u8),
            ] {
                let sock = dir.join(format!("node-{name}.sock"));
                let out = dir.join(format!("{name}.csv"));
                let server = spawn_mock_n2c_node(&sock, magic, MockReply::Valid(padded_nes.clone()), true).await;
                dump(&sock, magic, name, 1, "stake", out.to_str().unwrap())
                    .await
                    .unwrap();
                server.await.unwrap();
                let csv = std::fs::read_to_string(&out).unwrap();
                assert!(csv.ends_with(&format!(",{expected_amt},\n")), "csv={csv}");

                let pool_sock = dir.join(format!("pool-{name}.sock"));
                let pool_out = dir.join(format!("pool-{name}.csv"));
                let server = spawn_mock_n2c_node(&pool_sock, magic, MockReply::Valid(padded_nes.clone()), true).await;
                pool_stake_dump_streaming(&pool_sock, magic, Snapshot::parse(name).unwrap(), 1, &pool_out)
                    .await
                    .unwrap();
                server.await.unwrap();
                assert_eq!(
                    std::fs::read_to_string(&pool_out).unwrap(),
                    format!("{},{expected_amt},{expected_amt},\n", hex::encode([pool_byte; 28]))
                );
            }

            // 2. Empty GetCBOR list returns Error::Snapshot("Node returned no snapshot CBOR") and preserves prior CSV
            let empty_sock = dir.join("empty.sock");
            let protected_csv = dir.join("protected.csv");
            let prior = b"existing,100,\n";
            std::fs::write(&protected_csv, prior).unwrap();
            let server = spawn_mock_n2c_node(&empty_sock, magic, MockReply::EmptyList, true).await;
            let err = dump(&empty_sock, magic, "mark", 1, "stake", protected_csv.to_str().unwrap())
                .await
                .unwrap_err();
            server.await.unwrap();
            assert!(matches!(err, Error::Snapshot(msg) if msg == "Node returned no snapshot CBOR"));
            assert_eq!(std::fs::read(&protected_csv).unwrap(), prior);

            // 3. Trailing bytes inside Tag24 fail before rename and remove .tmp
            padded_nes.push(0x00);
            let trail_sock = dir.join("trail.sock");
            let server = spawn_mock_n2c_node(&trail_sock, magic, MockReply::Valid(padded_nes.clone()), false).await;
            let err = dump(&trail_sock, magic, "mark", 1, "stake", protected_csv.to_str().unwrap())
                .await
                .unwrap_err();
            let _ = server.await;
            assert!(matches!(err, Error::Snapshot(msg) if msg == "Trailing snapshot CBOR data"));
            assert_eq!(std::fs::read(&protected_csv).unwrap(), prior);

            // 4. Truncated inner CBOR after writing partial rows removes .tmp and preserves prior CSV
            padded_nes.pop();
            let cut = padded_nes.len() - 2;
            let trunc_sock = dir.join("trunc.sock");
            let server = spawn_mock_n2c_node(
                &trunc_sock,
                magic,
                MockReply::DisconnectAfterBytes(padded_nes.clone(), cut),
                false,
            )
            .await;
            assert!(
                dump(&trunc_sock, magic, "mark", 1, "stake", protected_csv.to_str().unwrap())
                    .await
                    .is_err()
            );
            let _ = server.await;
            assert_eq!(std::fs::read(&protected_csv).unwrap(), prior);

            // 5. Real mid-stream socket disconnect (declared N bytes > actual segments sent) removes .tmp
            let disc_sock = dir.join("disconnect.sock");
            let disc_listener = bind_unix_listener(&disc_sock);
            let full_wire = encode_tag24_result(&padded_nes);
            let disc_server = tokio::spawn(async move {
                let (bearer, _) = Bearer::accept_unix(&disc_listener).await.unwrap();
                let mut plexer = Plexer::new(bearer);
                let hs_ch = plexer.subscribe_server(PROTOCOL_N2C_HANDSHAKE);
                let mut sq_ch = plexer.subscribe_server(PROTOCOL_N2C_STATE_QUERY);
                let running = plexer.spawn();
                let mut hs = handshake::N2CServer::new(hs_ch);
                hs.handshake_negotiated(handshake::n2c::VersionTable::v10_and_above(magic))
                    .await
                    .unwrap();
                let mut sq_buf = ChannelBuffer::new(sq_ch);
                let _: Message = sq_buf.recv_full_msg().await.unwrap();
                sq_buf.send_msg_chunks(&Message::Acquired).await.unwrap();
                let _: Message = sq_buf.recv_full_msg().await.unwrap();
                sq_buf
                    .send_msg_chunks(&Message::Result(RawCbor::from_encode(6u16)))
                    .await
                    .unwrap();
                let _: Message = sq_buf.recv_full_msg().await.unwrap();
                sq_ch = sq_buf.unwrap();
                // Send only the first two 65,535-byte segments of the 3-segment response, then disconnect!
                sq_ch
                    .enqueue_chunk(full_wire[..MAX_SEGMENT_PAYLOAD_LENGTH].to_vec())
                    .await
                    .unwrap();
                sq_ch
                    .enqueue_chunk(full_wire[MAX_SEGMENT_PAYLOAD_LENGTH..2 * MAX_SEGMENT_PAYLOAD_LENGTH].to_vec())
                    .await
                    .unwrap();
                tokio::task::yield_now().await;
                running.abort().await;
            });
            let disc_err = dump(&disc_sock, magic, "mark", 1, "stake", protected_csv.to_str().unwrap())
                .await
                .unwrap_err();
            disc_server.await.unwrap();
            assert!(matches!(disc_err, Error::ClientFailure(ClientError::Plexer(_))));
            assert_eq!(std::fs::read(&protected_csv).unwrap(), prior);

            // 6. Indefinite Tag24 byte string (`0x5f ... 0xff`) also streams cleanly
            let indef_sock = dir.join("indef-bytes.sock");
            let mut indef_body = Vec::new();
            let mut ie = minicbor::Encoder::new(&mut indef_body);
            ie.array(1).unwrap().tag(Tag::new(24)).unwrap().begin_bytes().unwrap();
            for part in padded_nes.chunks(50_000) {
                ie.bytes(part).unwrap();
            }
            ie.end().unwrap();
            let indef_out = dir.join("indef.csv");
            let server = spawn_mock_n2c_node(&indef_sock, magic, MockReply::RawResultBody(indef_body), true).await;
            dump(&indef_sock, magic, "set", 1, "stake", indef_out.to_str().unwrap())
                .await
                .unwrap();
            server.await.unwrap();
            assert!(std::fs::read_to_string(&indef_out).unwrap().ends_with(",222,\n"));

            // Ensure zero leftover .tmp files exist in the test directory
            for entry in std::fs::read_dir(&dir).unwrap() {
                let name = entry.unwrap().file_name();
                let name = name.to_string_lossy();
                assert!(!name.ends_with(".tmp"), "leftover temporary file: {name}");
            }

            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    use pallas_network::miniprotocols::localstate::queries_v16::primitives::Bytes;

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
    mod direct_stake_snapshots_loopback {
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
                Self(super::unix_n2c_tests::create_unix_socket_dir("cs"))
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
