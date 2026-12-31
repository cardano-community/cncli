use crate::nodeclient::blockstore;
use crate::nodeclient::blockstore::{Block, BlockStore};
use crate::nodeclient::sync::BlockHeader;
use pallas_crypto::hash::{Hash, Hasher};
use pallas_crypto::nonce::generate_rolling_nonce;
use redb::{
    Builder, Database, MultimapTableDefinition, MultimapValue, ReadableDatabase, ReadableMultimapTable, ReadableTable,
    RepairSession, TableDefinition, TableHandle, TypeName, Value, WriteTransaction,
};
use std::borrow::Cow;
use std::io::Read;
use std::path::Path;
use thiserror::Error;
use tracing::info;
use uuid::Uuid;
use wincode::config::{Configuration, PREALLOCATION_SIZE_LIMIT_DISABLED};

#[derive(Error, Debug)]
pub enum Error {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Redb error: {0}")]
    Redb(Box<redb::Error>),

    #[error("Redb db error: {0}")]
    RedbDb(Box<redb::DatabaseError>),

    #[error("Redb commit error: {0}")]
    RedbCommit(Box<redb::CommitError>),

    #[error("Redb transaction error: {0}")]
    RedbTransaction(Box<redb::TransactionError>),

    #[error("Redb table error: {0}")]
    RedbTable(Box<redb::TableError>),

    #[error("Redb storage error: {0}")]
    RedbStorage(Box<redb::StorageError>),

    #[error("Redb upgrade error: {0}")]
    RedbUpgrade(String),

    #[error("FromHex error: {0}")]
    FromHex(#[from] hex::FromHexError),

    #[error("Data not found")]
    DataNotFound,

    #[error("Data integrity error: {0}")]
    DataIntegrity(String),

    #[error("Unsupported schema version {found}; supported version is {supported}")]
    UnsupportedSchemaVersion { found: u16, supported: u16 },
}

impl From<redb::Error> for Error {
    fn from(err: redb::Error) -> Self {
        Error::Redb(Box::new(err))
    }
}

impl From<redb::DatabaseError> for Error {
    fn from(err: redb::DatabaseError) -> Self {
        Error::RedbDb(Box::new(err))
    }
}

impl From<redb::CommitError> for Error {
    fn from(err: redb::CommitError) -> Self {
        Error::RedbCommit(Box::new(err))
    }
}

impl From<redb::TransactionError> for Error {
    fn from(err: redb::TransactionError) -> Self {
        Error::RedbTransaction(Box::new(err))
    }
}

impl From<redb::TableError> for Error {
    fn from(err: redb::TableError) -> Self {
        Error::RedbTable(Box::new(err))
    }
}

impl From<redb::StorageError> for Error {
    fn from(err: redb::StorageError) -> Self {
        Error::RedbStorage(Box::new(err))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, wincode::SchemaWrite, wincode::SchemaRead)]
struct ChainRecord<'a> {
    block_number: u64,
    slot_number: u64,
    hash: Cow<'a, [u8]>,
    prev_hash: Cow<'a, [u8]>,
    pool_id: Cow<'a, [u8]>,
    eta_v: Cow<'a, [u8]>,
    node_vkey: Cow<'a, [u8]>,
    node_vrf_vkey: Cow<'a, [u8]>,
    block_vrf_0: Cow<'a, [u8]>,
    block_vrf_1: Cow<'a, [u8]>,
    eta_vrf_0: Cow<'a, [u8]>,
    eta_vrf_1: Cow<'a, [u8]>,
    leader_vrf_0: Cow<'a, [u8]>,
    leader_vrf_1: Cow<'a, [u8]>,
    block_size: u64,
    block_body_hash: Cow<'a, [u8]>,
    pool_opcert: Cow<'a, [u8]>,
    unknown_0: u64,
    unknown_1: u64,
    unknown_2: Cow<'a, [u8]>,
    protocol_major_version: u64,
    protocol_minor_version: u64,
    orphaned: bool,
}

impl<'a> ChainRecord<'a> {
    fn from_block(block: &'a BlockHeader, pool_id: &'a [u8], eta_v: &'a [u8]) -> Self {
        Self {
            block_number: block.block_number,
            slot_number: block.slot_number,
            hash: Cow::Borrowed(block.hash.as_slice()),
            prev_hash: Cow::Borrowed(block.prev_hash.as_slice()),
            pool_id: Cow::Borrowed(pool_id),
            eta_v: Cow::Borrowed(eta_v),
            node_vkey: Cow::Borrowed(block.node_vkey.as_slice()),
            node_vrf_vkey: Cow::Borrowed(block.node_vrf_vkey.as_slice()),
            block_vrf_0: Cow::Borrowed(block.block_vrf_0.as_slice()),
            block_vrf_1: Cow::Borrowed(block.block_vrf_1.as_slice()),
            eta_vrf_0: Cow::Borrowed(block.eta_vrf_0.as_slice()),
            eta_vrf_1: Cow::Borrowed(block.eta_vrf_1.as_slice()),
            leader_vrf_0: Cow::Borrowed(block.leader_vrf_0.as_slice()),
            leader_vrf_1: Cow::Borrowed(block.leader_vrf_1.as_slice()),
            block_size: block.block_size,
            block_body_hash: Cow::Borrowed(block.block_body_hash.as_slice()),
            pool_opcert: Cow::Borrowed(block.pool_opcert.as_slice()),
            unknown_0: block.unknown_0,
            unknown_1: block.unknown_1,
            unknown_2: Cow::Borrowed(block.unknown_2.as_slice()),
            protocol_major_version: block.protocol_major_version,
            protocol_minor_version: block.protocol_minor_version,
            orphaned: false,
        }
    }

    fn into_owned(self) -> ChainRecord<'static> {
        ChainRecord {
            block_number: self.block_number,
            slot_number: self.slot_number,
            hash: Cow::Owned(self.hash.into_owned()),
            prev_hash: Cow::Owned(self.prev_hash.into_owned()),
            pool_id: Cow::Owned(self.pool_id.into_owned()),
            eta_v: Cow::Owned(self.eta_v.into_owned()),
            node_vkey: Cow::Owned(self.node_vkey.into_owned()),
            node_vrf_vkey: Cow::Owned(self.node_vrf_vkey.into_owned()),
            block_vrf_0: Cow::Owned(self.block_vrf_0.into_owned()),
            block_vrf_1: Cow::Owned(self.block_vrf_1.into_owned()),
            eta_vrf_0: Cow::Owned(self.eta_vrf_0.into_owned()),
            eta_vrf_1: Cow::Owned(self.eta_vrf_1.into_owned()),
            leader_vrf_0: Cow::Owned(self.leader_vrf_0.into_owned()),
            leader_vrf_1: Cow::Owned(self.leader_vrf_1.into_owned()),
            block_size: self.block_size,
            block_body_hash: Cow::Owned(self.block_body_hash.into_owned()),
            pool_opcert: Cow::Owned(self.pool_opcert.into_owned()),
            unknown_0: self.unknown_0,
            unknown_1: self.unknown_1,
            unknown_2: Cow::Owned(self.unknown_2.into_owned()),
            protocol_major_version: self.protocol_major_version,
            protocol_minor_version: self.protocol_minor_version,
            orphaned: self.orphaned,
        }
    }
}

struct ChainRecordBytes {
    inline_len: u16,
    inline_buf: [u8; Self::INLINE_CAP],
    spilled: Option<Vec<u8>>,
}

impl ChainRecordBytes {
    const INLINE_CAP: usize = 1024;

    fn encode(value: &ChainRecord<'_>) -> Self {
        let encoded_len =
            usize::try_from(wincode::serialized_size(value).expect("ChainRecord size calculation failed"))
                .expect("ChainRecord length exceeds usize");
        if encoded_len <= Self::INLINE_CAP {
            let mut inline_buf = [0u8; Self::INLINE_CAP];
            let mut cursor = &mut inline_buf[..encoded_len];
            wincode::serialize_into(&mut cursor, value).expect("ChainRecord inline encode failed");
            debug_assert!(cursor.is_empty());
            Self {
                inline_len: encoded_len as u16,
                inline_buf,
                spilled: None,
            }
        } else {
            Self {
                inline_len: 0,
                inline_buf: [0u8; Self::INLINE_CAP],
                spilled: Some(wincode::serialize(value).expect("ChainRecord spill encode failed")),
            }
        }
    }

    #[cfg(test)]
    const fn is_spilled(&self) -> bool {
        self.spilled.is_some()
    }
}

impl AsRef<[u8]> for ChainRecordBytes {
    fn as_ref(&self) -> &[u8] {
        match &self.spilled {
            None => &self.inline_buf[..usize::from(self.inline_len)],
            Some(vec) => vec.as_slice(),
        }
    }
}

#[cfg(test)]
std::thread_local! {
    static CHAIN_RECORD_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ACTIVE_BLOCK_INDEX_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static HASH_INDEX_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Value for ChainRecord<'static> {
    type SelfType<'a> = ChainRecord<'a>;
    type AsBytes<'a>
        = ChainRecordBytes
    where
        Self: 'a;

    fn fixed_width() -> Option<usize> {
        // dynamic sized object. not fixed width
        None
    }

    fn from_bytes<'a>(data: &'a [u8]) -> Self::SelfType<'a>
    where
        Self: 'a,
    {
        #[cfg(test)]
        CHAIN_RECORD_DECODES.with(|count| count.set(count.get() + 1));
        wincode::deserialize(data).expect("ChainRecord decode failed")
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a Self::SelfType<'b>) -> Self::AsBytes<'a>
    where
        Self: 'a,
        Self: 'b,
    {
        ChainRecordBytes::encode(value)
    }

    fn type_name() -> TypeName {
        TypeName::new("ChainRecord")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, wincode::SchemaWrite, wincode::SchemaRead)]
struct SlotsRecord {
    epoch: u64,
    pool_id: Vec<u8>,
    slot_qty: u64,
    slots: String,
    hash: Vec<u8>,
}

const SLOTS_WINCODE_CONFIG: Configuration<true, PREALLOCATION_SIZE_LIMIT_DISABLED> =
    Configuration::default().with_preallocation_size_limit::<PREALLOCATION_SIZE_LIMIT_DISABLED>();

impl Value for SlotsRecord {
    type SelfType<'a> = Self;
    type AsBytes<'a>
        = Vec<u8>
    where
        Self: 'a;

    fn fixed_width() -> Option<usize> {
        // dynamic sized object. not fixed width
        None
    }

    fn from_bytes<'a>(data: &'a [u8]) -> Self::SelfType<'a>
    where
        Self: 'a,
    {
        wincode::config::deserialize(data, SLOTS_WINCODE_CONFIG).expect("SlotsRecord decode failed")
    }

    fn as_bytes<'a, 'b: 'a>(value: &'a Self::SelfType<'b>) -> Self::AsBytes<'a>
    where
        Self: 'a,
        Self: 'b,
    {
        wincode::config::serialize(value, SLOTS_WINCODE_CONFIG).expect("SlotsRecord encode failed")
    }

    fn type_name() -> TypeName {
        TypeName::new(stringify!(SlotsRecord))
    }
}

// magic number must be set to the ASCII letters 'redb' followed by 0x1A, 0x0A, 0xA9, 0x0D, 0x0A.
// This sequence is inspired by the PNG magic number.
const MAGIC_NUMBER: &[u8; 9] = b"redb\x1A\x0A\xA9\x0D\x0A";

const VERSION_TABLE: TableDefinition<&str, u16> = TableDefinition::new("version");
const CHAIN_TABLE: TableDefinition<u128, ChainRecord<'static>> = TableDefinition::new("chain");
const CHAIN_TABLE_SLOT_INDEX: MultimapTableDefinition<u64, u128> = MultimapTableDefinition::new("chain_slot_index");
const CHAIN_TABLE_HASH_INDEX: MultimapTableDefinition<&[u8], u128> = MultimapTableDefinition::new("chain_hash_index");
const CHAIN_ACTIVE_BLOCK_INDEX: TableDefinition<u64, (u64, [u8; 32])> =
    TableDefinition::new("chain_active_block_index");
const SLOTS_TABLE: TableDefinition<u128, SlotsRecord> = TableDefinition::new("slots");
const SLOTS_TABLE_POOL_ID_EPOCH_INDEX: TableDefinition<&[u8], u128> = TableDefinition::new("slots_pool_id_epoch_index");

pub(crate) fn is_redb_database(db_path: &Path) -> Result<bool, Error> {
    let mut file = std::fs::File::open(db_path)?;
    let mut magic_number = [0u8; 9];
    file.read_exact(&mut magic_number)?;
    Ok(&magic_number == MAGIC_NUMBER)
}

pub struct RedbBlockStore {
    db: Database,
}

impl RedbBlockStore {
    const DB_VERSION: u16 = 3;

    fn upgrade_v2_file(db_path: &Path) -> Result<(), Error> {
        let mut legacy_db = redb2::Builder::new()
            .set_repair_callback(|session| {
                info!("Redb v2 Repair progress: {:?}", session.progress());
            })
            .open(db_path)
            .map_err(|err| Error::RedbUpgrade(format!("Failed to open redb v2 database: {err}")))?;
        legacy_db
            .upgrade()
            .map_err(|err| Error::RedbUpgrade(format!("Failed to upgrade redb v2 to v3: {err}")))?;
        Ok(())
    }

    pub fn new(db_path: &Path) -> Result<Self, Error> {
        let db = match Builder::new()
            .set_repair_callback(Self::repair_callback)
            .create(db_path)
        {
            Ok(db) => db,
            Err(redb::DatabaseError::UpgradeRequired(2)) => {
                info!(
                    "Upgrading redb database {} from file format v2 to v3...",
                    db_path.display()
                );
                Self::upgrade_v2_file(db_path)?;
                Builder::new()
                    .set_repair_callback(Self::repair_callback)
                    .open(db_path)?
            }
            Err(err) => return Err(err.into()),
        };
        Self::migrate(&db)?;
        Ok(Self { db })
    }

    pub fn repair_callback(session: &mut RepairSession) {
        let progress = session.progress();
        info!("Redb Repair progress: {:?}", progress);
    }

    fn backfill_active_block_index(write_tx: &WriteTransaction) -> Result<(u64, u64), Error> {
        let chain_table = write_tx.open_table(CHAIN_TABLE)?;
        let mut active_block_index = write_tx.open_table(CHAIN_ACTIVE_BLOCK_INDEX)?;
        while active_block_index.pop_first()?.is_some() {}
        let mut scanned: u64 = 0;
        let mut active_count: u64 = 0;
        for entry in chain_table.iter()? {
            let (_, record) = entry?;
            let record = record.value();
            scanned += 1;
            if !record.orphaned {
                let hash: [u8; 32] = record
                    .hash
                    .as_ref()
                    .try_into()
                    .map_err(|_| Error::DataIntegrity("Active block hash must be 32 bytes".into()))?;
                if active_block_index
                    .insert(record.block_number, (record.slot_number, hash))?
                    .is_some()
                {
                    return Err(Error::DataIntegrity(
                        "Multiple active blocks at one block number".into(),
                    ));
                }
                active_count += 1;
            }
            if scanned.is_multiple_of(100_000) {
                info!(
                    "Backfilled {} active blocks ({} chain records scanned)...",
                    active_count, scanned
                );
            }
        }
        Ok((active_count, scanned))
    }

    fn migrate(db: &Database) -> Result<(), Error> {
        let read_tx = db.begin_read()?;
        let current_version = match read_tx.open_table(VERSION_TABLE) {
            Ok(version_table) => version_table
                .get("version")?
                .map(|version| version.value())
                .ok_or_else(|| Error::DataIntegrity("Schema version key is missing".into()))?,
            Err(redb::TableError::TableDoesNotExist(_)) => {
                let has_data_tables = read_tx.list_tables()?.any(|table| table.name() != "version")
                    || read_tx.list_multimap_tables()?.next().is_some();
                if has_data_tables {
                    return Err(Error::DataIntegrity(
                        "Existing data has no schema version metadata".into(),
                    ));
                }
                0
            }
            Err(error) => return Err(error.into()),
        };
        drop(read_tx);
        if current_version > Self::DB_VERSION {
            return Err(Error::UnsupportedSchemaVersion {
                found: current_version,
                supported: Self::DB_VERSION,
            });
        }

        if current_version < Self::DB_VERSION {
            // Do migration
            let write_tx = db.begin_write()?;
            {
                if current_version < 1 {
                    info!("Migrating database from version 0 to 1");
                    // create the chain table if it doesn't exist
                    write_tx.open_table(CHAIN_TABLE)?;
                    write_tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX)?;
                    write_tx.open_multimap_table(CHAIN_TABLE_HASH_INDEX)?;
                    // create the slots table if it doesn't exist
                    write_tx.open_table(SLOTS_TABLE)?;
                    write_tx.open_table(SLOTS_TABLE_POOL_ID_EPOCH_INDEX)?;
                }
                if current_version < 3 {
                    if current_version == 2 {
                        // Drop any pre-v3 variable-width `(u64, &[u8])` active block index table
                        // by name before recreating and backfilling the fixed-width `(u64, [u8; 32])` index.
                        write_tx.delete_table(CHAIN_ACTIVE_BLOCK_INDEX)?;
                    }
                    info!(
                        "Migrating database from version {} to {} (backfilling active block index)...",
                        current_version,
                        Self::DB_VERSION
                    );
                    let (active_count, scanned) = Self::backfill_active_block_index(&write_tx)?;
                    info!(
                        "Migrated database to version {} ({} active blocks indexed from {} records).",
                        Self::DB_VERSION,
                        active_count,
                        scanned
                    );
                }
                let mut version_table = write_tx.open_table(VERSION_TABLE)?;
                version_table.insert("version", Self::DB_VERSION)?;
            }
            write_tx.commit()?;
        }

        Ok(())
    }

    fn redb_save_block(&mut self, pending_blocks: &[BlockHeader], shelley_genesis_hash: &str) -> Result<(), Error> {
        let Some(first) = pending_blocks.first() else {
            return Ok(());
        };
        let predecessor_number = first.block_number.checked_sub(1);
        if predecessor_number.is_none() && !first.prev_hash.is_empty() {
            return Err(Error::DataIntegrity("Block 0 must have an empty prev_hash".into()));
        }
        let mut genesis = [0u8; 32];
        hex::decode_to_slice(shelley_genesis_hash, &mut genesis)
            .map_err(|_| Error::DataIntegrity("Shelley genesis hash must be 32 bytes of hex".into()))?;
        for pair in pending_blocks.windows(2) {
            let [previous, next] = pair else { unreachable!() };
            if previous.block_number.checked_add(1) != Some(next.block_number)
                || next.slot_number <= previous.slot_number
                || next.prev_hash.as_slice() != previous.hash.as_slice()
            {
                return Err(Error::DataIntegrity("Pending blocks are not a continuous chain".into()));
            }
        }
        let write_tx = self.db.begin_write()?;
        {
            let mut chain_table = write_tx.open_table(CHAIN_TABLE)?;
            let mut chain_table_slot_index = write_tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX)?;
            let mut chain_table_hash_index = write_tx.open_multimap_table(CHAIN_TABLE_HASH_INDEX)?;
            let mut chain_active_block_index = write_tx.open_table(CHAIN_ACTIVE_BLOCK_INDEX)?;
            let mut predecessor_nonce = None;
            let mut has_active_chain = false;
            let mut to_update: Vec<(u128, ChainRecord<'static>)> = Vec::new();
            // Walk only the active suffix and predecessor, in chain (slot) order.
            let mut slots = chain_table_slot_index.range(..)?;
            while let Some(entry) = slots.next_back() {
                let (slot, keys) = entry?;
                let mut active = None;
                for key in keys {
                    let key = key?.value();
                    let guard = chain_table
                        .get(key)?
                        .ok_or_else(|| Error::DataIntegrity("Slot index references a missing block".into()))?;
                    let record = guard.value();
                    if record.slot_number != slot.value() {
                        return Err(Error::DataIntegrity("Slot index does not match block slot".into()));
                    }
                    if !record.orphaned && active.replace((key, guard)).is_some() {
                        return Err(Error::DataIntegrity("Multiple active blocks at one slot".into()));
                    }
                }
                let Some((key, guard)) = active else { continue };
                let record = guard.value();
                has_active_chain = true;
                if record.block_number < first.block_number {
                    if Some(record.block_number) == predecessor_number {
                        if record.hash.as_ref() != first.prev_hash.as_slice() || record.slot_number >= first.slot_number
                        {
                            return Err(Error::DataIntegrity(
                                "Pending batch does not match its active predecessor".into(),
                            ));
                        }
                        let nonce: [u8; 32] = record
                            .eta_v
                            .as_ref()
                            .try_into()
                            .map_err(|_| Error::DataIntegrity("Predecessor nonce must be 32 bytes".into()))?;
                        predecessor_nonce = Some(Hash::from(nonce));
                    }
                    break;
                }
                let mut record = record.into_owned();
                drop(guard);
                record.orphaned = true;
                to_update.push((key, record));
            }
            drop(slots);
            let mut prev_eta_v = match predecessor_nonce {
                Some(nonce) => nonce,
                None if predecessor_number.is_none() || !has_active_chain => Hash::from(genesis),
                None => return Err(Error::DataIntegrity("Active predecessor block is missing".into())),
            };
            for (key, record) in to_update {
                chain_active_block_index.remove(record.block_number)?;
                chain_table.insert(key, &record)?;
            }

            for block in pending_blocks {
                let key = Uuid::now_v7().as_u128();

                // blake2b 224 of node_vkey is the pool_id
                let pool_id = Hasher::<224>::hash(block.node_vkey.as_slice());

                // calculate rolling nonce (eta_v)
                let eta_v = generate_rolling_nonce(prev_eta_v, block.eta_vrf_0.as_slice());

                let chain_record = ChainRecord::from_block(block, pool_id.as_slice(), eta_v.as_slice());
                chain_table.insert(key, &chain_record)?;
                chain_table_slot_index.insert(block.slot_number, key)?;
                chain_table_hash_index.insert(block.hash.as_slice(), key)?;
                chain_active_block_index.insert(block.block_number, (block.slot_number, block.hash))?;

                prev_eta_v = eta_v;
            }
        }
        write_tx.commit()?;

        Ok(())
    }
    fn active_at_slot(
        chain_table: &impl ReadableTable<u128, ChainRecord<'static>>,
        keys: MultimapValue<u128>,
        slot: u64,
    ) -> Result<Option<ChainRecord<'static>>, Error> {
        let mut active = None;
        for key in keys {
            let guard = chain_table
                .get(key?.value())?
                .ok_or_else(|| Error::DataIntegrity("Slot index references a missing block".into()))?;
            let record = guard.value();
            if record.slot_number != slot {
                return Err(Error::DataIntegrity("Slot index does not match block slot".into()));
            }
            if !record.orphaned && active.replace(record.into_owned()).is_some() {
                return Err(Error::DataIntegrity("Multiple active blocks at one slot".into()));
            }
        }
        Ok(active)
    }

    fn redb_rollback_to(&mut self, point: &pallas_network::miniprotocols::Point) -> Result<(), Error> {
        use pallas_network::miniprotocols::Point;
        let write_tx = self.db.begin_write()?;
        {
            let mut chain_table = write_tx.open_table(CHAIN_TABLE)?;
            let mut chain_active_block_index = write_tx.open_table(CHAIN_ACTIVE_BLOCK_INDEX)?;
            let target_number = match point {
                Point::Origin => None,
                Point::Specific(slot, hash) => {
                    let index = write_tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX)?;
                    let record = Self::active_at_slot(&chain_table, index.get(*slot)?, *slot)?
                        .filter(|record| record.hash.as_ref() == hash.as_slice())
                        .ok_or_else(|| Error::DataIntegrity("Rollback point not found in active chain".into()))?;
                    Some(record.block_number)
                }
            };
            let mut updates: Vec<(u128, ChainRecord<'static>)> = Vec::new();
            match point {
                Point::Specific(slot, _) => {
                    let index = write_tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX)?;
                    let slots = index.range((std::ops::Bound::Excluded(*slot), std::ops::Bound::Unbounded))?;
                    for entry in slots {
                        let (slot, keys) = entry?;
                        let mut active = None;
                        for key in keys {
                            let key = key?.value();
                            let guard = chain_table
                                .get(key)?
                                .ok_or_else(|| Error::DataIntegrity("Slot index references a missing block".into()))?;
                            let record = guard.value();
                            if record.slot_number != slot.value() {
                                return Err(Error::DataIntegrity("Slot index does not match block slot".into()));
                            }
                            if !record.orphaned && active.replace((key, guard)).is_some() {
                                return Err(Error::DataIntegrity("Multiple active blocks at one slot".into()));
                            }
                        }
                        let Some((key, guard)) = active else { continue };
                        let record = guard.value();
                        if !record.orphaned && target_number.is_none_or(|number| record.block_number > number) {
                            let mut owned = record.into_owned();
                            drop(guard);
                            owned.orphaned = true;
                            updates.push((key, owned));
                        }
                    }
                }
                Point::Origin => {
                    for entry in chain_table.iter()? {
                        let (key, guard) = entry?;
                        let record = guard.value();
                        if !record.orphaned && target_number.is_none_or(|number| record.block_number > number) {
                            let mut owned = record.into_owned();
                            owned.orphaned = true;
                            updates.push((key.value(), owned));
                        }
                    }
                }
            }
            for (key, record) in updates {
                chain_active_block_index.remove(record.block_number)?;
                chain_table.insert(key, &record)?;
            }
        }
        write_tx.commit()?;
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn redb_load_blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>, Error> {
        let read_tx = self.db.begin_read()?;
        let chain_table = read_tx.open_table(CHAIN_TABLE)?;
        let index = read_tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX)?;
        let mut chain_iter = index.range(..)?;
        let mut blocks: Vec<(u64, Vec<u8>)> = Vec::new();
        while let Some(record) = chain_iter.next_back() {
            let (slot, keys) = record?;
            if let Some(record) = Self::active_at_slot(&chain_table, keys, slot.value())? {
                blocks.push((slot.value(), record.hash.into_owned()));
            }
            if blocks.len() >= 262145 {
                break;
            }
        }

        Ok(blocks)
    }

    fn redb_load_intersect_blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>, Error> {
        let read_tx = self.db.begin_read()?;
        let index = read_tx.open_table(CHAIN_ACTIVE_BLOCK_INDEX)?;
        #[cfg(test)]
        ACTIVE_BLOCK_INDEX_LOOKUPS.with(|count| count.set(count.get() + 1));
        let Some(tip) = index.last()? else {
            return Ok(Vec::new());
        };
        let tip_block_number = tip.0.value();
        let (tip_slot, tip_hash) = tip.1.value();
        let mut prev_slot = tip_slot;
        let mut blocks = Vec::with_capacity(blockstore::INTERSECT_BLOCK_OFFSETS.len());
        blocks.push((tip_slot, tip_hash.to_vec()));
        drop(tip);

        for &offset in &blockstore::INTERSECT_BLOCK_OFFSETS[1..] {
            let Some(target_block_number) = tip_block_number.checked_sub(offset) else {
                break;
            };
            #[cfg(test)]
            ACTIVE_BLOCK_INDEX_LOOKUPS.with(|count| count.set(count.get() + 1));
            if let Some(entry) = index.get(target_block_number)? {
                let (slot, hash) = entry.value();
                if slot >= prev_slot {
                    return Err(Error::DataIntegrity(
                        "Active block slot order does not match block numbers".into(),
                    ));
                }
                prev_slot = slot;
                blocks.push((slot, hash.to_vec()));
            }
        }

        Ok(blocks)
    }

    fn decode_lowercase_hex_nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }

    fn lowercase_hex_prefix_bounds(hash_start: &str) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
        if hash_start.is_empty() || hash_start.len() >= 64 {
            return None;
        }
        let (pairs, rem) = hash_start.as_bytes().as_chunks::<2>();
        let full_bytes = pairs.len();
        let mut lower = Vec::with_capacity(full_bytes + rem.len());
        for &[hi_byte, lo_byte] in pairs {
            let hi = Self::decode_lowercase_hex_nibble(hi_byte)?;
            let lo = Self::decode_lowercase_hex_nibble(lo_byte)?;
            lower.push((hi << 4) | lo);
        }

        if let &[last_byte] = rem {
            let last_nibble = Self::decode_lowercase_hex_nibble(last_byte)?;
            lower.push(last_nibble << 4);
            if last_nibble < 0x0f {
                let mut upper = lower.clone();
                *upper.last_mut()? = (last_nibble + 1) << 4;
                return Some((lower, Some(upper)));
            }
            let carry_pos = lower[..full_bytes].iter().rposition(|&b| b < 0xff);
            let upper = carry_pos.map(|pos| {
                let mut prefix = lower[..=pos].to_vec();
                prefix[pos] += 1;
                prefix
            });
            return Some((lower, upper));
        }

        let carry_pos = lower.iter().rposition(|&b| b < 0xff);
        let upper = carry_pos.map(|pos| {
            let mut prefix = lower[..=pos].to_vec();
            prefix[pos] += 1;
            prefix
        });
        Some((lower, upper))
    }

    fn block_from_record(chain_record: ChainRecord<'_>) -> Block {
        Block {
            block_number: chain_record.block_number,
            slot_number: chain_record.slot_number,
            hash: hex::encode(chain_record.hash.as_ref()),
            prev_hash: hex::encode(chain_record.prev_hash.as_ref()),
            pool_id: hex::encode(chain_record.pool_id.as_ref()),
            leader_vrf: hex::encode(chain_record.leader_vrf_0.as_ref()),
            orphaned: chain_record.orphaned,
        }
    }

    fn redb_find_block_by_hash(&mut self, hash_start: &str) -> Result<Option<Block>, Error> {
        if hash_start.len() > 64
            || !hash_start
                .bytes()
                .all(|b| Self::decode_lowercase_hex_nibble(b).is_some())
        {
            return Ok(None);
        }

        let read_tx = self.db.begin_read()?;
        let chain_table = read_tx.open_table(CHAIN_TABLE)?;
        if hash_start.is_empty() {
            let Some(entry) = chain_table.last()? else {
                return Ok(None);
            };
            return Ok(Some(Self::block_from_record(entry.1.value())));
        }

        let hash_index = read_tx.open_multimap_table(CHAIN_TABLE_HASH_INDEX)?;
        #[cfg(test)]
        HASH_INDEX_LOOKUPS.with(|count| count.set(count.get() + 1));

        let selected: Option<(u128, Vec<u8>)> = if hash_start.len() == 64 {
            let mut exact = [0u8; 32];
            hex::decode_to_slice(hash_start, &mut exact)?;
            let mut keys = hash_index.get(exact.as_slice())?;
            keys.next_back().transpose()?.map(|key| (key.value(), exact.to_vec()))
        } else {
            let (lower, upper) =
                Self::lowercase_hex_prefix_bounds(hash_start).expect("validated 1..64 lowercase hex prefix");
            let range = match upper.as_deref() {
                Some(upper_bytes) => hash_index.range((
                    std::ops::Bound::Included(lower.as_slice()),
                    std::ops::Bound::Excluded(upper_bytes),
                ))?,
                None => hash_index.range((std::ops::Bound::Included(lower.as_slice()), std::ops::Bound::Unbounded))?,
            };
            let mut best: Option<(u128, Vec<u8>)> = None;
            for entry in range {
                let (indexed_hash, mut keys) = entry?;
                let Some(max_for_hash) = keys.next_back().transpose()? else {
                    continue;
                };
                let candidate_key = max_for_hash.value();
                match &mut best {
                    None => {
                        best = Some((candidate_key, indexed_hash.value().to_vec()));
                    }
                    Some((best_key, best_hash)) => {
                        if candidate_key == *best_key && indexed_hash.value() != best_hash.as_slice() {
                            return Err(Error::DataIntegrity(
                                "Hash index maps multiple hashes to one block".into(),
                            ));
                        }
                        if candidate_key > *best_key {
                            *best_key = candidate_key;
                            best_hash.clear();
                            best_hash.extend_from_slice(indexed_hash.value());
                        }
                    }
                }
            }
            best
        };

        let Some((key, expected_hash)) = selected else {
            return Ok(None);
        };

        let chain_record_guard = chain_table
            .get(key)?
            .ok_or_else(|| Error::DataIntegrity("Hash index references a missing block".into()))?;
        let chain_record = chain_record_guard.value();
        if expected_hash.len() != 32 || chain_record.hash.as_ref() != expected_hash.as_slice() {
            return Err(Error::DataIntegrity("Hash index does not match block hash".into()));
        }

        Ok(Some(Self::block_from_record(chain_record)))
    }

    fn redb_get_tip_slot_number(&mut self) -> Result<u64, Error> {
        let read_tx = self.db.begin_read()?;
        let chain_table = read_tx.open_table(CHAIN_TABLE)?;
        let index = read_tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX)?;
        let mut iter = index.range(..)?;
        while let Some(entry) = iter.next_back() {
            let (slot, keys) = entry?;
            if Self::active_at_slot(&chain_table, keys, slot.value())?.is_some() {
                return Ok(slot.value());
            }
        }
        Ok(0)
    }

    fn redb_get_eta_v_before_slot(&mut self, slot_number: u64) -> Result<Hash<32>, Error> {
        let read_tx = self.db.begin_read()?;
        let chain_table_slot_index = read_tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX)?;
        let chain_table = read_tx.open_table(CHAIN_TABLE)?;
        let mut iter = chain_table_slot_index.range(..slot_number)?;
        while let Some(entry) = iter.next_back() {
            let (slot, keys) = entry?;
            if let Some(record) = Self::active_at_slot(&chain_table, keys, slot.value())? {
                let nonce: [u8; 32] = record
                    .eta_v
                    .as_ref()
                    .try_into()
                    .map_err(|_| Error::DataIntegrity("Rolling nonce must be 32 bytes".into()))?;
                return Ok(Hash::from(nonce));
            }
        }

        Err(Error::DataNotFound)
    }

    fn redb_get_prev_hash_before_slot(&mut self, slot_number: u64) -> Result<Option<Hash<32>>, Error> {
        let read_tx = self.db.begin_read()?;
        let chain_table_slot_index = read_tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX)?;
        let chain_table = read_tx.open_table(CHAIN_TABLE)?;
        let mut iter = chain_table_slot_index.range(..slot_number)?;
        while let Some(entry) = iter.next_back() {
            let (slot, keys) = entry?;
            if let Some(record) = Self::active_at_slot(&chain_table, keys, slot.value())? {
                if record.block_number == 0 && record.prev_hash.is_empty() {
                    return Ok(None);
                }
                let hash: [u8; 32] = record
                    .prev_hash
                    .as_ref()
                    .try_into()
                    .map_err(|_| Error::DataIntegrity("Previous hash must be 32 bytes".into()))?;
                return Ok(Some(Hash::from(hash)));
            }
        }

        Err(Error::DataNotFound)
    }

    fn redb_save_slots(
        &mut self,
        epoch: u64,
        pool_id: &str,
        slot_qty: u64,
        slots: &str,
        hash: &str,
    ) -> Result<(), Error> {
        // See if record exists already
        let mut hasher = Hasher::<224>::new();
        hasher.input(&epoch.to_be_bytes());
        hasher.input(hex::decode(pool_id)?.as_slice());
        let index_key = hasher.finalize();

        let read_tx = self.db.begin_read()?;
        let slots_key = {
            let slots_table_pool_id_epoch_index = read_tx.open_table(SLOTS_TABLE_POOL_ID_EPOCH_INDEX)?;
            let found = slots_table_pool_id_epoch_index
                .get(index_key.as_slice())?
                .map(|key| key.value());
            found
        };

        let write_tx = self.db.begin_write()?;
        {
            let mut slots_table = write_tx.open_table(SLOTS_TABLE)?;
            match slots_key {
                Some(key) => {
                    // Update existing record
                    let mut slots_record: SlotsRecord = slots_table
                        .get(key)?
                        .map(|record| record.value())
                        .ok_or(Error::DataNotFound)?;
                    slots_record.slot_qty = slot_qty;
                    slots_record.slots = slots.to_string();
                    slots_record.hash = hex::decode(hash)?;
                    slots_table.insert(key, slots_record)?;
                }
                None => {
                    // Add new record and index
                    let mut slots_table_pool_id_epoch_index = write_tx.open_table(SLOTS_TABLE_POOL_ID_EPOCH_INDEX)?;
                    let key = Uuid::now_v7().as_u128();
                    let slots_record = SlotsRecord {
                        epoch,
                        pool_id: hex::decode(pool_id)?,
                        slot_qty,
                        slots: slots.to_string(),
                        hash: hex::decode(hash)?,
                    };
                    slots_table.insert(key, slots_record)?;
                    slots_table_pool_id_epoch_index.insert(index_key.as_slice(), key)?;
                }
            }
        }
        write_tx.commit()?;

        Ok(())
    }

    fn redb_get_current_slots(&mut self, epoch: u64, pool_id: &str) -> Result<(u64, String), Error> {
        let mut hasher = Hasher::<224>::new();
        hasher.input(&epoch.to_be_bytes());
        hasher.input(hex::decode(pool_id)?.as_slice());
        let index_key = hasher.finalize();

        let read_tx = self.db.begin_read()?;
        let slots_table_pool_id_epoch_index = read_tx.open_table(SLOTS_TABLE_POOL_ID_EPOCH_INDEX)?;
        let slots_key = slots_table_pool_id_epoch_index
            .get(index_key.as_slice())?
            .map(|key| key.value())
            .ok_or(Error::DataNotFound)?;

        let slots_table = read_tx.open_table(SLOTS_TABLE)?;
        let slots_record = slots_table
            .get(slots_key)?
            .map(|record| record.value())
            .ok_or(Error::DataNotFound)?;

        Ok((slots_record.slot_qty, hex::encode(slots_record.hash)))
    }

    fn redb_get_previous_slots(&mut self, epoch: u64, pool_id: &str) -> Result<Option<String>, Error> {
        let mut hasher = Hasher::<224>::new();
        hasher.input(&epoch.to_be_bytes());
        hasher.input(hex::decode(pool_id)?.as_slice());
        let index_key = hasher.finalize();

        let read_tx = self.db.begin_read()?;
        let slots_table_pool_id_epoch_index = read_tx.open_table(SLOTS_TABLE_POOL_ID_EPOCH_INDEX)?;
        let slots_key = slots_table_pool_id_epoch_index
            .get(index_key.as_slice())?
            .map(|key| key.value());
        if let Some(slots_key) = slots_key {
            let slots_table = read_tx.open_table(SLOTS_TABLE)?;
            let slots_record = slots_table
                .get(slots_key)?
                .map(|record| record.value())
                .ok_or(Error::DataNotFound)?;
            Ok(Some(slots_record.slots))
        } else {
            Ok(None)
        }
    }

    #[cfg(test)]
    pub(crate) fn seed_active_chain_for_test(&mut self, blocks: u64) {
        let write_tx = self.db.begin_write().unwrap();
        {
            let mut chain_table = write_tx.open_table(CHAIN_TABLE).unwrap();
            let mut active_index = write_tx.open_table(CHAIN_ACTIVE_BLOCK_INDEX).unwrap();
            let mut slot_index = write_tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX).unwrap();
            for number in 1..=blocks {
                let slot = 20 * number;
                let mut hash = [0u8; 32];
                hash[24..].copy_from_slice(&number.to_be_bytes());
                let key = number as u128;
                let record = ChainRecord {
                    block_number: number,
                    slot_number: slot,
                    hash: Cow::Borrowed(hash.as_slice()),
                    prev_hash: Cow::Borrowed(&[]),
                    pool_id: Cow::Borrowed(&[]),
                    eta_v: Cow::Borrowed(&[]),
                    node_vkey: Cow::Borrowed(&[]),
                    node_vrf_vkey: Cow::Borrowed(&[]),
                    block_vrf_0: Cow::Borrowed(&[]),
                    block_vrf_1: Cow::Borrowed(&[]),
                    eta_vrf_0: Cow::Borrowed(&[]),
                    eta_vrf_1: Cow::Borrowed(&[]),
                    leader_vrf_0: Cow::Borrowed(&[]),
                    leader_vrf_1: Cow::Borrowed(&[]),
                    block_size: 0,
                    block_body_hash: Cow::Borrowed(&[]),
                    pool_opcert: Cow::Borrowed(&[]),
                    unknown_0: 0,
                    unknown_1: 0,
                    unknown_2: Cow::Borrowed(&[]),
                    protocol_major_version: 2,
                    protocol_minor_version: 0,
                    orphaned: false,
                };
                chain_table.insert(key, &record).unwrap();
                slot_index.insert(slot, key).unwrap();
                active_index.insert(number, (slot, hash)).unwrap();
            }
        }
        write_tx.commit().unwrap();
    }
}

impl BlockStore for RedbBlockStore {
    fn save_block(
        &mut self,
        pending_blocks: &[BlockHeader],
        shelley_genesis_hash: &str,
    ) -> Result<(), blockstore::Error> {
        Ok(self.redb_save_block(pending_blocks, shelley_genesis_hash)?)
    }

    fn rollback_to(&mut self, point: &pallas_network::miniprotocols::Point) -> Result<(), blockstore::Error> {
        Ok(self.redb_rollback_to(point)?)
    }

    fn load_blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>, blockstore::Error> {
        Ok(self.redb_load_blocks()?)
    }

    fn load_intersect_blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>, blockstore::Error> {
        Ok(self.redb_load_intersect_blocks()?)
    }

    fn find_block_by_hash(&mut self, hash_start: &str) -> Result<Option<Block>, blockstore::Error> {
        Ok(self.redb_find_block_by_hash(hash_start)?)
    }

    fn get_tip_slot_number(&mut self) -> Result<u64, blockstore::Error> {
        Ok(self.redb_get_tip_slot_number()?)
    }

    fn get_eta_v_before_slot(&mut self, slot_number: u64) -> Result<Hash<32>, blockstore::Error> {
        Ok(self.redb_get_eta_v_before_slot(slot_number)?)
    }

    fn get_prev_hash_before_slot(&mut self, slot_number: u64) -> Result<Option<Hash<32>>, blockstore::Error> {
        Ok(self.redb_get_prev_hash_before_slot(slot_number)?)
    }

    fn save_slots(
        &mut self,
        epoch: u64,
        pool_id: &str,
        slot_qty: u64,
        slots: &str,
        hash: &str,
    ) -> Result<(), blockstore::Error> {
        Ok(self.redb_save_slots(epoch, pool_id, slot_qty, slots, hash)?)
    }

    fn get_current_slots(&mut self, epoch: u64, pool_id: &str) -> Result<(u64, String), blockstore::Error> {
        Ok(self.redb_get_current_slots(epoch, pool_id)?)
    }

    fn get_previous_slots(&mut self, epoch: u64, pool_id: &str) -> Result<Option<String>, blockstore::Error> {
        Ok(self.redb_get_previous_slots(epoch, pool_id)?)
    }
}

#[cfg(test)]
pub(crate) fn encode_header_chain_record_for_test(block: &BlockHeader, prev_eta_v: Hash<32>) -> (Hash<32>, usize) {
    let pool_id = Hasher::<224>::hash(block.node_vkey.as_slice());
    let eta_v = generate_rolling_nonce(prev_eta_v, block.eta_vrf_0.as_slice());
    let record = ChainRecord::from_block(block, pool_id.as_slice(), eta_v.as_slice());
    let bytes = <ChainRecord<'static> as Value>::as_bytes(&record);
    (eta_v, std::hint::black_box(bytes.as_ref().len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use redb::{backends::FileBackend, BackendError, StorageBackend};
    use std::io;
    use std::path::PathBuf;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("cncli-redb-{}", Uuid::now_v7()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> PathBuf {
            self.0.join("chain.redb")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn header(number: u64, slot: u64, hash: u8, parent: u8) -> BlockHeader {
        use crate::nodeclient::sync::HeaderBytes;
        BlockHeader {
            block_number: number,
            slot_number: slot,
            hash: [hash; 32],
            prev_hash: HeaderBytes::from_slice(&[parent; 32]),
            node_vkey: HeaderBytes::from_slice(&[0; 32]),
            node_vrf_vkey: HeaderBytes::from_slice(&[0; 32]),
            block_vrf_0: HeaderBytes::new(),
            block_vrf_1: HeaderBytes::new(),
            eta_vrf_0: HeaderBytes::from_slice(&[hash; 32]),
            eta_vrf_1: HeaderBytes::new(),
            leader_vrf_0: HeaderBytes::new(),
            leader_vrf_1: HeaderBytes::new(),
            block_size: 0,
            block_body_hash: [0; 32],
            pool_opcert: HeaderBytes::new(),
            unknown_0: 0,
            unknown_1: 0,
            unknown_2: HeaderBytes::new(),
            protocol_major_version: 0,
            protocol_minor_version: 0,
        }
    }

    fn active(store: &RedbBlockStore) -> Vec<(u64, Vec<u8>, Vec<u8>)> {
        let tx = store.db.begin_read().unwrap();
        let table = tx.open_table(CHAIN_TABLE).unwrap();
        let mut result = table
            .iter()
            .unwrap()
            .filter_map(|row| {
                let (_, value) = row.unwrap();
                let record = value.value();
                (!record.orphaned).then(|| (record.block_number, record.hash.into_owned(), record.eta_v.into_owned()))
            })
            .collect::<Vec<_>>();
        result.sort_by_key(|row| row.0);
        result
    }

    #[derive(Debug)]
    struct FailingBackend {
        inner: FileBackend,
        armed: Arc<AtomicBool>,
    }

    impl StorageBackend for FailingBackend {
        fn len(&self) -> Result<u64, BackendError> {
            self.inner.len()
        }
        fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
            self.inner.read(offset, out)
        }
        fn set_len(&self, len: u64) -> Result<(), BackendError> {
            self.inner.set_len(len)
        }
        fn sync_data(&self) -> Result<(), BackendError> {
            self.inner.sync_data()
        }
        fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
            if self.armed.load(Ordering::SeqCst) {
                return Err(BackendError::Io(io::Error::other("injected write failure")));
            }
            self.inner.write(offset, data)
        }
        fn close(&self) -> Result<(), BackendError> {
            self.inner.close()
        }
    }

    #[test]
    fn failed_write_retains_batch_and_committed_prefix() {
        let fixture = Fixture::new();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(fixture.path())
            .unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let db = Builder::new()
            .create_with_backend(FailingBackend {
                inner: FileBackend::new(file),
                armed: armed.clone(),
            })
            .unwrap();
        RedbBlockStore::migrate(&db).unwrap();
        let mut store = RedbBlockStore { db };
        let genesis = "00".repeat(32);
        let prefix = [header(1, 10, 1, 0), header(2, 20, 2, 1)];
        store.redb_save_block(&prefix, &genesis).unwrap();
        let before = active(&store);
        // Replacing the old suffix also proves orphaning rolls back on failure.
        let pending = vec![header(2, 30, 4, 1), header(3, 40, 5, 4)];
        let encoded = format!("{pending:?}");
        armed.store(true, Ordering::SeqCst);
        assert!(store.redb_save_block(&pending, &genesis).is_err());
        assert_eq!(format!("{pending:?}"), encoded);
        drop(store);
        armed.store(false, Ordering::SeqCst);
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        assert_eq!(active(&store), before);
        store.redb_save_block(&pending, &genesis).unwrap();
        let expected_nonce = generate_rolling_nonce(
            generate_rolling_nonce(Hash::from(before[0].2.as_slice()), &pending[0].eta_vrf_0),
            &pending[1].eta_vrf_0,
        );
        assert_eq!(
            active(&store),
            vec![
                before[0].clone(),
                (
                    2,
                    vec![4; 32],
                    generate_rolling_nonce(Hash::from(before[0].2.as_slice()), &pending[0].eta_vrf_0).to_vec()
                ),
                (3, vec![5; 32], expected_nonce.to_vec()),
            ]
        );
        assert!(
            store
                .redb_find_block_by_hash(&"02".repeat(32))
                .unwrap()
                .unwrap()
                .orphaned
        );
    }

    #[test]
    fn invalid_batches_do_not_mutate_chain() {
        let fixture = Fixture::new();
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        let genesis = "00".repeat(32);
        store.redb_save_block(&[], "not hex").unwrap();
        assert!(matches!(
            store.redb_save_block(&[header(0, 1, 1, 0)], &genesis),
            Err(Error::DataIntegrity(_))
        ));
        assert!(matches!(
            store.redb_save_block(&[header(1, 10, 1, 0)], "00"),
            Err(Error::DataIntegrity(_))
        ));
        store.redb_save_block(&[header(1, 10, 1, 0)], &genesis).unwrap();
        let before = active(&store);
        for pending in [
            vec![header(3, 30, 3, 2)],
            vec![header(2, 20, 2, 9)],
            vec![header(2, 10, 2, 1)],
            vec![header(2, 20, 2, 1), header(4, 30, 3, 2)],
            vec![header(2, 20, 2, 1), header(3, 20, 3, 2)],
            vec![header(2, 20, 2, 1), header(3, 30, 3, 9)],
            vec![header(u64::MAX, 20, 2, 1), header(1, 30, 3, 2)],
        ] {
            assert!(matches!(
                store.redb_save_block(&pending, &genesis),
                Err(Error::DataIntegrity(_))
            ));
            assert_eq!(active(&store), before);
        }
        let tx = store.db.begin_write().unwrap();
        {
            let mut table = tx.open_table(CHAIN_TABLE).unwrap();
            let (key, mut record) = {
                let row = table.iter().unwrap().next().unwrap().unwrap();
                (row.0.value(), row.1.value().into_owned())
            };
            record.eta_v = Cow::Owned(vec![0; 31]);
            table.insert(key, &record).unwrap();
        }
        tx.commit().unwrap();
        let corrupt = active(&store);
        assert!(matches!(
            store.redb_save_block(&[header(2, 20, 2, 1)], &genesis),
            Err(Error::DataIntegrity(_))
        ));
        assert_eq!(active(&store), corrupt);
    }

    #[test]
    fn duplicate_active_slots_and_broken_index_fail_closed() {
        use pallas_network::miniprotocols::Point;
        for missing_record in [false, true] {
            let fixture = Fixture::new();
            let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
            store.redb_save_block(&[header(1, 10, 1, 0)], &"00".repeat(32)).unwrap();
            let before = active(&store);
            let tx = store.db.begin_write().unwrap();
            {
                let mut table = tx.open_table(CHAIN_TABLE).unwrap();
                if !missing_record {
                    let record = table.iter().unwrap().next().unwrap().unwrap().1.value().into_owned();
                    table.insert(0, &record).unwrap();
                }
                tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX)
                    .unwrap()
                    .insert(10, 0)
                    .unwrap();
            }
            tx.commit().unwrap();
            let corrupted = active(&store);
            assert!(matches!(store.redb_load_blocks(), Err(Error::DataIntegrity(_))));
            assert!(matches!(store.redb_get_tip_slot_number(), Err(Error::DataIntegrity(_))));
            assert!(matches!(
                store.redb_get_eta_v_before_slot(11),
                Err(Error::DataIntegrity(_))
            ));
            assert!(matches!(
                store.redb_get_prev_hash_before_slot(11),
                Err(Error::DataIntegrity(_))
            ));
            assert!(matches!(
                store.redb_rollback_to(&Point::Specific(10, vec![1; 32])),
                Err(Error::DataIntegrity(_))
            ));
            assert_eq!(active(&store), corrupted);
            let tx = store.db.begin_write().unwrap();
            {
                tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX)
                    .unwrap()
                    .remove(10, 0)
                    .unwrap();
                if !missing_record {
                    tx.open_table(CHAIN_TABLE).unwrap().remove(0).unwrap();
                }
            }
            tx.commit().unwrap();
            assert_eq!(active(&store), before);
            assert_eq!(store.redb_get_tip_slot_number().unwrap(), 10);
        }
    }

    #[test]
    fn indexed_reads_use_slot_order_and_skip_orphan_history() {
        use pallas_network::miniprotocols::Point;
        let fixture = Fixture::new();
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        store
            .redb_save_block(&[header(1, 10, 1, 0), header(2, 1_000_000, 2, 1)], &"00".repeat(32))
            .unwrap();
        // Reverse physical key order while preserving both native indexes.
        let tx = store.db.begin_write().unwrap();
        {
            let mut table = tx.open_table(CHAIN_TABLE).unwrap();
            let records = table
                .iter()
                .unwrap()
                .map(|row| {
                    let (key, value) = row.unwrap();
                    (key.value(), value.value().into_owned())
                })
                .collect::<Vec<_>>();
            let mut slots = tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX).unwrap();
            let mut hashes = tx.open_multimap_table(CHAIN_TABLE_HASH_INDEX).unwrap();
            for (key, record) in records {
                table.remove(key).unwrap();
                slots.remove(record.slot_number, key).unwrap();
                hashes.remove(record.hash.as_ref(), key).unwrap();
                let new_key = if record.slot_number == 10 { u128::MAX } else { 0 };
                slots.insert(record.slot_number, new_key).unwrap();
                hashes.insert(record.hash.as_ref(), new_key).unwrap();
                table.insert(new_key, &record).unwrap();
            }
        }
        tx.commit().unwrap();
        assert_eq!(
            store.redb_load_blocks().unwrap(),
            vec![(1_000_000, vec![2; 32]), (10, vec![1; 32])]
        );
        assert_eq!(store.redb_get_tip_slot_number().unwrap(), 1_000_000);
        assert_eq!(
            store.redb_get_prev_hash_before_slot(1_000_001).unwrap(),
            Some(Hash::from([1; 32]))
        );
        assert_eq!(
            store.redb_get_prev_hash_before_slot(1_000_000).unwrap(),
            Some(Hash::from([0; 32]))
        );
        assert!(matches!(store.redb_get_eta_v_before_slot(10), Err(Error::DataNotFound)));
        let before = active(&store);
        assert!(matches!(
            store.redb_rollback_to(&Point::Specific(10, vec![9; 32])),
            Err(Error::DataIntegrity(message)) if message == "Rollback point not found in active chain"
        ));
        assert_eq!(active(&store), before);
        store.redb_rollback_to(&Point::Specific(10, vec![1; 32])).unwrap();
        assert_eq!(store.redb_get_tip_slot_number().unwrap(), 10);
        assert_eq!(store.redb_load_blocks().unwrap(), vec![(10, vec![1; 32])]);
        assert!(
            store
                .redb_find_block_by_hash(&hex::encode([2; 32]))
                .unwrap()
                .unwrap()
                .orphaned
        );
        let expected_nonce = generate_rolling_nonce(Hash::from([0; 32]), &[1; 32]);
        assert_eq!(store.redb_get_eta_v_before_slot(u64::MAX).unwrap(), expected_nonce);
        store.redb_rollback_to(&Point::Origin).unwrap();
        assert_eq!(store.redb_get_tip_slot_number().unwrap(), 0);
        assert!(store.redb_load_blocks().unwrap().is_empty());
        assert!(matches!(
            store.redb_get_prev_hash_before_slot(u64::MAX),
            Err(Error::DataNotFound)
        ));
    }

    #[test]
    fn future_and_missing_schema_metadata_fail_closed() {
        let future_version = RedbBlockStore::DB_VERSION + 1;
        for metadata in [Some(future_version), None] {
            let fixture = Fixture::new();
            let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
            store.redb_save_block(&[header(1, 10, 1, 0)], &"00".repeat(32)).unwrap();
            let before = active(&store);
            let tx = store.db.begin_write().unwrap();
            if let Some(version) = metadata {
                tx.open_table(VERSION_TABLE)
                    .unwrap()
                    .insert("version", version)
                    .unwrap();
            } else {
                tx.delete_table(VERSION_TABLE).unwrap();
            }
            tx.commit().unwrap();
            drop(store);
            let result = RedbBlockStore::new(&fixture.path());
            match metadata {
                Some(v) if v == future_version => assert!(matches!(
                    result,
                    Err(Error::UnsupportedSchemaVersion { found, supported })
                        if found == future_version && supported == RedbBlockStore::DB_VERSION
                )),
                None => assert!(matches!(result, Err(Error::DataIntegrity(_)))),
                _ => unreachable!(),
            }
            let raw = RedbBlockStore {
                db: Database::open(fixture.path()).unwrap(),
            };
            assert_eq!(active(&raw), before);
            let tx = raw.db.begin_read().unwrap();
            match metadata {
                Some(version) => assert_eq!(
                    tx.open_table(VERSION_TABLE)
                        .unwrap()
                        .get("version")
                        .unwrap()
                        .unwrap()
                        .value(),
                    version
                ),
                None => assert!(matches!(
                    tx.open_table(VERSION_TABLE),
                    Err(redb::TableError::TableDoesNotExist(_))
                )),
            }
        }
    }

    #[test]
    fn empty_version_table_is_corruption_and_version_zero_upgrades() {
        for version in [None, Some(0)] {
            let fixture = Fixture::new();
            let db = Database::create(fixture.path()).unwrap();
            let tx = db.begin_write().unwrap();
            {
                let mut table = tx.open_table(VERSION_TABLE).unwrap();
                if let Some(version) = version {
                    table.insert("version", version).unwrap();
                }
            }
            tx.commit().unwrap();
            drop(db);
            if version.is_none() {
                assert!(matches!(
                    RedbBlockStore::new(&fixture.path()),
                    Err(Error::DataIntegrity(_))
                ));
                let db = Database::open(fixture.path()).unwrap();
                let tx = db.begin_read().unwrap();
                assert!(tx.open_table(VERSION_TABLE).unwrap().get("version").unwrap().is_none());
                assert!(matches!(
                    tx.open_table(CHAIN_TABLE),
                    Err(redb::TableError::TableDoesNotExist(_))
                ));
            } else {
                let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
                store.redb_save_block(&[header(1, 10, 1, 0)], &"00".repeat(32)).unwrap();
                assert_eq!(active(&store).len(), 1);
                store.redb_save_slots(1, "01", 2, "[10,20]", "02").unwrap();
                assert_eq!(store.redb_get_current_slots(1, "01").unwrap(), (2, "02".into()));
                let tx = store.db.begin_read().unwrap();
                assert_eq!(
                    tx.open_table(VERSION_TABLE)
                        .unwrap()
                        .get("version")
                        .unwrap()
                        .unwrap()
                        .value(),
                    RedbBlockStore::DB_VERSION
                );
            }
        }
    }

    fn active_index_entries(store: &RedbBlockStore) -> Vec<(u64, u64, Vec<u8>)> {
        let tx = store.db.begin_read().unwrap();
        let table = tx.open_table(CHAIN_ACTIVE_BLOCK_INDEX).unwrap();
        table
            .iter()
            .unwrap()
            .map(|entry| {
                let (key, value) = entry.unwrap();
                let (slot, hash) = value.value();
                (key.value(), slot, hash.to_vec())
            })
            .collect()
    }

    fn active_chain_table_entries(store: &RedbBlockStore) -> Vec<(u64, u64, Vec<u8>)> {
        let tx = store.db.begin_read().unwrap();
        let table = tx.open_table(CHAIN_TABLE).unwrap();
        let mut rows = table
            .iter()
            .unwrap()
            .filter_map(|entry| {
                let (_, guard) = entry.unwrap();
                let record = guard.value();
                (!record.orphaned).then(|| (record.block_number, record.slot_number, record.hash.into_owned()))
            })
            .collect::<Vec<_>>();
        rows.sort_by_key(|row| row.0);
        rows
    }

    #[test]
    fn v1_migration_backfills_active_index_and_rolls_back_on_write_or_integrity_failure() {
        let fixture = Fixture::new();
        // Construct a genuine version-1 database without CHAIN_ACTIVE_BLOCK_INDEX, containing
        // both canonical active blocks and an orphaned fork block, plus saved slot data.
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        let genesis = "00".repeat(32);
        store
            .redb_save_block(
                &[header(1, 10, 1, 0), header(2, 20, 2, 1), header(3, 30, 3, 2)],
                &genesis,
            )
            .unwrap();
        store.redb_save_block(&[header(2, 25, 12, 1)], &genesis).unwrap();
        store.redb_save_slots(7, "0102", 3, "[10,20,30]", "0a0b").unwrap();
        let tx = store.db.begin_write().unwrap();
        {
            assert!(tx.delete_table(CHAIN_ACTIVE_BLOCK_INDEX).unwrap());
            tx.open_table(VERSION_TABLE).unwrap().insert("version", 1).unwrap();
        }
        tx.commit().unwrap();
        let expected_active = active(&store);
        drop(store);

        // Inject a write failure during v1 -> v2 migration and verify atomic rollback.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(fixture.path())
            .unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let failing_db = Builder::new()
            .create_with_backend(FailingBackend {
                inner: FileBackend::new(file),
                armed: Arc::clone(&armed),
            })
            .unwrap();
        armed.store(true, Ordering::SeqCst);
        assert!(RedbBlockStore::migrate(&failing_db).is_err());
        drop(failing_db);

        let raw_db = Database::open(fixture.path()).unwrap();
        {
            let read_tx = raw_db.begin_read().unwrap();
            assert_eq!(
                read_tx
                    .open_table(VERSION_TABLE)
                    .unwrap()
                    .get("version")
                    .unwrap()
                    .unwrap()
                    .value(),
                1
            );
            assert!(matches!(
                read_tx.open_table(CHAIN_ACTIVE_BLOCK_INDEX),
                Err(redb::TableError::TableDoesNotExist(_))
            ));
        }
        drop(raw_db);

        // Disarm write failure and verify clean v1 -> v2 upgrade and backfill.
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        assert_eq!(active(&store), expected_active);
        assert_eq!(
            active_index_entries(&store),
            vec![(1, 10, vec![1; 32]), (2, 25, vec![12; 32])]
        );
        assert_eq!(active_index_entries(&store), active_chain_table_entries(&store));
        assert_eq!(store.redb_get_current_slots(7, "0102").unwrap(), (3, "0a0b".into()));
        CHAIN_RECORD_DECODES.with(|c| c.set(0));
        ACTIVE_BLOCK_INDEX_LOOKUPS.with(|c| c.set(0));
        assert_eq!(
            store.redb_load_intersect_blocks().unwrap(),
            vec![(25, vec![12; 32]), (10, vec![1; 32])]
        );
        assert_eq!(CHAIN_RECORD_DECODES.with(|c| c.get()), 0);
        assert!(ACTIVE_BLOCK_INDEX_LOOKUPS.with(|c| c.get()) <= 20);
        drop(store);

        // Corrupt a v1 database with duplicate active block_number and verify fail-closed rollback.
        let corrupt_fixture = Fixture::new();
        let mut corrupt_store = RedbBlockStore::new(&corrupt_fixture.path()).unwrap();
        corrupt_store.redb_save_block(&[header(1, 10, 1, 0)], &genesis).unwrap();
        let tx = corrupt_store.db.begin_write().unwrap();
        {
            let mut chain_table = tx.open_table(CHAIN_TABLE).unwrap();
            let existing = chain_table
                .iter()
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .1
                .value()
                .into_owned();
            chain_table.insert(999, &existing).unwrap();
            tx.delete_table(CHAIN_ACTIVE_BLOCK_INDEX).unwrap();
            tx.open_table(VERSION_TABLE).unwrap().insert("version", 1).unwrap();
        }
        tx.commit().unwrap();
        drop(corrupt_store);
        assert!(matches!(
            RedbBlockStore::new(&corrupt_fixture.path()),
            Err(Error::DataIntegrity(_))
        ));
        let raw_db = Database::open(corrupt_fixture.path()).unwrap();
        let read_tx = raw_db.begin_read().unwrap();
        assert_eq!(
            read_tx
                .open_table(VERSION_TABLE)
                .unwrap()
                .get("version")
                .unwrap()
                .unwrap()
                .value(),
            1
        );
        assert!(matches!(
            read_tx.open_table(CHAIN_ACTIVE_BLOCK_INDEX),
            Err(redb::TableError::TableDoesNotExist(_))
        ));
    }

    #[test]
    fn active_block_index_never_retains_orphans_across_forks_and_rollbacks() {
        use pallas_network::miniprotocols::Point;
        let fixture = Fixture::new();
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        let genesis = "00".repeat(32);

        // Build 5-block chain [1..=5]
        store
            .redb_save_block(
                &[
                    header(1, 10, 1, 0),
                    header(2, 20, 2, 1),
                    header(3, 30, 3, 2),
                    header(4, 40, 4, 3),
                    header(5, 50, 5, 4),
                ],
                &genesis,
            )
            .unwrap();
        assert_eq!(active_index_entries(&store), active_chain_table_entries(&store));

        // Replace suffix [2..=5] with a shorter fork [2..=3]: blocks 4 and 5 must be removed!
        store
            .redb_save_block(&[header(2, 25, 22, 1), header(3, 35, 33, 22)], &genesis)
            .unwrap();
        assert_eq!(
            active_index_entries(&store),
            vec![(1, 10, vec![1; 32]), (2, 25, vec![22; 32]), (3, 35, vec![33; 32])]
        );
        assert_eq!(active_index_entries(&store), active_chain_table_entries(&store));

        // Rollback to Specific(25, [22; 32]): block 3 must be removed!
        store.redb_rollback_to(&Point::Specific(25, vec![22; 32])).unwrap();
        assert_eq!(
            active_index_entries(&store),
            vec![(1, 10, vec![1; 32]), (2, 25, vec![22; 32])]
        );
        assert_eq!(active_index_entries(&store), active_chain_table_entries(&store));

        // Rollback to Origin: index must become completely empty while history remains in CHAIN_TABLE.
        store.redb_rollback_to(&Point::Origin).unwrap();
        assert!(active_index_entries(&store).is_empty());
        assert!(store.redb_load_intersect_blocks().unwrap().is_empty());

        // Start post-genesis active chain [100..=102]
        store
            .redb_save_block(
                &[
                    header(100, 1000, 50, 49),
                    header(101, 1010, 51, 50),
                    header(102, 1020, 52, 51),
                ],
                &genesis,
            )
            .unwrap();
        assert_eq!(
            active_index_entries(&store),
            vec![
                (100, 1000, vec![50; 32]),
                (101, 1010, vec![51; 32]),
                (102, 1020, vec![52; 32]),
            ]
        );
        assert_eq!(active_index_entries(&store), active_chain_table_entries(&store));
    }

    #[test]
    fn intersect_blocks_reads_at_most_20_entries_and_decodes_zero_chain_records_on_300k_store() {
        const BLOCKS: u64 = 300_000;
        let fixture = Fixture::new();
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        {
            let write_tx = store.db.begin_write().unwrap();
            {
                let mut chain_table = write_tx.open_table(CHAIN_TABLE).unwrap();
                let mut active_index = write_tx.open_table(CHAIN_ACTIVE_BLOCK_INDEX).unwrap();
                let mut slot_index = write_tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX).unwrap();
                for number in 1..=BLOCKS {
                    let slot = 20 * number;
                    let mut hash = [0u8; 32];
                    hash[24..].copy_from_slice(&number.to_be_bytes());
                    let mut prev_hash = [0u8; 32];
                    prev_hash[24..].copy_from_slice(&(number - 1).to_be_bytes());
                    let key = number as u128;
                    let record = ChainRecord {
                        block_number: number,
                        slot_number: slot,
                        hash: Cow::Borrowed(hash.as_slice()),
                        prev_hash: Cow::Borrowed(prev_hash.as_slice()),
                        pool_id: Cow::Borrowed(&[0; 28]),
                        eta_v: Cow::Borrowed(&[0; 32]),
                        node_vkey: Cow::Borrowed(&[0; 32]),
                        node_vrf_vkey: Cow::Borrowed(&[0; 32]),
                        block_vrf_0: Cow::Borrowed(&[]),
                        block_vrf_1: Cow::Borrowed(&[]),
                        eta_vrf_0: Cow::Borrowed(&[0; 32]),
                        eta_vrf_1: Cow::Borrowed(&[]),
                        leader_vrf_0: Cow::Borrowed(&[]),
                        leader_vrf_1: Cow::Borrowed(&[]),
                        block_size: 0,
                        block_body_hash: Cow::Borrowed(&[0; 32]),
                        pool_opcert: Cow::Borrowed(&[]),
                        unknown_0: 0,
                        unknown_1: 0,
                        unknown_2: Cow::Borrowed(&[]),
                        protocol_major_version: 2,
                        protocol_minor_version: 0,
                        orphaned: false,
                    };
                    chain_table.insert(key, &record).unwrap();
                    slot_index.insert(slot, key).unwrap();
                    active_index.insert(number, (slot, hash)).unwrap();
                }
                // Insert an orphaned record above tip to verify it is never returned or decoded.
                let orphan_key = (BLOCKS + 1) as u128;
                let orphan_record = ChainRecord {
                    block_number: BLOCKS + 1,
                    slot_number: 20 * (BLOCKS + 1),
                    hash: Cow::Borrowed(&[0xff; 32]),
                    prev_hash: Cow::Borrowed(&[0; 32]),
                    pool_id: Cow::Borrowed(&[0; 28]),
                    eta_v: Cow::Borrowed(&[0; 32]),
                    node_vkey: Cow::Borrowed(&[0; 32]),
                    node_vrf_vkey: Cow::Borrowed(&[0; 32]),
                    block_vrf_0: Cow::Borrowed(&[]),
                    block_vrf_1: Cow::Borrowed(&[]),
                    eta_vrf_0: Cow::Borrowed(&[0; 32]),
                    eta_vrf_1: Cow::Borrowed(&[]),
                    leader_vrf_0: Cow::Borrowed(&[]),
                    leader_vrf_1: Cow::Borrowed(&[]),
                    block_size: 0,
                    block_body_hash: Cow::Borrowed(&[0; 32]),
                    pool_opcert: Cow::Borrowed(&[]),
                    unknown_0: 0,
                    unknown_1: 0,
                    unknown_2: Cow::Borrowed(&[]),
                    protocol_major_version: 2,
                    protocol_minor_version: 0,
                    orphaned: true,
                };
                chain_table.insert(orphan_key, &orphan_record).unwrap();
                slot_index.insert(20 * (BLOCKS + 1), orphan_key).unwrap();
            }
            write_tx.commit().unwrap();
        }

        CHAIN_RECORD_DECODES.with(|c| c.set(0));
        ACTIVE_BLOCK_INDEX_LOOKUPS.with(|c| c.set(0));
        let checkpoints = store.redb_load_intersect_blocks().unwrap();
        let decodes = CHAIN_RECORD_DECODES.with(|c| c.get());
        let lookups = ACTIVE_BLOCK_INDEX_LOOKUPS.with(|c| c.get());
        eprintln!("300k Redb intersect lookup: {lookups} index lookups, {decodes} ChainRecord decodes");
        assert_eq!(decodes, 0, "expected 0 ChainRecord decodes, got {decodes}");
        assert!(lookups <= 20, "expected <= 20 index lookups, got {lookups}");
        assert_eq!(checkpoints.len(), 20);
        for (idx, &offset) in blockstore::INTERSECT_BLOCK_OFFSETS.iter().enumerate() {
            let expected_number = BLOCKS - offset;
            let mut expected_hash = vec![0u8; 32];
            expected_hash[24..].copy_from_slice(&expected_number.to_be_bytes());
            assert_eq!(checkpoints[idx], (20 * expected_number, expected_hash));
        }
    }

    fn make_chain_record(block_number: u64, slot_number: u64, hash: Vec<u8>, orphaned: bool) -> ChainRecord<'static> {
        ChainRecord {
            block_number,
            slot_number,
            hash: Cow::Owned(hash),
            prev_hash: Cow::Owned(vec![0x11; 32]),
            pool_id: Cow::Owned(vec![0x22; 28]),
            eta_v: Cow::Owned(vec![0x33; 32]),
            node_vkey: Cow::Owned(vec![0x44; 32]),
            node_vrf_vkey: Cow::Owned(vec![0x55; 32]),
            block_vrf_0: Cow::Owned(vec![]),
            block_vrf_1: Cow::Owned(vec![]),
            eta_vrf_0: Cow::Owned(vec![0x66; 32]),
            eta_vrf_1: Cow::Owned(vec![]),
            leader_vrf_0: Cow::Owned(vec![0x77; 32]),
            leader_vrf_1: Cow::Owned(vec![]),
            block_size: 0,
            block_body_hash: Cow::Owned(vec![0x88; 32]),
            pool_opcert: Cow::Owned(vec![]),
            unknown_0: 0,
            unknown_1: 0,
            unknown_2: Cow::Owned(vec![]),
            protocol_major_version: 2,
            protocol_minor_version: 0,
            orphaned,
        }
    }

    #[test]
    fn find_block_by_hash_queries_hash_index_in_descending_key_order_and_bounds_decodes() {
        let fixture = Fixture::new();
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();

        // Empty store returns Ok(None) with 0 decodes.
        CHAIN_RECORD_DECODES.with(|c| c.set(0));
        assert!(store.redb_find_block_by_hash("").unwrap().is_none());
        assert!(store.redb_find_block_by_hash("00").unwrap().is_none());
        assert_eq!(CHAIN_RECORD_DECODES.with(|c| c.get()), 0);

        let mut hash_ab_low = vec![0xab; 32];
        hash_ab_low[1] = 0x10;
        let mut hash_ab_high = vec![0xab; 32];
        hash_ab_high[1] = 0xf4;

        let mut hash_0aff = vec![0x00; 32];
        hash_0aff[0] = 0x0a;
        hash_0aff[1] = 0xff;
        hash_0aff[2] = 0x12;

        let mut hash_0cf0 = vec![0x00; 32];
        hash_0cf0[0] = 0x0c;
        hash_0cf0[1] = 0xf0;

        let mut hash_0cff = vec![0x00; 32];
        hash_0cff[0] = 0x0c;
        hash_0cff[1] = 0xff;

        let mut hash_0d00 = vec![0x00; 32];
        hash_0d00[0] = 0x0d;
        hash_0d00[1] = 0x00;

        let mut hash_f0 = vec![0x00; 32];
        hash_f0[0] = 0xf0;
        hash_f0[1] = 0x23;

        let mut hash_ff_mid = vec![0xff; 32];
        hash_ff_mid[1] = 0x01;

        let hash_ff_max = vec![0xff; 32];

        {
            let write_tx = store.db.begin_write().unwrap();
            {
                let mut chain_table = write_tx.open_table(CHAIN_TABLE).unwrap();
                let mut hash_index = write_tx.open_multimap_table(CHAIN_TABLE_HASH_INDEX).unwrap();

                // Smaller hash bytes at higher u128 key (900) vs larger hash bytes at lower u128 key (100):
                // prefix "ab" must pick key 900 (descending u128 order), not hash_ab_high!
                for (key, number, slot, hash, orphaned) in [
                    (900_u128, 1_u64, 10_u64, hash_ab_low.clone(), false),
                    (100_u128, 2_u64, 20_u64, hash_ab_high.clone(), true),
                    (200_u128, 3_u64, 30_u64, hash_0aff.clone(), false),
                    (300_u128, 4_u64, 40_u64, hash_0cf0.clone(), false),
                    (400_u128, 5_u64, 50_u64, hash_0cff.clone(), true),
                    (500_u128, 6_u64, 60_u64, hash_0d00.clone(), false),
                    (600_u128, 7_u64, 70_u64, hash_f0.clone(), false),
                    (u128::MAX - 1, 8_u64, 80_u64, hash_ff_mid.clone(), true),
                    (700_u128, 9_u64, 90_u64, hash_ff_max.clone(), false),
                    // Duplicate hash entry with higher u128 key on hash_ab_high when queried specifically:
                    (950_u128, 10_u64, 100_u64, hash_ab_high.clone(), false),
                ] {
                    chain_table
                        .insert(key, make_chain_record(number, slot, hash.clone(), orphaned))
                        .unwrap();
                    hash_index.insert(hash.as_slice(), key).unwrap();
                }
            }
            write_tx.commit().unwrap();
        }

        let mut assert_lookup = |query: &str, expected_block_number: Option<u64>, expected_orphaned: bool| {
            CHAIN_RECORD_DECODES.with(|c| c.set(0));
            HASH_INDEX_LOOKUPS.with(|c| c.set(0));
            let result = store.redb_find_block_by_hash(query).unwrap();
            let decodes = CHAIN_RECORD_DECODES.with(|c| c.get());
            let lookups = HASH_INDEX_LOOKUPS.with(|c| c.get());
            assert_eq!(lookups, 1, "expected 1 hash index lookup for {query:?}");
            match expected_block_number {
                Some(number) => {
                    let block = result.unwrap_or_else(|| panic!("expected match for {query:?}"));
                    assert_eq!(block.block_number, number, "wrong block for {query:?}");
                    assert_eq!(block.orphaned, expected_orphaned, "wrong orphan flag for {query:?}");
                    assert_eq!(decodes, 1, "expected 1 ChainRecord decode for {query:?}, got {decodes}");
                }
                None => {
                    assert!(result.is_none(), "expected None for {query:?}");
                    assert_eq!(
                        decodes, 0,
                        "expected 0 ChainRecord decodes for {query:?}, got {decodes}"
                    );
                }
            }
        };

        // Exact 64-char lookups (including duplicate hash picking key 950 over key 100).
        assert_lookup(&hex::encode(&hash_ab_low), Some(1), false);
        assert_lookup(&hex::encode(&hash_ab_high), Some(10), false);
        assert_lookup(&hex::encode(&hash_ff_max), Some(9), false);

        // Even and odd prefix lookups selecting highest u128 key (950 > 900 > 100 for "ab"; 900 for "ab1").
        assert_lookup("ab", Some(10), false);
        assert_lookup("ab1", Some(1), false);
        assert_lookup("abf", Some(10), false);

        // Carry across 0xff bytes on even and odd prefixes without bleeding into 0x0b or 0x0d.
        assert_lookup("0aff", Some(3), false);
        assert_lookup("0aff1", Some(3), false);
        assert_lookup("0cf", Some(5), true);
        assert_lookup("0cf0", Some(4), false);
        assert_lookup("0cff", Some(5), true);
        assert_lookup("0d", Some(6), false);

        // 0xff-prefixed odd and even lookups using unbounded upper bound, picking u128::MAX - 1 (block 8) over 700 (block 9).
        assert_lookup("f", Some(8), true);
        assert_lookup("f0", Some(7), false);
        assert_lookup("ff", Some(8), true);
        assert_lookup("ff0", Some(8), true);
        assert_lookup("fff", Some(9), false);
        assert_lookup("ffff", Some(9), false);

        // Missing full, even, odd, and 0xff-adjacent lookups decode zero records.
        assert_lookup(&"ee".repeat(32), None, false);
        assert_lookup("0b", None, false);
        assert_lookup("0ce", None, false);
        assert_lookup("ff2", None, false);

        // Empty prefix selects highest u128 key (u128::MAX - 1 -> block 8) with 1 decode.
        CHAIN_RECORD_DECODES.with(|c| c.set(0));
        let empty_match = store.redb_find_block_by_hash("").unwrap().unwrap();
        assert_eq!(empty_match.block_number, 8);
        assert_eq!(CHAIN_RECORD_DECODES.with(|c| c.get()), 1);

        // Uppercase, non-hex, wildcard, and 65-char inputs return Ok(None) with 0 index lookups and 0 decodes.
        for invalid in [
            "AB",
            "Ab1",
            &hex::encode(&hash_ab_low).to_ascii_uppercase(),
            "zzzz",
            "0g",
            "%",
            "_",
            &format!("{}0", hex::encode(&hash_ab_low)),
            &"f".repeat(65),
        ] {
            CHAIN_RECORD_DECODES.with(|c| c.set(0));
            HASH_INDEX_LOOKUPS.with(|c| c.set(0));
            assert!(
                store.redb_find_block_by_hash(invalid).unwrap().is_none(),
                "expected None for {invalid:?}"
            );
            assert_eq!(CHAIN_RECORD_DECODES.with(|c| c.get()), 0);
            assert_eq!(HASH_INDEX_LOOKUPS.with(|c| c.get()), 0);
        }
    }

    fn encode_bincode_legacy_chain_record(record: &ChainRecord<'_>) -> Vec<u8> {
        fn push_u64(buf: &mut Vec<u8>, v: u64) {
            buf.extend_from_slice(&v.to_le_bytes());
        }
        fn push_bytes(buf: &mut Vec<u8>, b: &[u8]) {
            push_u64(buf, b.len() as u64);
            buf.extend_from_slice(b);
        }
        let mut out = Vec::new();
        push_u64(&mut out, record.block_number);
        push_u64(&mut out, record.slot_number);
        push_bytes(&mut out, record.hash.as_ref());
        push_bytes(&mut out, record.prev_hash.as_ref());
        push_bytes(&mut out, record.pool_id.as_ref());
        push_bytes(&mut out, record.eta_v.as_ref());
        push_bytes(&mut out, record.node_vkey.as_ref());
        push_bytes(&mut out, record.node_vrf_vkey.as_ref());
        push_bytes(&mut out, record.block_vrf_0.as_ref());
        push_bytes(&mut out, record.block_vrf_1.as_ref());
        push_bytes(&mut out, record.eta_vrf_0.as_ref());
        push_bytes(&mut out, record.eta_vrf_1.as_ref());
        push_bytes(&mut out, record.leader_vrf_0.as_ref());
        push_bytes(&mut out, record.leader_vrf_1.as_ref());
        push_u64(&mut out, record.block_size);
        push_bytes(&mut out, record.block_body_hash.as_ref());
        push_bytes(&mut out, record.pool_opcert.as_ref());
        push_u64(&mut out, record.unknown_0);
        push_u64(&mut out, record.unknown_1);
        push_bytes(&mut out, record.unknown_2.as_ref());
        push_u64(&mut out, record.protocol_major_version);
        push_u64(&mut out, record.protocol_minor_version);
        out.push(u8::from(record.orphaned));
        out
    }

    fn encode_bincode_legacy_slots_record(record: &SlotsRecord) -> Vec<u8> {
        fn push_u64(buf: &mut Vec<u8>, v: u64) {
            buf.extend_from_slice(&v.to_le_bytes());
        }
        fn push_bytes(buf: &mut Vec<u8>, b: &[u8]) {
            push_u64(buf, b.len() as u64);
            buf.extend_from_slice(b);
        }
        let mut out = Vec::new();
        push_u64(&mut out, record.epoch);
        push_bytes(&mut out, &record.pool_id);
        push_u64(&mut out, record.slot_qty);
        push_bytes(&mut out, record.slots.as_bytes());
        push_bytes(&mut out, &record.hash);
        out
    }

    #[test]
    fn borrowed_chain_record_matches_legacy_vec_bincode_bytes_and_roundtrips_cleanly() {
        assert_eq!(RedbBlockStore::DB_VERSION, 3);
        assert_eq!(
            <ChainRecord<'static> as Value>::type_name(),
            TypeName::new("ChainRecord")
        );
        assert_eq!(<SlotsRecord as Value>::type_name(), TypeName::new("SlotsRecord"));

        let oversized = vec![0xee; 1200];
        for (idx, unknown_2_slice) in [[0xaa; 64].as_slice(), &[][..], oversized.as_slice()]
            .into_iter()
            .enumerate()
        {
            let hash = [0x11; 32];
            let prev_hash = if idx == 1 { &[][..] } else { [0x22; 32].as_slice() };
            let pool_id = [0x33; 28];
            let eta_v = [0x44; 32];
            let node_vkey = [0x55; 32];
            let node_vrf_vkey = [0x66; 32];
            let block_vrf_0 = [0x77; 64];
            let block_vrf_1 = [0x88; 80];
            let eta_vrf_0 = [0x99; 64];
            let eta_vrf_1 = [0xab; 80];
            let leader_vrf_0 = [0xbc; 64];
            let leader_vrf_1 = [0xcd; 80];
            let block_body_hash = [0xde; 32];
            let pool_opcert = [0xef; 32];

            let borrowed = ChainRecord {
                block_number: 1_000 + idx as u64,
                slot_number: 20_000 + idx as u64,
                hash: Cow::Borrowed(&hash),
                prev_hash: Cow::Borrowed(prev_hash),
                pool_id: Cow::Borrowed(&pool_id),
                eta_v: Cow::Borrowed(&eta_v),
                node_vkey: Cow::Borrowed(&node_vkey),
                node_vrf_vkey: Cow::Borrowed(&node_vrf_vkey),
                block_vrf_0: Cow::Borrowed(&block_vrf_0),
                block_vrf_1: Cow::Borrowed(&block_vrf_1),
                eta_vrf_0: Cow::Borrowed(&eta_vrf_0),
                eta_vrf_1: Cow::Borrowed(&eta_vrf_1),
                leader_vrf_0: Cow::Borrowed(&leader_vrf_0),
                leader_vrf_1: Cow::Borrowed(&leader_vrf_1),
                block_size: 4096,
                block_body_hash: Cow::Borrowed(&block_body_hash),
                pool_opcert: Cow::Borrowed(&pool_opcert),
                unknown_0: 7,
                unknown_1: 120,
                unknown_2: Cow::Borrowed(unknown_2_slice),
                protocol_major_version: 10,
                protocol_minor_version: 2,
                orphaned: idx == 2,
            };

            let legacy_bytes = encode_bincode_legacy_chain_record(&borrowed);
            let encoded = <ChainRecord<'static> as Value>::as_bytes(&borrowed);
            if idx < 2 {
                assert!(!encoded.is_spilled());
            } else {
                assert!(encoded.is_spilled());
            }
            assert_eq!(encoded.as_ref(), legacy_bytes.as_slice());

            let decoded_from_legacy = <ChainRecord<'static> as Value>::from_bytes(&legacy_bytes);
            assert_eq!(decoded_from_legacy, borrowed);

            let fixture = Fixture::new();
            let store = RedbBlockStore::new(&fixture.path()).unwrap();
            let write_tx = store.db.begin_write().unwrap();
            {
                let mut table = write_tx.open_table(CHAIN_TABLE).unwrap();
                table.insert(idx as u128 + 1, &borrowed).unwrap();
            }
            write_tx.commit().unwrap();

            let read_tx = store.db.begin_read().unwrap();
            let table = read_tx.open_table(CHAIN_TABLE).unwrap();
            let guard = table.get(idx as u128 + 1).unwrap().unwrap();
            assert_eq!(guard.value(), borrowed);
        }

        let slots = SlotsRecord {
            epoch: 512,
            pool_id: vec![0xaa; 28],
            slot_qty: 42,
            slots: "[100,200,300]".to_string(),
            hash: vec![0xbb; 32],
        };
        let legacy_slots_bytes = encode_bincode_legacy_slots_record(&slots);
        let encoded_slots = <SlotsRecord as Value>::as_bytes(&slots);
        assert_eq!(encoded_slots, legacy_slots_bytes);
        assert_eq!(<SlotsRecord as Value>::from_bytes(&legacy_slots_bytes), slots);
    }

    #[test]
    fn v1_large_store_bounds_hash_lookup_decodes_to_at_most_one() {
        const BLOCKS: u64 = 100_000;
        let fixture = Fixture::new();
        let store = RedbBlockStore::new(&fixture.path()).unwrap();
        let target_hash = Hasher::<256>::hash(&BLOCKS.to_be_bytes()).to_vec();
        let target_hex = hex::encode(&target_hash);
        {
            let write_tx = store.db.begin_write().unwrap();
            {
                let mut chain_table = write_tx.open_table(CHAIN_TABLE).unwrap();
                let mut slot_index = write_tx.open_multimap_table(CHAIN_TABLE_SLOT_INDEX).unwrap();
                let mut hash_index = write_tx.open_multimap_table(CHAIN_TABLE_HASH_INDEX).unwrap();
                for number in 1..=BLOCKS {
                    let hash = Hasher::<256>::hash(&number.to_be_bytes()).to_vec();
                    let key = number as u128;
                    chain_table
                        .insert(key, make_chain_record(number, 20 * number, hash.clone(), false))
                        .unwrap();
                    slot_index.insert(20 * number, key).unwrap();
                    hash_index.insert(hash.as_slice(), key).unwrap();
                }
                write_tx.delete_table(CHAIN_ACTIVE_BLOCK_INDEX).unwrap();
                write_tx
                    .open_table(VERSION_TABLE)
                    .unwrap()
                    .insert("version", 1)
                    .unwrap();
            }
            write_tx.commit().unwrap();
        }
        drop(store);

        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        for query in [target_hex.as_str(), &target_hex[..10], &target_hex[..11]] {
            CHAIN_RECORD_DECODES.with(|c| c.set(0));
            let block = store.redb_find_block_by_hash(query).unwrap().unwrap();
            assert_eq!(block.block_number, BLOCKS);
            assert_eq!(CHAIN_RECORD_DECODES.with(|c| c.get()), 1);
        }

        for missing in ["ff".repeat(32).as_str(), "ffffffffffff"] {
            CHAIN_RECORD_DECODES.with(|c| c.set(0));
            assert!(store.redb_find_block_by_hash(missing).unwrap().is_none());
            assert_eq!(CHAIN_RECORD_DECODES.with(|c| c.get()), 0);
        }
    }

    #[test]
    fn broken_hash_index_fails_closed_with_data_integrity() {
        let genesis = "00".repeat(32);

        // 1. Missing CHAIN_TABLE entry referenced by CHAIN_TABLE_HASH_INDEX.
        let fixture = Fixture::new();
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        store.redb_save_block(&[header(1, 10, 0xab, 0)], &genesis).unwrap();
        let dangling_hash = [0xcd_u8; 32];
        {
            let tx = store.db.begin_write().unwrap();
            tx.open_multimap_table(CHAIN_TABLE_HASH_INDEX)
                .unwrap()
                .insert(dangling_hash.as_slice(), u128::MAX)
                .unwrap();
            tx.commit().unwrap();
        }
        assert!(matches!(
            store.redb_find_block_by_hash(&hex::encode(dangling_hash)),
            Err(Error::DataIntegrity(_))
        ));
        assert!(matches!(
            store.redb_find_block_by_hash("cd"),
            Err(Error::DataIntegrity(_))
        ));
        assert!(matches!(
            store.redb_find_block_by_hash("cdcd"),
            Err(Error::DataIntegrity(_))
        ));

        // 2. Mismatched record hash in CHAIN_TABLE (including when still sharing the queried prefix).
        let fixture = Fixture::new();
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        store.redb_save_block(&[header(1, 10, 0xef, 0)], &genesis).unwrap();
        let original_hex = hex::encode([0xef_u8; 32]);
        {
            let tx = store.db.begin_write().unwrap();
            {
                let mut table = tx.open_table(CHAIN_TABLE).unwrap();
                let (key, mut record) = {
                    let row = table.iter().unwrap().next().unwrap().unwrap();
                    (row.0.value(), row.1.value().into_owned())
                };
                record.hash.to_mut()[31] ^= 0x01; // Still starts with "ef...", but differs from indexed 32-byte hash!
                table.insert(key, &record).unwrap();
            }
            tx.commit().unwrap();
        }
        assert!(matches!(
            store.redb_find_block_by_hash(&original_hex),
            Err(Error::DataIntegrity(_))
        ));
        assert!(matches!(
            store.redb_find_block_by_hash("ef"),
            Err(Error::DataIntegrity(_))
        ));
        assert!(matches!(
            store.redb_find_block_by_hash("efe"),
            Err(Error::DataIntegrity(_))
        ));

        // 3. Multiple distinct hashes in CHAIN_TABLE_HASH_INDEX pointing to the same u128 key.
        let fixture = Fixture::new();
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        store.redb_save_block(&[header(1, 10, 0x12, 0)], &genesis).unwrap();
        {
            let tx = store.db.begin_write().unwrap();
            let key = tx
                .open_table(CHAIN_TABLE)
                .unwrap()
                .iter()
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .0
                .value();
            let mut other_hash = [0x12_u8; 32];
            other_hash[1] = 0x99;
            tx.open_multimap_table(CHAIN_TABLE_HASH_INDEX)
                .unwrap()
                .insert(other_hash.as_slice(), key)
                .unwrap();
            tx.commit().unwrap();
        }
        assert!(matches!(
            store.redb_find_block_by_hash("12"),
            Err(Error::DataIntegrity(_))
        ));
    }

    #[test]
    fn zero_heap_allocations_during_borrowed_chain_record_encoding_and_field_borrows() {
        let block = crate::nodeclient::blockstore::tests::header(1, 20, 0x42, 0x24);
        let prev_eta_v = Hash::from([0x11; 32]);

        let (encoded_len, allocs) = crate::test_alloc::measure_allocations(|| {
            let pool_id = Hasher::<224>::hash(block.node_vkey.as_slice());
            let eta_v = generate_rolling_nonce(prev_eta_v, block.eta_vrf_0.as_slice());
            let record = ChainRecord::from_block(&block, pool_id.as_slice(), eta_v.as_slice());
            let bytes = <ChainRecord<'static> as Value>::as_bytes(&record);
            assert!(!bytes.is_spilled());
            let decoded = <ChainRecord<'static> as Value>::from_bytes(bytes.as_ref());
            assert_eq!(decoded.block_number, 1);
            assert_eq!(decoded.hash.as_ref(), block.hash.as_slice());
            std::hint::black_box(bytes.as_ref().len())
        });
        assert_eq!(encoded_len, 781);
        assert_eq!(allocs, 0, "expected 0 heap allocations, got {allocs}");

        // Verify a header with every inline HeaderBytes<CAP> at full Conway CDDL capacity also fits inline
        // with 0 heap allocations and saves/loads identically through RedbBlockStore::redb_save_block.
        let mut max_inline_block = block.clone();
        max_inline_block.block_vrf_0 = crate::nodeclient::sync::HeaderBytes::from_slice(&[0x51; 64]);
        max_inline_block.block_vrf_1 = crate::nodeclient::sync::HeaderBytes::from_slice(&[0x52; 80]);
        let (max_encoded_len, max_allocs) = crate::test_alloc::measure_allocations(|| {
            encode_header_chain_record_for_test(&max_inline_block, prev_eta_v).1
        });
        assert_eq!(max_encoded_len, 925);
        assert!(max_encoded_len <= ChainRecordBytes::INLINE_CAP);
        assert_eq!(max_allocs, 0, "expected 0 heap allocations, got {max_allocs}");

        let fixture = Fixture::new();
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        store
            .redb_save_block(std::slice::from_ref(&max_inline_block), &"00".repeat(32))
            .unwrap();
        let saved = store
            .redb_find_block_by_hash(&hex::encode(max_inline_block.hash))
            .unwrap()
            .unwrap();
        assert_eq!(saved.block_number, 1);
        assert_eq!(saved.slot_number, 20);
        assert!(!saved.orphaned);
    }

    #[test]
    fn redb2_file_format_v2_and_schema_v2_upgrade_automatically_to_redb5_v3() {
        use pallas_network::miniprotocols::Point;

        #[derive(Debug)]
        struct RawLegacyChainRecord;
        impl redb2::Value for RawLegacyChainRecord {
            type SelfType<'a> = Vec<u8>;
            type AsBytes<'a>
                = Vec<u8>
            where
                Self: 'a;
            fn fixed_width() -> Option<usize> {
                None
            }
            fn from_bytes<'a>(data: &'a [u8]) -> Self::SelfType<'a>
            where
                Self: 'a,
            {
                data.to_vec()
            }
            fn as_bytes<'a, 'b: 'a>(value: &'a Self::SelfType<'b>) -> Self::AsBytes<'a>
            where
                Self: 'a,
                Self: 'b,
            {
                value.clone()
            }
            fn type_name() -> redb2::TypeName {
                redb2::TypeName::new("ChainRecord")
            }
        }

        #[derive(Debug)]
        struct RawLegacySlotsRecord;
        impl redb2::Value for RawLegacySlotsRecord {
            type SelfType<'a> = Vec<u8>;
            type AsBytes<'a>
                = Vec<u8>
            where
                Self: 'a;
            fn fixed_width() -> Option<usize> {
                None
            }
            fn from_bytes<'a>(data: &'a [u8]) -> Self::SelfType<'a>
            where
                Self: 'a,
            {
                data.to_vec()
            }
            fn as_bytes<'a, 'b: 'a>(value: &'a Self::SelfType<'b>) -> Self::AsBytes<'a>
            where
                Self: 'a,
                Self: 'b,
            {
                value.clone()
            }
            fn type_name() -> redb2::TypeName {
                redb2::TypeName::new("SlotsRecord")
            }
        }

        let v2_version_table: redb2::TableDefinition<&str, u16> = redb2::TableDefinition::new("version");
        let v2_chain_table: redb2::TableDefinition<u128, RawLegacyChainRecord> = redb2::TableDefinition::new("chain");
        let v2_slot_index: redb2::MultimapTableDefinition<u64, u128> =
            redb2::MultimapTableDefinition::new("chain_slot_index");
        let v2_hash_index: redb2::MultimapTableDefinition<&[u8], u128> =
            redb2::MultimapTableDefinition::new("chain_hash_index");
        let v2_active_index: redb2::TableDefinition<u64, (u64, &[u8])> =
            redb2::TableDefinition::new("chain_active_block_index");
        let v2_slots_table: redb2::TableDefinition<u128, RawLegacySlotsRecord> = redb2::TableDefinition::new("slots");
        let v2_slots_index: redb2::TableDefinition<&[u8], u128> =
            redb2::TableDefinition::new("slots_pool_id_epoch_index");

        let genesis = "00".repeat(32);
        let genesis_hash = Hash::from([0u8; 32]);
        let h1 = header(1, 10, 1, 0);
        let h2_orphan = header(2, 20, 2, 1);
        let h2_active = header(2, 25, 12, 1);
        let pool_id = Hasher::<224>::hash(h1.node_vkey.as_slice());
        let eta_v_1 = generate_rolling_nonce(genesis_hash, h1.eta_vrf_0.as_slice());
        let eta_v_2_orphan = generate_rolling_nonce(eta_v_1, h2_orphan.eta_vrf_0.as_slice());
        let eta_v_2_active = generate_rolling_nonce(eta_v_1, h2_active.eta_vrf_0.as_slice());

        let r1 = ChainRecord::from_block(&h1, pool_id.as_slice(), eta_v_1.as_slice());
        let mut r2_orphan = ChainRecord::from_block(&h2_orphan, pool_id.as_slice(), eta_v_2_orphan.as_slice());
        r2_orphan.orphaned = true;
        let r2_active = ChainRecord::from_block(&h2_active, pool_id.as_slice(), eta_v_2_active.as_slice());

        let slots_record = SlotsRecord {
            epoch: 42,
            pool_id: vec![0x01, 0x02],
            slot_qty: 3,
            slots: "[10,20,30]".to_string(),
            hash: vec![0x0a, 0x0b],
        };
        let mut slots_hasher = Hasher::<224>::new();
        slots_hasher.input(&42_u64.to_be_bytes());
        slots_hasher.input(&[0x01, 0x02]);
        let slots_index_key = slots_hasher.finalize();

        for schema_version in [1_u16, 2_u16] {
            let fixture = Fixture::new();
            {
                let legacy_db = redb2::Database::create(fixture.path()).unwrap();
                let write_tx = legacy_db.begin_write().unwrap();
                {
                    let mut chain = write_tx.open_table(v2_chain_table).unwrap();
                    let mut slot_idx = write_tx.open_multimap_table(v2_slot_index).unwrap();
                    let mut hash_idx = write_tx.open_multimap_table(v2_hash_index).unwrap();
                    for (key, rec) in [(1_u128, &r1), (2_u128, &r2_orphan), (3_u128, &r2_active)] {
                        chain.insert(key, encode_bincode_legacy_chain_record(rec)).unwrap();
                        slot_idx.insert(rec.slot_number, key).unwrap();
                        hash_idx.insert(rec.hash.as_ref(), key).unwrap();
                    }
                    if schema_version == 2 {
                        let mut active_idx = write_tx.open_table(v2_active_index).unwrap();
                        active_idx.insert(1, (10, r1.hash.as_ref())).unwrap();
                        active_idx.insert(2, (25, r2_active.hash.as_ref())).unwrap();
                    }
                    let mut slots = write_tx.open_table(v2_slots_table).unwrap();
                    let mut slots_idx = write_tx.open_table(v2_slots_index).unwrap();
                    slots
                        .insert(100_u128, encode_bincode_legacy_slots_record(&slots_record))
                        .unwrap();
                    slots_idx.insert(slots_index_key.as_slice(), 100_u128).unwrap();

                    write_tx
                        .open_table(v2_version_table)
                        .unwrap()
                        .insert("version", schema_version)
                        .unwrap();
                }
                write_tx.commit().unwrap();

                // Exercise a second v2 transaction (matching multi-batch `cncli sync`) before closing.
                let write_tx2 = legacy_db.begin_write().unwrap();
                {
                    write_tx2
                        .open_table(v2_version_table)
                        .unwrap()
                        .insert("version", schema_version)
                        .unwrap();
                }
                write_tx2.commit().unwrap();
            }

            // Confirm redb 5.0.1 rejects the raw v2 file before RedbBlockStore::new upgrades it.
            assert!(matches!(
                Database::open(fixture.path()),
                Err(redb::DatabaseError::UpgradeRequired(2))
            ));

            // Path A: RedbBlockStore::new upgrades v2 -> v3 and migrates schema to version 3.
            let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
            {
                let read_tx = store.db.begin_read().unwrap();
                assert_eq!(
                    read_tx
                        .open_table(VERSION_TABLE)
                        .unwrap()
                        .get("version")
                        .unwrap()
                        .unwrap()
                        .value(),
                    RedbBlockStore::DB_VERSION
                );
            }
            assert_eq!(
                active_index_entries(&store),
                vec![(1, 10, vec![1; 32]), (2, 25, vec![12; 32])]
            );
            assert_eq!(active_index_entries(&store), active_chain_table_entries(&store));
            assert_eq!(
                store.redb_load_intersect_blocks().unwrap(),
                vec![(25, vec![12; 32]), (10, vec![1; 32])]
            );
            assert!(
                store
                    .redb_find_block_by_hash(&hex::encode([2; 32]))
                    .unwrap()
                    .unwrap()
                    .orphaned
            );
            assert_eq!(store.redb_get_current_slots(42, "0102").unwrap(), (3, "0a0b".into()));
            assert_eq!(
                store.redb_get_previous_slots(42, "0102").unwrap(),
                Some("[10,20,30]".into())
            );

            // Verify writes and rollbacks continue working on the upgraded redb 5 database.
            store.redb_save_block(&[header(3, 35, 13, 12)], &genesis).unwrap();
            assert_eq!(
                active_index_entries(&store),
                vec![(1, 10, vec![1; 32]), (2, 25, vec![12; 32]), (3, 35, vec![13; 32])]
            );
            store.redb_rollback_to(&Point::Specific(25, vec![12; 32])).unwrap();
            assert_eq!(
                active_index_entries(&store),
                vec![(1, 10, vec![1; 32]), (2, 25, vec![12; 32])]
            );
        }
    }

    #[test]
    fn v2_to_v3_migration_rolls_back_atomically_on_write_failure() {
        #[derive(Debug)]
        struct RawLegacyChainRecord;
        impl redb2::Value for RawLegacyChainRecord {
            type SelfType<'a> = Vec<u8>;
            type AsBytes<'a>
                = Vec<u8>
            where
                Self: 'a;
            fn fixed_width() -> Option<usize> {
                None
            }
            fn from_bytes<'a>(data: &'a [u8]) -> Self::SelfType<'a>
            where
                Self: 'a,
            {
                data.to_vec()
            }
            fn as_bytes<'a, 'b: 'a>(value: &'a Self::SelfType<'b>) -> Self::AsBytes<'a>
            where
                Self: 'a,
                Self: 'b,
            {
                value.clone()
            }
            fn type_name() -> redb2::TypeName {
                redb2::TypeName::new("ChainRecord")
            }
        }

        let fixture = Fixture::new();
        // Build a v3-file-format database at schema version 2 with legacy slice-tuple index + CHAIN_TABLE.
        {
            let mut legacy_db = redb2::Database::create(fixture.path()).unwrap();
            let write_tx = legacy_db.begin_write().unwrap();
            {
                let v2_version: redb2::TableDefinition<&str, u16> = redb2::TableDefinition::new("version");
                let v2_chain: redb2::TableDefinition<u128, RawLegacyChainRecord> = redb2::TableDefinition::new("chain");
                let v2_active: redb2::TableDefinition<u64, (u64, &[u8])> =
                    redb2::TableDefinition::new("chain_active_block_index");
                let h1 = header(1, 10, 1, 0);
                let rec = ChainRecord::from_block(&h1, &[0u8; 28], &[0u8; 32]);
                write_tx
                    .open_table(v2_chain)
                    .unwrap()
                    .insert(1, encode_bincode_legacy_chain_record(&rec))
                    .unwrap();
                write_tx
                    .open_table(v2_active)
                    .unwrap()
                    .insert(1, (10, &[1u8; 32][..]))
                    .unwrap();
                write_tx.open_table(v2_version).unwrap().insert("version", 2).unwrap();
            }
            write_tx.commit().unwrap();
            assert!(legacy_db.upgrade().unwrap());
        }

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(fixture.path())
            .unwrap();
        let armed = Arc::new(AtomicBool::new(false));
        let failing_db = Builder::new()
            .create_with_backend(FailingBackend {
                inner: FileBackend::new(file),
                armed: Arc::clone(&armed),
            })
            .unwrap();
        armed.store(true, Ordering::SeqCst);
        assert!(RedbBlockStore::migrate(&failing_db).is_err());
        drop(failing_db);

        // Version remains 2 and legacy table remains untouched (still triggers TypeMismatch on new definition).
        {
            let raw_db = Database::open(fixture.path()).unwrap();
            let read_tx = raw_db.begin_read().unwrap();
            assert_eq!(
                read_tx
                    .open_table(VERSION_TABLE)
                    .unwrap()
                    .get("version")
                    .unwrap()
                    .unwrap()
                    .value(),
                2
            );
            assert!(matches!(
                read_tx.open_table(CHAIN_ACTIVE_BLOCK_INDEX),
                Err(redb::TableError::TableTypeMismatch(_))
            ));
        }

        // Subsequent open migrates cleanly to version 3 by dropping legacy index and backfilling from CHAIN_TABLE.
        let store = RedbBlockStore::new(&fixture.path()).unwrap();
        assert_eq!(active_index_entries(&store), vec![(1, 10, vec![1; 32])]);
    }

    #[test]
    fn redb_save_block_supports_block_zero_and_enforces_invariants() {
        use pallas_network::miniprotocols::Point;

        let fixture = Fixture::new();
        let mut store = RedbBlockStore::new(&fixture.path()).unwrap();
        let genesis = "22".repeat(32);
        let genesis_hash = Hash::from([0x22; 32]);

        let mut block_zero = blockstore::tests::header(0, 0, 1, 0);
        assert!(matches!(
            store.redb_save_block(&[block_zero.clone()], &genesis),
            Err(Error::DataIntegrity(msg)) if msg == "Block 0 must have an empty prev_hash"
        ));

        block_zero.prev_hash = crate::nodeclient::sync::HeaderBytes::new();
        let block_one = blockstore::tests::header(1, 20, 2, 1);
        store
            .redb_save_block(&[block_zero.clone(), block_one], &genesis)
            .unwrap();
        let eta0 = generate_rolling_nonce(genesis_hash, &block_zero.eta_vrf_0);
        assert_eq!(store.redb_get_eta_v_before_slot(1).unwrap(), eta0);
        assert_eq!(store.redb_get_prev_hash_before_slot(1).unwrap(), None);
        assert_eq!(
            store.redb_get_prev_hash_before_slot(21).unwrap(),
            Some(Hash::from([1; 32]))
        );
        assert_eq!(
            active_index_entries(&store),
            vec![(0, 0, vec![1; 32]), (1, 20, vec![2; 32])]
        );

        // Missing predecessor for block_number > 0 fails on non-empty active chain.
        assert!(matches!(
            store.redb_save_block(&[blockstore::tests::header(3, 60, 4, 3)], &genesis),
            Err(Error::DataIntegrity(msg)) if msg == "Active predecessor block is missing"
        ));

        // Rollback to block 0 orphans block 1 and keeps block 0 active.
        store.redb_rollback_to(&Point::Specific(0, vec![1; 32])).unwrap();
        assert_eq!(store.redb_load_blocks().unwrap(), vec![(0, vec![1; 32])]);
        assert_eq!(active_index_entries(&store), vec![(0, 0, vec![1; 32])]);

        // Saving a replacement block 0 orphans the existing active block 0 and updates active index.
        let replacement_zero = blockstore::tests::genesis_header(10, 9);
        store
            .redb_save_block(std::slice::from_ref(&replacement_zero), &genesis)
            .unwrap();
        assert_eq!(store.redb_load_blocks().unwrap(), vec![(10, vec![9; 32])]);
        assert_eq!(active_index_entries(&store), vec![(0, 10, vec![9; 32])]);
        assert!(
            store
                .redb_find_block_by_hash(&hex::encode([1; 32]))
                .unwrap()
                .unwrap()
                .orphaned
        );
        assert_eq!(
            store.redb_get_eta_v_before_slot(11).unwrap(),
            generate_rolling_nonce(genesis_hash, &replacement_zero.eta_vrf_0)
        );
    }
}
