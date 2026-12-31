use crate::nodeclient::blockstore;
use crate::nodeclient::blockstore::{Block, BlockStore};
use crate::nodeclient::sync::BlockHeader;
use pallas_crypto::hash::{Hash, Hasher};
use pallas_crypto::nonce::generate_rolling_nonce;
use pallas_network::miniprotocols::Point;
use rusqlite::{named_params, Connection, OptionalExtension};
use std::path::Path;
use std::str::FromStr;
use thiserror::Error;
use tracing::{debug, info};

#[derive(Error, Debug)]
pub enum Error {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("FromHex error: {0}")]
    FromHex(#[from] hex::FromHexError),

    #[error("Data integrity error: {0}")]
    DataIntegrity(String),

    #[error("Unsupported schema version {found}; supported version is {supported}")]
    UnsupportedSchemaVersion { found: i64, supported: i64 },
}

pub struct SqLiteBlockStore {
    pub db: Connection,
}

impl SqLiteBlockStore {
    const DB_VERSION: i64 = 7;
    const TIP_INTERSECT_BLOCK_SQL: &'static str =
        "SELECT block_number, slot_number, hash FROM chain WHERE orphaned = 0 ORDER BY block_number DESC LIMIT 1";
    const ANCESTOR_INTERSECT_BLOCKS_SQL: &'static str = "\
        SELECT block_number, slot_number, hash \
        FROM chain \
        WHERE orphaned = 0 \
          AND block_number IN (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19) \
        ORDER BY block_number DESC";
    const EMPTY_HASH_PREFIX_SQL: &'static str = "\
        SELECT block_number, slot_number, hash, prev_hash, pool_id, leader_vrf_0, orphaned \
        FROM chain INDEXED BY idx_chain_orphaned_slot_number \
        ORDER BY orphaned ASC, slot_number ASC, id ASC \
        LIMIT 1";
    const EXACT_HASH_SQL: &'static str = "\
        SELECT block_number, slot_number, hash, prev_hash, pool_id, leader_vrf_0, orphaned \
        FROM chain INDEXED BY idx_chain_hash \
        WHERE hash = ?1 \
        ORDER BY orphaned ASC, id ASC \
        LIMIT 1";
    const RANGE_HASH_SQL: &'static str = "\
        SELECT block_number, slot_number, hash, prev_hash, pool_id, leader_vrf_0, orphaned \
        FROM chain INDEXED BY idx_chain_hash \
        WHERE hash >= ?1 AND hash < ?2 \
        ORDER BY orphaned ASC, id ASC \
        LIMIT 1";
    const WILDCARD_HASH_SQL: &'static str = "\
        SELECT block_number, slot_number, hash, prev_hash, pool_id, leader_vrf_0, orphaned \
        FROM chain \
        WHERE hash LIKE ?1 \
        ORDER BY orphaned ASC, id ASC \
        LIMIT 1";

    pub fn new(db_path: &Path) -> Result<SqLiteBlockStore, Error> {
        debug!("Opening database");
        let mut db = Connection::open(db_path)?;
        db.execute_batch("PRAGMA journal_mode=WAL")?;

        let tx = db.transaction()?;
        {
            debug!("Intialize database.");
            let version_table_exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'db_version')",
                [],
                |row| row.get(0),
            )?;
            let has_data_tables: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name IN ('chain', 'slots'))",
                [],
                |row| row.get(0),
            )?;
            let stored_version = if version_table_exists {
                let mut stmt = tx.prepare("SELECT version FROM db_version")?;
                let mut rows = stmt.query([])?;
                let version = match rows.next()? {
                    None => None,
                    Some(row) => Some(
                        row.get::<_, i64>(0)
                            .map_err(|_| Error::DataIntegrity("Invalid schema version value".into()))?,
                    ),
                };
                if rows.next()?.is_some() {
                    return Err(Error::DataIntegrity("Multiple schema version rows".into()));
                }
                version
            } else {
                None
            };
            let version = match stored_version {
                None if has_data_tables => {
                    return Err(Error::DataIntegrity(
                        "Existing data tables without schema version".into(),
                    ));
                }
                None => 0,
                Some(version) if version < 0 => {
                    return Err(Error::DataIntegrity("Negative schema version".into()));
                }
                Some(version) if version > Self::DB_VERSION => {
                    return Err(Error::UnsupportedSchemaVersion {
                        found: version,
                        supported: Self::DB_VERSION,
                    });
                }
                Some(version) => version,
            };
            if !version_table_exists {
                tx.execute("CREATE TABLE db_version (version INTEGER PRIMARY KEY)", [])?;
            }

            // Upgrade their database to version 1
            if version < 1 {
                info!(" Create database at version 1...");
                tx.execute(
                    "CREATE TABLE IF NOT EXISTS chain (\
                    id INTEGER PRIMARY KEY AUTOINCREMENT, \
                    block_number INTEGER NOT NULL, \
                    slot_number INTEGER NOT NULL, \
                    hash TEXT NOT NULL, \
                    prev_hash TEXT NOT NULL, \
                    eta_v TEXT NOT NULL, \
                    node_vkey TEXT NOT NULL, \
                    node_vrf_vkey TEXT NOT NULL, \
                    eta_vrf_0 TEXT NOT NULL, \
                    eta_vrf_1 TEXT NOT NULL, \
                    leader_vrf_0 TEXT NOT NULL, \
                    leader_vrf_1 TEXT NOT NULL, \
                    block_size INTEGER NOT NULL, \
                    block_body_hash TEXT NOT NULL, \
                    pool_opcert TEXT NOT NULL, \
                    unknown_0 INTEGER NOT NULL, \
                    unknown_1 INTEGER NOT NULL, \
                    unknown_2 TEXT NOT NULL, \
                    protocol_major_version INTEGER NOT NULL, \
                    protocol_minor_version INTEGER NOT NULL, \
                    orphaned INTEGER NOT NULL DEFAULT 0 \
                    )",
                    [],
                )?;
                tx.execute("CREATE INDEX IF NOT EXISTS idx_chain_hash ON chain(hash)", [])?;
            }

            // Upgrade their database to version 2
            if version < 2 {
                info!("Upgrade database to version 2...");
                tx.execute(
                    "CREATE TABLE IF NOT EXISTS slots (\
                    id INTEGER PRIMARY KEY AUTOINCREMENT, \
                    epoch INTEGER NOT NULL, \
                    pool_id TEXT NOT NULL, \
                    slot_qty INTEGER NOT NULL, \
                    slots TEXT NOT NULL, \
                    hash TEXT NOT NULL,
                    UNIQUE(epoch,pool_id)
                )",
                    [],
                )?;
            }

            if version < 3 {
                info!("Upgrade database to version 3...");
                tx.execute("ALTER TABLE chain ADD COLUMN pool_id TEXT NOT NULL DEFAULT ''", [])?;

                let count: i64 = tx.query_row("SELECT COUNT(DISTINCT node_vkey) from chain", [], |row| row.get(0))?;

                if count > 0 {
                    tx.execute("CREATE INDEX IF NOT EXISTS idx_chain_node_vkey ON chain(node_vkey)", [])?;
                    let mut stmt = tx.prepare("SELECT DISTINCT node_vkey FROM chain")?;
                    let vkeys = stmt.query_map([], |row| row.get::<_, String>(0))?;

                    info!("{} pool id records to process. Please be patient...", &count);
                    for (i, node_vkey) in vkeys.into_iter().enumerate() {
                        let vkey = node_vkey?;
                        let node_vkey_bytes = hex::decode(&vkey)?;
                        let pool_id = hex::encode(Hasher::<224>::hash(&node_vkey_bytes));

                        tx.execute(
                            "UPDATE chain SET pool_id=:pool_id WHERE node_vkey=:node_vkey",
                            named_params! {
                                ":pool_id": pool_id,
                                ":node_vkey": vkey
                            },
                        )?;

                        if i % 25 == 0 {
                            info!("Updated record {} of {}...", i, count);
                        }
                    }
                    info!("Updated record {} of {}...done!", count, count);
                }
            }

            if version < 4 {
                info!("Upgrade database to version 4...");
                tx.execute("ALTER TABLE chain ADD COLUMN block_vrf_0 TEXT NOT NULL DEFAULT ''", [])?;
                tx.execute("ALTER TABLE chain ADD COLUMN block_vrf_1 TEXT NOT NULL DEFAULT ''", [])?;
            }

            if version < 5 {
                info!(
                    "Upgrade database to version 5 (active-chain indexes; large databases may take several minutes)..."
                );
                tx.execute(
                    "CREATE INDEX IF NOT EXISTS idx_chain_orphaned_slot_number ON chain(orphaned, slot_number)",
                    [],
                )?;
            }

            if version < 6 {
                info!(
                    "Upgrade database to version 6 (active-chain covering intersect index; large databases may take several minutes)..."
                );
                tx.execute(
                    "CREATE INDEX IF NOT EXISTS idx_chain_active_intersect ON chain(orphaned, block_number, slot_number, hash)",
                    [],
                )?;
                info!("Upgrade database to version 6 complete.");
            }

            if version < 7 {
                info!("Upgrade database to version 7 (dropping redundant chain indexes)...");
                tx.execute("DROP INDEX IF EXISTS idx_chain_slot_number", [])?;
                tx.execute("DROP INDEX IF EXISTS idx_chain_orphaned", [])?;
                tx.execute("DROP INDEX IF EXISTS idx_chain_block_number", [])?;
                tx.execute("DROP INDEX IF EXISTS idx_chain_node_vkey", [])?;
                tx.execute("DROP INDEX IF EXISTS idx_chain_pool_id", [])?;
                tx.execute("DROP INDEX IF EXISTS idx_chain_orphaned_block_number", [])?;
                tx.execute("DROP INDEX IF EXISTS idx_chain_orphaned_slot_number_681", [])?;
                tx.execute("DROP INDEX IF EXISTS idx_chain_orphaned_block_number_681", [])?;
                info!("Upgrade database to version 7 complete.");
            }

            // Write metadata only after initialization or an upgrade succeeds.
            if stored_version.is_none() {
                tx.execute("INSERT INTO db_version (version) VALUES (?1)", [Self::DB_VERSION])?;
            } else if version < Self::DB_VERSION {
                tx.execute("UPDATE db_version SET version=?1", [Self::DB_VERSION])?;
            }
        }
        tx.commit()?;

        Ok(SqLiteBlockStore { db })
    }

    fn decode_hash(value: &str, context: &str) -> Result<Hash<32>, Error> {
        let bytes = hex::decode(value)?;
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| Error::DataIntegrity(format!("{context} must contain exactly 32 bytes")))?;
        Ok(Hash::from(bytes))
    }

    fn sql_save_block(&mut self, pending_blocks: &[BlockHeader], shelley_genesis_hash: &str) -> Result<(), Error> {
        let Some(first) = pending_blocks.first() else {
            return Ok(());
        };
        let predecessor_number = first.block_number.checked_sub(1);
        if predecessor_number.is_none() && !first.prev_hash.is_empty() {
            return Err(Error::DataIntegrity("Block 0 must have an empty prev_hash".into()));
        }
        let genesis = Self::decode_hash(shelley_genesis_hash, "Shelley genesis hash")?;
        for pair in pending_blocks.windows(2) {
            if pair[0].block_number.checked_add(1) != Some(pair[1].block_number)
                || pair[0].slot_number >= pair[1].slot_number
                || pair[0].hash.as_slice() != pair[1].prev_hash.as_slice()
            {
                return Err(Error::DataIntegrity("Non-contiguous pending block batch".into()));
            }
        }
        let tx = self.db.transaction()?;
        let mut prev_eta_v = match predecessor_number {
            None => genesis,
            Some(predecessor_number) => {
                let mut stmt =
                    tx.prepare("SELECT hash, eta_v, slot_number FROM chain WHERE block_number = ?1 AND orphaned = 0")?;
                let mut rows = stmt.query([predecessor_number])?;
                match rows.next()? {
                    Some(row) => {
                        let hash: String = row.get(0)?;
                        let nonce: String = row.get(1)?;
                        let slot: u64 = row.get(2)?;
                        if rows.next()?.is_some() {
                            return Err(Error::DataIntegrity("Multiple active predecessor blocks".into()));
                        }
                        if Self::decode_hash(&hash, "Predecessor hash")?.as_slice() != first.prev_hash.as_slice()
                            || slot >= first.slot_number
                        {
                            return Err(Error::DataIntegrity(
                                "Pending batch does not extend its active predecessor".into(),
                            ));
                        }
                        Self::decode_hash(&nonce, "Predecessor nonce")?
                    }
                    None => {
                        let has_active: bool =
                            tx.query_row("SELECT EXISTS(SELECT 1 FROM chain WHERE orphaned = 0)", [], |row| {
                                row.get(0)
                            })?;
                        if has_active {
                            return Err(Error::DataIntegrity(
                                "Missing predecessor in nonempty active chain".into(),
                            ));
                        }
                        genesis
                    }
                }
            }
        };
        {
            // scope for db transaction
            tx.execute(
                "UPDATE chain SET orphaned = 1 WHERE block_number >= ?1 AND orphaned = 0",
                [first.block_number],
            )?;
            let mut insert_stmt = tx.prepare(
                "INSERT INTO chain (\
            block_number, \
            slot_number, \
            hash, \
            prev_hash, \
            pool_id, \
            eta_v, \
            node_vkey, \
            node_vrf_vkey, \
            block_vrf_0, \
            block_vrf_1, \
            eta_vrf_0, \
            eta_vrf_1, \
            leader_vrf_0, \
            leader_vrf_1, \
            block_size, \
            block_body_hash, \
            pool_opcert, \
            unknown_0, \
            unknown_1, \
            unknown_2, \
            protocol_major_version, \
            protocol_minor_version) \
            VALUES (\
            :block_number, \
            :slot_number, \
            :hash, \
            :prev_hash, \
            :pool_id, \
            :eta_v, \
            :node_vkey, \
            :node_vrf_vkey, \
            :block_vrf_0, \
            :block_vrf_1, \
            :eta_vrf_0, \
            :eta_vrf_1, \
            :leader_vrf_0, \
            :leader_vrf_1, \
            :block_size, \
            :block_body_hash, \
            :pool_opcert, \
            :unknown_0, \
            :unknown_1, \
            :unknown_2, \
            :protocol_major_version, \
            :protocol_minor_version)",
            )?;

            for block in pending_blocks {
                // calculate rolling nonce (eta_v)
                let eta_v = generate_rolling_nonce(prev_eta_v, block.eta_vrf_0.as_slice());

                // blake2b 224 of node_vkey is the pool_id
                let pool_id = Hasher::<224>::hash(block.node_vkey.as_slice());

                insert_stmt.execute(named_params! {
                    ":block_number" : block.block_number,
                    ":slot_number": block.slot_number,
                    ":hash" : hex::encode(block.hash.as_slice()),
                    ":prev_hash" : hex::encode(block.prev_hash.as_slice()),
                    ":pool_id" : hex::encode(pool_id),
                    ":eta_v" : hex::encode(eta_v),
                    ":node_vkey" : hex::encode(block.node_vkey.as_slice()),
                    ":node_vrf_vkey" : hex::encode(block.node_vrf_vkey.as_slice()),
                    ":block_vrf_0": hex::encode(block.block_vrf_0.as_slice()),
                    ":block_vrf_1": hex::encode(block.block_vrf_1.as_slice()),
                    ":eta_vrf_0" : hex::encode(block.eta_vrf_0.as_slice()),
                    ":eta_vrf_1" : hex::encode(block.eta_vrf_1.as_slice()),
                    ":leader_vrf_0" : hex::encode(block.leader_vrf_0.as_slice()),
                    ":leader_vrf_1" : hex::encode(block.leader_vrf_1.as_slice()),
                    ":block_size" : block.block_size,
                    ":block_body_hash" : hex::encode(block.block_body_hash.as_slice()),
                    ":pool_opcert" : hex::encode(block.pool_opcert.as_slice()),
                    ":unknown_0" : block.unknown_0,
                    ":unknown_1" : block.unknown_1,
                    ":unknown_2" : hex::encode(block.unknown_2.as_slice()),
                    ":protocol_major_version" : block.protocol_major_version,
                    ":protocol_minor_version" : block.protocol_minor_version,
                })?;

                prev_eta_v = eta_v;
            }
        }

        tx.commit()?;
        Ok(())
    }

    fn sql_rollback_to(&mut self, point: &Point) -> Result<(), Error> {
        let tx = self.db.transaction()?;
        match point {
            Point::Origin => {
                tx.execute("UPDATE chain SET orphaned = 1 WHERE orphaned = 0", [])?;
            }
            Point::Specific(slot, hash) => {
                let block_number: u64 = tx
                    .query_row(
                        "SELECT block_number FROM chain WHERE orphaned = 0 AND slot_number = ?1 AND hash = ?2 AND prev_hash IS NOT NULL",
                        rusqlite::params![slot, hex::encode(hash)],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| Error::DataIntegrity("Rollback point not found in active chain".into()))?;
                tx.execute(
                    "UPDATE chain SET orphaned = 1 WHERE orphaned = 0 AND block_number > ?1",
                    [block_number],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn sql_load_blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>, Error> {
        let db = &self.db;
        let mut stmt = db
            .prepare("SELECT slot_number, hash FROM chain WHERE orphaned = 0 ORDER BY slot_number DESC LIMIT 262145")?;
        let blocks = stmt.query_map([], |row| Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?)))?;
        blocks
            .map(|item| {
                let (slot, hash) = item?;
                Ok((slot, hex::decode(hash)?))
            })
            .collect()
    }

    fn sql_load_intersect_blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>, Error> {
        let tip: Option<(u64, u64, String)> = self
            .db
            .prepare_cached(Self::TIP_INTERSECT_BLOCK_SQL)?
            .query_row([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()?;
        let Some((tip_block_number, tip_slot_number, tip_hash_hex)) = tip else {
            return Ok(Vec::new());
        };

        let mut blocks = Vec::with_capacity(blockstore::INTERSECT_BLOCK_OFFSETS.len());
        blocks.push((tip_slot_number, hex::decode(tip_hash_hex)?));
        if tip_block_number == 0 {
            return Ok(blocks);
        }

        let mut targets = [-1_i64; 19];
        for (slot, &offset) in targets.iter_mut().zip(&blockstore::INTERSECT_BLOCK_OFFSETS[1..]) {
            if let Some(target) = tip_block_number.checked_sub(offset) {
                *slot = i64::try_from(target).map_err(|_| Error::DataIntegrity("Block number exceeds i64".into()))?;
            }
        }

        let mut stmt = self.db.prepare_cached(Self::ANCESTOR_INTERSECT_BLOCKS_SQL)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(targets))?;
        let mut prev_block_number = tip_block_number;
        let mut prev_slot_number = tip_slot_number;
        while let Some(row) = rows.next()? {
            let block_number: u64 = row.get(0)?;
            let slot_number: u64 = row.get(1)?;
            let hash_hex: String = row.get(2)?;
            if block_number >= prev_block_number {
                return Err(Error::DataIntegrity(
                    "Multiple active blocks at one block number".into(),
                ));
            }
            if slot_number >= prev_slot_number {
                return Err(Error::DataIntegrity(
                    "Active block slot order does not match block numbers".into(),
                ));
            }
            prev_block_number = block_number;
            prev_slot_number = slot_number;
            blocks.push((slot_number, hex::decode(hash_hex)?));
        }
        Ok(blocks)
    }

    fn row_to_block(row: &rusqlite::Row<'_>) -> rusqlite::Result<Block> {
        Ok(Block {
            block_number: row.get(0)?,
            slot_number: row.get(1)?,
            hash: row.get(2)?,
            prev_hash: row.get(3)?,
            pool_id: row.get(4)?,
            leader_vrf: row.get(5)?,
            orphaned: row.get(6)?,
        })
    }

    fn ascii_hex_prefix_upper_bound(lower: &str) -> String {
        let mut bytes = lower.as_bytes().to_vec();
        let last = bytes.last_mut().expect("non-empty ASCII hex prefix");
        *last += 1;
        String::from_utf8(bytes).expect("incremented ASCII hex byte remains valid UTF-8")
    }

    fn sql_find_block_by_hash(&mut self, hash_start: &str) -> Result<Option<Block>, Error> {
        if hash_start.is_empty() || hash_start.bytes().all(|b| b == b'%') {
            return Ok(self
                .db
                .prepare_cached(Self::EMPTY_HASH_PREFIX_SQL)?
                .query_row([], Self::row_to_block)
                .optional()?);
        }

        if hash_start.bytes().all(|b| b.is_ascii_hexdigit()) {
            if hash_start.len() > 64 {
                return Ok(None);
            }
            let lower = hash_start.to_ascii_lowercase();
            if lower.len() == 64 {
                return Ok(self
                    .db
                    .prepare_cached(Self::EXACT_HASH_SQL)?
                    .query_row([&lower], Self::row_to_block)
                    .optional()?);
            }
            let upper = Self::ascii_hex_prefix_upper_bound(&lower);
            return Ok(self
                .db
                .prepare_cached(Self::RANGE_HASH_SQL)?
                .query_row([&lower, &upper], Self::row_to_block)
                .optional()?);
        }

        if hash_start
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'%' || b == b'_')
            && hash_start.bytes().filter(|&b| b != b'%').count() <= 64
        {
            let like = format!("{hash_start}%");
            return Ok(self
                .db
                .prepare_cached(Self::WILDCARD_HASH_SQL)?
                .query_row([&like], Self::row_to_block)
                .optional()?);
        }

        Ok(None)
    }

    fn sql_get_tip_slot_number(&mut self) -> Result<u64, Error> {
        let db = &self.db;
        let tip_slot_number: u64 = db.query_row(
            "SELECT COALESCE(MAX(slot_number), 0) FROM chain WHERE orphaned = 0",
            [],
            |row| row.get(0),
        )?;
        Ok(tip_slot_number)
    }

    fn sql_get_eta_v_before_slot(&mut self, slot_number: u64) -> Result<Hash<32>, Error> {
        let db = &self.db;
        let eta_v_hex: String = db.query_row(
            "SELECT eta_v FROM chain WHERE orphaned = 0 AND slot_number < ?1 ORDER BY slot_number DESC LIMIT 1",
            [&slot_number],
            |row| row.get(0),
        )?;
        let eta_v: Hash<32> = Hash::from_str(&eta_v_hex)?;
        Ok(eta_v)
    }

    fn sql_get_prev_hash_before_slot(&mut self, slot_number: u64) -> Result<Option<Hash<32>>, Error> {
        let db = &self.db;
        let (block_number, prev_hash_hex): (u64, String) = db.query_row(
            "SELECT block_number, prev_hash FROM chain WHERE orphaned = 0 AND slot_number < ?1 ORDER BY slot_number DESC LIMIT 1",
            [&slot_number],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if block_number == 0 && prev_hash_hex.is_empty() {
            return Ok(None);
        }
        let prev_hash: Hash<32> = Hash::from_str(&prev_hash_hex)?;
        Ok(Some(prev_hash))
    }

    fn sql_save_slots(
        &mut self,
        epoch: u64,
        pool_id: &str,
        slot_qty: u64,
        slots: &str,
        hash: &str,
    ) -> Result<(), Error> {
        let db = &mut self.db;
        let tx = db.transaction()?;
        {
            let mut stmt = tx.prepare("INSERT INTO slots (epoch, pool_id, slot_qty, slots, hash) VALUES (:epoch, :pool_id, :slot_qty, :slots, :hash) ON CONFLICT (epoch,pool_id) DO UPDATE SET slot_qty=excluded.slot_qty, slots=excluded.slots, hash=excluded.hash")?;
            stmt.execute(named_params! {
                ":epoch" : epoch,
                ":pool_id" : pool_id,
                ":slot_qty" : slot_qty,
                ":slots" : slots,
                ":hash" : hash,
            })?;
        }
        tx.commit()?;
        Ok(())
    }

    fn sql_get_current_slots(&mut self, epoch: u64, pool_id: &str) -> Result<(u64, String), Error> {
        let db = &self.db;
        let mut stmt = db.prepare("SELECT slot_qty, hash FROM slots WHERE epoch = :epoch AND pool_id = :pool_id")?;
        Ok(stmt.query_row(
            named_params! {
                ":epoch" : epoch,
                ":pool_id" : pool_id,
            },
            |row| {
                let slot_qty: u64 = row.get(0)?;
                let hash: String = row.get(1)?;
                Ok((slot_qty, hash))
            },
        )?)
    }

    fn sql_get_previous_slots(&mut self, epoch: u64, pool_id: &str) -> Result<Option<String>, Error> {
        let db = &self.db;
        let mut stmt = db.prepare("SELECT slots FROM slots WHERE epoch = :epoch AND pool_id = :pool_id")?;
        Ok(stmt
            .query_row(
                named_params! {
                    ":epoch" : epoch,
                    ":pool_id" : pool_id,
                },
                |row| {
                    let slots: String = row.get(0)?;
                    Ok(slots)
                },
            )
            .optional()?)
    }

    #[cfg(test)]
    pub(crate) fn seed_active_chain_for_test(&mut self, blocks: u64) {
        let tx = self.db.transaction().unwrap();
        {
            let mut insert = tx
                .prepare(
                    "INSERT INTO chain (
                     block_number, slot_number, hash, prev_hash, eta_v,
                     node_vkey, node_vrf_vkey, eta_vrf_0, eta_vrf_1, leader_vrf_0, leader_vrf_1,
                     block_size, block_body_hash, pool_opcert, unknown_0, unknown_1, unknown_2,
                     protocol_major_version, protocol_minor_version, pool_id, block_vrf_0, block_vrf_1, orphaned)
                     VALUES (?1, ?2, ?3, ?4, ?5, '', '', '', '', '', '',
                     0, '', '', 0, 0, '', 2, 0, '', '', '', 0)",
                )
                .unwrap();
            let zero_hash = "00".repeat(32);
            for number in 1..=blocks {
                insert
                    .execute(rusqlite::params![
                        number,
                        20 * number,
                        format!("{number:064x}"),
                        format!("{:064x}", number - 1),
                        &zero_hash,
                    ])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
}

impl BlockStore for SqLiteBlockStore {
    fn save_block(
        &mut self,
        pending_blocks: &[BlockHeader],
        shelley_genesis_hash: &str,
    ) -> Result<(), blockstore::Error> {
        Ok(self.sql_save_block(pending_blocks, shelley_genesis_hash)?)
    }

    fn rollback_to(&mut self, point: &Point) -> Result<(), blockstore::Error> {
        Ok(self.sql_rollback_to(point)?)
    }

    fn load_blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>, blockstore::Error> {
        Ok(self.sql_load_blocks()?)
    }

    fn load_intersect_blocks(&mut self) -> Result<Vec<(u64, Vec<u8>)>, blockstore::Error> {
        Ok(self.sql_load_intersect_blocks()?)
    }

    fn find_block_by_hash(&mut self, hash_start: &str) -> Result<Option<Block>, blockstore::Error> {
        Ok(self.sql_find_block_by_hash(hash_start)?)
    }

    fn get_tip_slot_number(&mut self) -> Result<u64, blockstore::Error> {
        Ok(self.sql_get_tip_slot_number()?)
    }

    fn get_eta_v_before_slot(&mut self, slot_number: u64) -> Result<Hash<32>, blockstore::Error> {
        Ok(self.sql_get_eta_v_before_slot(slot_number)?)
    }

    fn get_prev_hash_before_slot(&mut self, slot_number: u64) -> Result<Option<Hash<32>>, blockstore::Error> {
        Ok(self.sql_get_prev_hash_before_slot(slot_number)?)
    }

    fn save_slots(
        &mut self,
        epoch: u64,
        pool_id: &str,
        slot_qty: u64,
        slots: &str,
        hash: &str,
    ) -> Result<(), blockstore::Error> {
        Ok(self.sql_save_slots(epoch, pool_id, slot_qty, slots, hash)?)
    }

    fn get_current_slots(&mut self, epoch: u64, pool_id: &str) -> Result<(u64, String), blockstore::Error> {
        Ok(self.sql_get_current_slots(epoch, pool_id)?)
    }

    fn get_previous_slots(&mut self, epoch: u64, pool_id: &str) -> Result<Option<String>, blockstore::Error> {
        Ok(self.sql_get_previous_slots(epoch, pool_id)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("cncli-sqlite-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn db_path(&self) -> PathBuf {
            self.0.join("chain.db")
        }

        fn v4_store(&self) -> SqLiteBlockStore {
            let store = SqLiteBlockStore::new(&self.db_path()).unwrap();
            store
                .db
                .execute_batch(
                    "CREATE INDEX idx_chain_slot_number ON chain(slot_number);
                     CREATE INDEX idx_chain_orphaned ON chain(orphaned);
                     CREATE INDEX idx_chain_block_number ON chain(block_number);
                     CREATE INDEX idx_chain_node_vkey ON chain(node_vkey);
                     CREATE INDEX idx_chain_pool_id ON chain(pool_id);
                     DROP INDEX IF EXISTS idx_chain_orphaned_slot_number;
                     DROP INDEX IF EXISTS idx_chain_orphaned_block_number;
                     DROP INDEX IF EXISTS idx_chain_active_intersect;
                     UPDATE db_version SET version = 4;",
                )
                .unwrap();
            store
        }

        fn v5_store(&self) -> SqLiteBlockStore {
            let store = SqLiteBlockStore::new(&self.db_path()).unwrap();
            store
                .db
                .execute_batch(
                    "CREATE INDEX idx_chain_slot_number ON chain(slot_number);
                     CREATE INDEX idx_chain_orphaned ON chain(orphaned);
                     CREATE INDEX idx_chain_block_number ON chain(block_number);
                     CREATE INDEX idx_chain_node_vkey ON chain(node_vkey);
                     CREATE INDEX idx_chain_pool_id ON chain(pool_id);
                     CREATE INDEX idx_chain_orphaned_block_number ON chain(orphaned, block_number);
                     DROP INDEX IF EXISTS idx_chain_active_intersect;
                     UPDATE db_version SET version = 5;",
                )
                .unwrap();
            store
        }

        fn v6_store(&self) -> SqLiteBlockStore {
            let store = SqLiteBlockStore::new(&self.db_path()).unwrap();
            store
                .db
                .execute_batch(
                    "CREATE INDEX idx_chain_slot_number ON chain(slot_number);
                     CREATE INDEX idx_chain_orphaned ON chain(orphaned);
                     CREATE INDEX idx_chain_block_number ON chain(block_number);
                     CREATE INDEX idx_chain_node_vkey ON chain(node_vkey);
                     CREATE INDEX idx_chain_pool_id ON chain(pool_id);
                     CREATE INDEX idx_chain_orphaned_block_number ON chain(orphaned, block_number);
                     UPDATE db_version SET version = 6;",
                )
                .unwrap();
            store
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn header(number: u64, slot: u64, hash: u8, parent: u8) -> BlockHeader {
        use crate::nodeclient::sync::HeaderBytes;
        BlockHeader {
            block_number: number,
            slot_number: slot,
            hash: [hash; 32],
            prev_hash: HeaderBytes::from_slice(&[parent; 32]),
            node_vkey: HeaderBytes::from_slice(&[4; 32]),
            node_vrf_vkey: HeaderBytes::from_slice(&[5; 32]),
            block_vrf_0: HeaderBytes::new(),
            block_vrf_1: HeaderBytes::new(),
            eta_vrf_0: HeaderBytes::from_slice(&[hash; 32]),
            eta_vrf_1: HeaderBytes::from_slice(&[6; 80]),
            leader_vrf_0: HeaderBytes::from_slice(&[7; 32]),
            leader_vrf_1: HeaderBytes::from_slice(&[8; 80]),
            block_size: 0,
            block_body_hash: [9; 32],
            pool_opcert: HeaderBytes::new(),
            unknown_0: 0,
            unknown_1: 0,
            unknown_2: HeaderBytes::new(),
            protocol_major_version: 2,
            protocol_minor_version: 0,
        }
    }

    fn chain_state(store: &SqLiteBlockStore) -> Vec<(u64, String, bool)> {
        store
            .db
            .prepare("SELECT block_number, hash, orphaned FROM chain ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn index_columns(db: &Connection, name: &str) -> Vec<String> {
        db.prepare(&format!("PRAGMA index_info({name})"))
            .unwrap()
            .query_map([], |row| row.get(2))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn chain_indexes(db: &Connection) -> Vec<String> {
        db.prepare("SELECT name FROM sqlite_schema WHERE type = 'index' AND tbl_name = 'chain' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn assert_active_chain_indexes(db: &Connection) {
        assert_eq!(
            chain_indexes(db),
            [
                "idx_chain_active_intersect",
                "idx_chain_hash",
                "idx_chain_orphaned_slot_number",
            ]
        );
        assert_eq!(index_columns(db, "idx_chain_hash"), ["hash"]);
        assert_eq!(
            index_columns(db, "idx_chain_orphaned_slot_number"),
            ["orphaned", "slot_number"]
        );
        assert_eq!(
            index_columns(db, "idx_chain_active_intersect"),
            ["orphaned", "block_number", "slot_number", "hash"]
        );
    }

    fn persisted_rows(db: &Connection, table: &str) -> Vec<Vec<rusqlite::types::Value>> {
        let mut stmt = db.prepare(&format!("SELECT * FROM {table} ORDER BY id")).unwrap();
        let columns = stmt.column_count();
        stmt.query_map([], |row| (0..columns).map(|column| row.get(column)).collect())
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn fresh_database_has_active_chain_indexes() {
        let fixture = Fixture::new();
        let store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
        assert_active_chain_indexes(&store.db);
    }

    #[test]
    fn v4_upgrade_preserves_chain_nonces_slots_and_existing_indexes() {
        for existing_indexes in ["", "_681", "upstream"] {
            let fixture = Fixture::new();
            let mut store = fixture.v4_store();
            store
                .sql_save_block(
                    &[header(1, 10, 1, 0), header(2, 20, 2, 1), header(3, 30, 3, 2)],
                    &"00".repeat(32),
                )
                .unwrap();
            store.sql_save_block(&[header(2, 25, 12, 1)], &"00".repeat(32)).unwrap();
            store.sql_save_slots(12, "pool", 2, "[25,30]", "schedule-hash").unwrap();
            let suffix = if existing_indexes == "upstream" { "" } else { "_681" };
            if !existing_indexes.is_empty() {
                store
                    .db
                    .execute_batch(&format!(
                        "CREATE INDEX idx_chain_orphaned_slot_number{suffix} ON chain(orphaned, slot_number);
                         CREATE INDEX idx_chain_orphaned_block_number{suffix} ON chain(orphaned, block_number);"
                    ))
                    .unwrap();
            }
            let state = chain_state(&store);
            let chain = persisted_rows(&store.db, "chain");
            let slots = persisted_rows(&store.db, "slots");
            drop(store);

            for _ in 0..3 {
                let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
                assert_eq!(
                    store
                        .db
                        .query_row::<i64, _, _>("SELECT version FROM db_version", [], |row| row.get(0))
                        .unwrap(),
                    SqLiteBlockStore::DB_VERSION
                );
                assert_active_chain_indexes(&store.db);
                assert!(index_columns(&store.db, "idx_chain_orphaned_slot_number_681").is_empty());
                assert!(index_columns(&store.db, "idx_chain_orphaned_block_number_681").is_empty());
                assert_eq!(chain_state(&store), state);
                assert_eq!(persisted_rows(&store.db, "chain"), chain);
                assert_eq!(persisted_rows(&store.db, "slots"), slots);
                assert_eq!(store.sql_get_tip_slot_number().unwrap(), 25);
                assert_eq!(
                    store.sql_get_previous_slots(12, "pool").unwrap(),
                    Some("[25,30]".into())
                );
                assert_eq!(
                    store.sql_get_current_slots(12, "pool").unwrap(),
                    (2, "schedule-hash".into())
                );
            }
        }
    }

    #[test]
    fn v4_index_failure_rolls_back_and_can_be_retried() {
        let fixture = Fixture::new();
        let mut store = fixture.v4_store();
        store
            .sql_save_block(&[header(1, 10, 1, 0), header(2, 20, 2, 1)], &"00".repeat(32))
            .unwrap();
        store.sql_save_slots(1, "pool", 1, "[10]", "saved-hash").unwrap();
        store
            .db
            .execute_batch("CREATE TABLE idx_chain_orphaned_slot_number (collision)")
            .unwrap();
        let v4_indexes = chain_indexes(&store.db);
        let state = chain_state(&store);
        let chain = persisted_rows(&store.db, "chain");
        let slots = persisted_rows(&store.db, "slots");
        drop(store);

        assert!(matches!(
            SqLiteBlockStore::new(&fixture.db_path()),
            Err(Error::Sqlite(_))
        ));
        let db = Connection::open(fixture.db_path()).unwrap();
        assert_eq!(
            db.query_row::<i64, _, _>("SELECT version FROM db_version", [], |row| row.get(0))
                .unwrap(),
            4
        );
        assert_eq!(chain_indexes(&db), v4_indexes);
        assert!(!db
            .query_row::<bool, _, _>(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'idx_chain_orphaned_slot_number')",
                [],
                |row| row.get(0),
            )
            .unwrap());
        assert_eq!(persisted_rows(&db, "chain"), chain);
        assert_eq!(persisted_rows(&db, "slots"), slots);
        db.execute_batch("DROP TABLE idx_chain_orphaned_slot_number").unwrap();
        drop(db);

        let store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
        assert_active_chain_indexes(&store.db);
        assert_eq!(
            store
                .db
                .query_row::<i64, _, _>("SELECT version FROM db_version", [], |row| row.get(0))
                .unwrap(),
            SqLiteBlockStore::DB_VERSION
        );
        assert_eq!(chain_state(&store), state);
        assert_eq!(persisted_rows(&store.db, "chain"), chain);
        assert_eq!(persisted_rows(&store.db, "slots"), slots);
    }

    fn sqlite_work<T>(
        store: &mut SqLiteBlockStore,
        operation: impl FnOnce(&mut SqLiteBlockStore) -> Result<T, Error>,
    ) -> (T, usize) {
        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&ticks);
        store
            .db
            .progress_handler(
                100,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        let result = operation(store);
        store.db.progress_handler(0, None::<fn() -> bool>).unwrap();
        (result.unwrap(), ticks.load(Ordering::Relaxed) * 100)
    }

    #[test]
    fn active_chain_queries_have_bounded_work_after_v4_upgrade() {
        const BLOCKS: u64 = 100_000;
        const TIP: u64 = 20 * BLOCKS;
        let fixture = Fixture::new();
        let mut store = fixture.v4_store();
        let nonce = |number: u64| Hasher::<256>::hash(&number.to_be_bytes());
        let template = header(1, 20, 1, 0);
        let node_vkey = hex::encode(&template.node_vkey);
        let node_vrf_vkey = hex::encode(&template.node_vrf_vkey);
        let eta_vrf_0 = hex::encode(&template.eta_vrf_0);
        let eta_vrf_1 = hex::encode(&template.eta_vrf_1);
        let leader_vrf_0 = hex::encode(&template.leader_vrf_0);
        let leader_vrf_1 = hex::encode(&template.leader_vrf_1);
        let block_body_hash = hex::encode(template.block_body_hash);
        let pool_id = hex::encode(Hasher::<224>::hash(&template.node_vkey));
        {
            let tx = store.db.transaction().unwrap();
            {
                let mut insert = tx
                    .prepare(
                        "INSERT INTO chain (
                         block_number, slot_number, hash, prev_hash, eta_v,
                         node_vkey, node_vrf_vkey, eta_vrf_0, eta_vrf_1, leader_vrf_0, leader_vrf_1,
                         block_size, block_body_hash, pool_opcert, unknown_0, unknown_1, unknown_2,
                         protocol_major_version, protocol_minor_version, pool_id, block_vrf_0, block_vrf_1, orphaned)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                         0, ?12, '', 0, 0, '', 2, 0, ?13, '', '', ?14)",
                    )
                    .unwrap();
                for number in 1..=BLOCKS + 1 {
                    let orphaned = number > BLOCKS;
                    let slot = if orphaned { 3_000_000 } else { 20 * number };
                    let hash = if orphaned {
                        "ff".repeat(32)
                    } else {
                        format!("{number:064x}")
                    };
                    insert
                        .execute(rusqlite::params![
                            number,
                            slot,
                            hash,
                            format!("{:064x}", number - 1),
                            hex::encode(nonce(number)),
                            node_vkey,
                            node_vrf_vkey,
                            eta_vrf_0,
                            eta_vrf_1,
                            leader_vrf_0,
                            leader_vrf_1,
                            block_body_hash,
                            pool_id,
                            orphaned,
                        ])
                        .unwrap();
                }
            }
            tx.commit().unwrap();
        }
        drop(store);
        let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
        assert_active_chain_indexes(&store.db);
        let sqlite_version: String = store
            .db
            .query_row("SELECT sqlite_version()", [], |row| row.get(0))
            .unwrap();

        let (tip, work) = sqlite_work(&mut store, SqLiteBlockStore::sql_get_tip_slot_number);
        eprintln!("SQLite {sqlite_version}: active tip {work} sampled VM operations");
        assert_eq!(tip, TIP);
        assert!(work < 10_000, "active tip used {work} VM operations");

        let (eta_v, work) = sqlite_work(&mut store, |store| store.sql_get_eta_v_before_slot(TIP));
        eprintln!("nonce boundary: {work} sampled VM operations");
        assert_eq!(eta_v, nonce(BLOCKS - 1));
        assert!(work < 10_000, "nonce boundary used {work} VM operations");

        let (prev_hash, work) = sqlite_work(&mut store, |store| store.sql_get_prev_hash_before_slot(TIP));
        eprintln!("previous-hash boundary: {work} sampled VM operations");
        assert_eq!(
            prev_hash,
            Some(Hash::from_str(&format!("{:064x}", BLOCKS - 2)).unwrap())
        );
        assert!(work < 10_000, "previous-hash boundary used {work} VM operations");

        let active_tip_hash = format!("{BLOCKS:064x}");
        let (found_active, work) = sqlite_work(&mut store, |store| {
            store.sql_find_block_by_hash(&active_tip_hash.to_ascii_uppercase())
        });
        eprintln!("find active full hash: {work} sampled VM operations");
        let found_active = found_active.unwrap();
        assert_eq!(found_active.block_number, BLOCKS);
        assert!(!found_active.orphaned);
        assert!(work < 10_000, "active full-hash lookup used {work} VM operations");

        let orphan_full_hash = "ff".repeat(32);
        let (found_orphan, work) = sqlite_work(&mut store, |store| store.sql_find_block_by_hash(&orphan_full_hash));
        eprintln!("find orphaned full hash: {work} sampled VM operations");
        let found_orphan = found_orphan.unwrap();
        assert_eq!(found_orphan.block_number, BLOCKS + 1);
        assert!(found_orphan.orphaned);
        assert!(work < 10_000, "orphaned full-hash lookup used {work} VM operations");

        for prefix in [&active_tip_hash[..62], &active_tip_hash[..63], "ff", "fff"] {
            let (found_prefix, work) = sqlite_work(&mut store, |store| store.sql_find_block_by_hash(prefix));
            eprintln!("find prefix {prefix:?}: {work} sampled VM operations");
            assert!(found_prefix.is_some(), "expected match for prefix {prefix:?}");
            assert!(work < 10_000, "prefix lookup {prefix:?} used {work} VM operations");
        }

        for missing in ["ee".repeat(32).as_str(), "deadbeef", "e"] {
            let (found_missing, work) = sqlite_work(&mut store, |store| store.sql_find_block_by_hash(missing));
            eprintln!("find missing {missing:?}: {work} sampled VM operations");
            assert!(found_missing.is_none());
            assert!(work < 10_000, "missing lookup {missing:?} used {work} VM operations");
        }

        let (blocks, work) = sqlite_work(&mut store, SqLiteBlockStore::sql_load_blocks);
        eprintln!("ordered active blocks: {work} sampled VM operations");
        assert!(work < 1_000_000, "ordered block loading used {work} VM operations");
        assert_eq!(blocks.len(), BLOCKS as usize);
        for (offset, (slot, hash)) in blocks.iter().enumerate() {
            let number = BLOCKS - offset as u64;
            let mut expected_hash = [0; 32];
            expected_hash[24..].copy_from_slice(&number.to_be_bytes());
            assert_eq!(*slot, 20 * number);
            assert_eq!(hash.as_slice(), expected_hash);
        }

        let genesis = "00".repeat(32);
        let mut extension = header(BLOCKS + 1, TIP + 20, 23, 0);
        extension.hash = hex::decode(format!("{:064x}", BLOCKS + 1)).unwrap().try_into().unwrap();
        extension.prev_hash =
            crate::nodeclient::sync::HeaderBytes::from_slice(&hex::decode(format!("{BLOCKS:064x}")).unwrap());
        let expected_nonce = generate_rolling_nonce(nonce(BLOCKS), &extension.eta_vrf_0);
        let ((), work) = sqlite_work(&mut store, |store| {
            store.sql_save_block(std::slice::from_ref(&extension), &genesis)
        });
        eprintln!("append: {work} sampled VM operations");
        assert!(work < 10_000, "append used {work} VM operations");
        assert_eq!(store.sql_get_tip_slot_number().unwrap(), TIP + 20);
        assert_eq!(store.sql_get_eta_v_before_slot(TIP + 21).unwrap(), expected_nonce);

        let point = Point::Specific(TIP, extension.prev_hash.to_vec());
        let ((), work) = sqlite_work(&mut store, |store| store.sql_rollback_to(&point));
        eprintln!("rollback suffix: {work} sampled VM operations");
        assert!(work < 10_000, "rollback used {work} VM operations");
        assert_eq!(store.sql_get_tip_slot_number().unwrap(), TIP);
        let extension_hash = hex::encode(extension.hash);
        assert!(store.sql_find_block_by_hash(&extension_hash).unwrap().unwrap().orphaned);

        let mut replacement = header(BLOCKS + 1, TIP + 40, 42, 0);
        replacement.prev_hash = extension.prev_hash;
        let replacement_nonce = generate_rolling_nonce(nonce(BLOCKS), &replacement.eta_vrf_0);
        store
            .sql_save_block(std::slice::from_ref(&replacement), &genesis)
            .unwrap();
        assert_eq!(store.sql_get_tip_slot_number().unwrap(), TIP + 40);
        assert!(store.sql_find_block_by_hash(&extension_hash).unwrap().unwrap().orphaned);
        assert!(
            !store
                .sql_find_block_by_hash(&hex::encode(replacement.hash))
                .unwrap()
                .unwrap()
                .orphaned
        );
        assert_eq!(store.sql_get_eta_v_before_slot(TIP + 41).unwrap(), replacement_nonce);
    }

    #[test]
    fn aborted_rollback_preserves_active_chain_and_history() {
        let fixture = Fixture::new();
        let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
        store
            .sql_save_block(
                &[header(1, 10, 1, 0), header(2, 20, 2, 1), header(3, 30, 3, 2)],
                &"00".repeat(32),
            )
            .unwrap();
        let before = chain_state(&store);
        store
            .db
            .execute_batch(
                "CREATE TRIGGER fail_rollback BEFORE UPDATE OF orphaned ON chain WHEN OLD.block_number = 3
             BEGIN SELECT RAISE(ABORT, 'injected rollback failure'); END;",
            )
            .unwrap();
        assert!(matches!(
            store.sql_rollback_to(&Point::Specific(10, vec![1; 32])),
            Err(Error::Sqlite(_))
        ));
        assert_eq!(chain_state(&store), before);
        assert!(matches!(store.sql_rollback_to(&Point::Origin), Err(Error::Sqlite(_))));
        assert_eq!(chain_state(&store), before);
        store.db.execute_batch("DROP TRIGGER fail_rollback").unwrap();
        store.sql_rollback_to(&Point::Specific(10, vec![1; 32])).unwrap();
        assert_eq!(store.sql_get_tip_slot_number().unwrap(), 10);
        assert_eq!(store.sql_load_blocks().unwrap(), vec![(10, vec![1; 32])]);
        assert!(
            store
                .sql_find_block_by_hash(&"03".repeat(32))
                .unwrap()
                .unwrap()
                .orphaned
        );
        assert!(store.sql_find_block_by_hash(&"ff".repeat(32)).unwrap().is_none());
        let after = chain_state(&store);
        assert!(matches!(
            store.sql_rollback_to(&Point::Specific(30, vec![3; 32])),
            Err(Error::DataIntegrity(message)) if message == "Rollback point not found in active chain"
        ));
        assert_eq!(chain_state(&store), after);
        store.sql_rollback_to(&Point::Origin).unwrap();
        assert_eq!(store.sql_get_tip_slot_number().unwrap(), 0);
        assert!(store.sql_load_blocks().unwrap().is_empty());
        assert_eq!(chain_state(&store).len(), 3);
    }

    #[test]
    fn aborted_second_insert_preserves_suffix_and_input_then_retries() {
        let fixture = Fixture::new();
        let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
        let genesis = "00".repeat(32);
        store
            .sql_save_block(&[header(1, 10, 1, 0), header(2, 20, 2, 1)], &genesis)
            .unwrap();
        let before = chain_state(&store);
        store
            .db
            .execute_batch(
                "CREATE TRIGGER fail_second BEFORE INSERT ON chain WHEN NEW.block_number = 3
             BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;",
            )
            .unwrap();
        let pending = vec![header(2, 30, 12, 1), header(3, 40, 13, 12)];
        assert!(matches!(
            store.sql_save_block(&pending, &genesis),
            Err(Error::Sqlite(_))
        ));
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].hash, [12; 32]);
        assert_eq!(pending[1].hash, [13; 32]);
        assert_eq!(chain_state(&store), before);
        store.db.execute_batch("DROP TRIGGER fail_second").unwrap();
        store.sql_save_block(&pending, &genesis).unwrap();
        let state = chain_state(&store);
        assert_eq!(state.len(), 4);
        assert!(state[1].2);
        assert!(!state[2].2 && !state[3].2);
        let expected = pending
            .iter()
            .fold(generate_rolling_nonce(Hash::from([0; 32]), &[1; 32]), |nonce, block| {
                generate_rolling_nonce(nonce, &block.eta_vrf_0)
            });
        assert_eq!(store.sql_get_eta_v_before_slot(41).unwrap(), expected);
    }

    #[test]
    fn invalid_batches_and_predecessors_do_not_mutate() {
        let fixture = Fixture::new();
        let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
        let genesis = "00".repeat(32);
        store.sql_save_block(&[], "not hex").unwrap();
        assert!(store.sql_save_block(&[header(0, 10, 1, 0)], &genesis).is_err());
        assert!(store.sql_save_block(&[header(1, 10, 1, 0)], &"00".repeat(31)).is_err());
        store.sql_save_block(&[header(1, 10, 1, 0)], &genesis).unwrap();
        let before = chain_state(&store);
        for batch in [
            vec![header(3, 30, 3, 1)],
            vec![header(2, 20, 2, 9)],
            vec![header(2, 10, 2, 1)],
            vec![header(2, 20, 2, 1), header(4, 40, 4, 2)],
            vec![header(2, 20, 2, 1), header(3, 19, 3, 2)],
            vec![header(2, 20, 2, 1), header(3, 30, 3, 9)],
            vec![header(u64::MAX, 20, 2, 1), header(1, 30, 3, 2)],
        ] {
            assert!(matches!(
                store.sql_save_block(&batch, &genesis),
                Err(Error::DataIntegrity(_))
            ));
            assert_eq!(chain_state(&store), before);
        }
        store
            .db
            .execute("UPDATE chain SET eta_v = ?1", ["00".repeat(31)])
            .unwrap();
        assert!(matches!(
            store.sql_save_block(&[header(2, 20, 2, 1)], &genesis),
            Err(Error::DataIntegrity(_))
        ));
        assert_eq!(chain_state(&store), before);
        store.db.execute("UPDATE chain SET hash = 'invalid hex'", []).unwrap();
        assert!(matches!(store.sql_load_blocks(), Err(Error::FromHex(_))));
        assert!(matches!(store.sql_load_intersect_blocks(), Err(Error::FromHex(_))));
    }

    #[test]
    fn schema_metadata_fails_closed() {
        for marker in [
            "UPDATE db_version SET version = 8",
            "DROP TABLE db_version",
            "DELETE FROM db_version",
            "INSERT INTO db_version VALUES (3)",
            "UPDATE db_version SET version = -1",
            "DROP TABLE db_version; CREATE TABLE db_version(version); INSERT INTO db_version VALUES ('invalid')",
        ] {
            let fixture = Fixture::new();
            let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
            store.sql_save_block(&[header(1, 10, 1, 0)], &"00".repeat(32)).unwrap();
            store.db.execute_batch(marker).unwrap();
            let before = chain_state(&store);
            let schema: String = store
                .db
                .query_row(
                    "SELECT group_concat(sql, ';') FROM (SELECT sql FROM sqlite_schema ORDER BY name)",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let metadata: Vec<String> = if marker == "DROP TABLE db_version" {
                vec![]
            } else {
                store
                    .db
                    .prepare("SELECT quote(version) FROM db_version ORDER BY version")
                    .unwrap()
                    .query_map([], |row| row.get(0))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap()
            };
            drop(store);
            let result = SqLiteBlockStore::new(&fixture.db_path());
            if marker == "UPDATE db_version SET version = 8" {
                assert!(matches!(
                    result,
                    Err(Error::UnsupportedSchemaVersion { found: 8, supported: 7 })
                ));
            } else {
                assert!(matches!(result, Err(Error::DataIntegrity(_))));
            }
            let db = Connection::open(fixture.db_path()).unwrap();
            let store = SqLiteBlockStore { db };
            assert_eq!(chain_state(&store), before);
            assert_eq!(
                store
                    .db
                    .query_row::<String, _, _>(
                        "SELECT group_concat(sql, ';') FROM (SELECT sql FROM sqlite_schema ORDER BY name)",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap(),
                schema
            );
            if marker != "DROP TABLE db_version" {
                let after: Vec<String> = store
                    .db
                    .prepare("SELECT quote(version) FROM db_version ORDER BY version")
                    .unwrap()
                    .query_map([], |row| row.get(0))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                assert_eq!(after, metadata);
            }
        }
    }

    #[test]
    fn legacy_versions_zero_through_three_migrate_headers_and_slots() {
        for empty_chain in [false, true] {
            for version in 0..=3 {
                let fixture = Fixture::new();
                let db = Connection::open(fixture.db_path()).unwrap();
                db.execute_batch("CREATE TABLE db_version(version INTEGER PRIMARY KEY)")
                    .unwrap();
                db.execute("INSERT INTO db_version VALUES (?1)", [version]).unwrap();
                if version >= 1 {
                    db.execute_batch(
                        "CREATE TABLE chain (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         block_number INTEGER NOT NULL, slot_number INTEGER NOT NULL,
                         hash TEXT NOT NULL, prev_hash TEXT NOT NULL, eta_v TEXT NOT NULL,
                         node_vkey TEXT NOT NULL, node_vrf_vkey TEXT NOT NULL,
                         eta_vrf_0 TEXT NOT NULL, eta_vrf_1 TEXT NOT NULL,
                         leader_vrf_0 TEXT NOT NULL, leader_vrf_1 TEXT NOT NULL,
                         block_size INTEGER NOT NULL, block_body_hash TEXT NOT NULL,
                         pool_opcert TEXT NOT NULL, unknown_0 INTEGER NOT NULL,
                         unknown_1 INTEGER NOT NULL, unknown_2 TEXT NOT NULL,
                         protocol_major_version INTEGER NOT NULL, protocol_minor_version INTEGER NOT NULL,
                         orphaned INTEGER NOT NULL DEFAULT 0);
                         CREATE INDEX idx_chain_slot_number ON chain(slot_number);
                         CREATE INDEX idx_chain_orphaned ON chain(orphaned);
                         CREATE INDEX idx_chain_hash ON chain(hash);
                         CREATE INDEX idx_chain_block_number ON chain(block_number);",
                    )
                    .unwrap();
                    if !empty_chain {
                        db.execute(
                            "INSERT INTO chain (block_number, slot_number, hash, prev_hash, eta_v,
                             node_vkey, node_vrf_vkey, eta_vrf_0, eta_vrf_1, leader_vrf_0, leader_vrf_1,
                             block_size, block_body_hash, pool_opcert, unknown_0, unknown_1, unknown_2,
                             protocol_major_version, protocol_minor_version)
                             VALUES (1, 10, ?1, ?2, ?2, ?3, '', '', '', '', '', 0, '', '', 0, 0, '', 2, 0)",
                            [hex::encode([1; 32]), hex::encode([0; 32]), hex::encode([4; 32])],
                        )
                        .unwrap();
                    }
                }
                if version >= 2 {
                    db.execute_batch(
                        "CREATE TABLE slots (
                         id INTEGER PRIMARY KEY AUTOINCREMENT, epoch INTEGER NOT NULL,
                         pool_id TEXT NOT NULL, slot_qty INTEGER NOT NULL, slots TEXT NOT NULL,
                         hash TEXT NOT NULL, UNIQUE(epoch,pool_id));",
                    )
                    .unwrap();
                    db.execute(
                        "INSERT INTO slots(epoch,pool_id,slot_qty,slots,hash) VALUES (1,'pool',1,'[10]','old')",
                        [],
                    )
                    .unwrap();
                }
                if version >= 3 {
                    db.execute_batch(
                        "CREATE INDEX idx_chain_node_vkey ON chain(node_vkey);
                         ALTER TABLE chain ADD COLUMN pool_id TEXT NOT NULL DEFAULT '';
                         CREATE INDEX idx_chain_pool_id ON chain(pool_id);",
                    )
                    .unwrap();
                    if !empty_chain {
                        db.execute(
                            "UPDATE chain SET pool_id=?1",
                            [hex::encode(Hasher::<224>::hash(&[4; 32]))],
                        )
                        .unwrap();
                    }
                }
                drop(db);
                let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
                assert_eq!(
                    store
                        .db
                        .query_row::<i64, _, _>("SELECT version FROM db_version", [], |row| row.get(0))
                        .unwrap(),
                    SqLiteBlockStore::DB_VERSION
                );
                assert_active_chain_indexes(&store.db);
                if version >= 1 && !empty_chain {
                    assert_eq!(store.sql_load_blocks().unwrap(), vec![(10, vec![1; 32])]);
                    let block = store.sql_find_block_by_hash(&hex::encode([1; 32])).unwrap().unwrap();
                    assert_eq!(block.block_number, 1);
                    assert_eq!(block.pool_id, hex::encode(Hasher::<224>::hash(&[4; 32])));
                    store.sql_save_block(&[header(2, 20, 2, 1)], &"00".repeat(32)).unwrap();
                } else {
                    assert!(store.sql_load_blocks().unwrap().is_empty());
                    store.sql_save_block(&[header(1, 10, 1, 0)], &"00".repeat(32)).unwrap();
                }
                if version >= 2 {
                    assert_eq!(store.sql_get_previous_slots(1, "pool").unwrap(), Some("[10]".into()));
                }
                store.sql_save_slots(1, "pool", 2, "[20,30]", "new").unwrap();
                assert_eq!(store.sql_get_current_slots(1, "pool").unwrap(), (2, "new".into()));
                assert_eq!(store.sql_get_previous_slots(1, "pool").unwrap(), Some("[20,30]".into()));
            }
        }
    }

    #[test]
    fn legacy_versions_zero_through_six_migrate_and_upgrade_failures_roll_back() {
        for version in 0..=6 {
            let fixture = Fixture::new();
            let db = Connection::open(fixture.db_path()).unwrap();
            db.execute_batch("CREATE TABLE db_version(version INTEGER PRIMARY KEY)")
                .unwrap();
            db.execute("INSERT INTO db_version VALUES (?1)", [version]).unwrap();
            if version >= 1 {
                db.execute_batch(
                    "CREATE TABLE chain (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     block_number INTEGER NOT NULL, slot_number INTEGER NOT NULL,
                     hash TEXT NOT NULL, prev_hash TEXT NOT NULL, eta_v TEXT NOT NULL,
                     node_vkey TEXT NOT NULL, node_vrf_vkey TEXT NOT NULL,
                     eta_vrf_0 TEXT NOT NULL, eta_vrf_1 TEXT NOT NULL,
                     leader_vrf_0 TEXT NOT NULL, leader_vrf_1 TEXT NOT NULL,
                     block_size INTEGER NOT NULL, block_body_hash TEXT NOT NULL,
                     pool_opcert TEXT NOT NULL, unknown_0 INTEGER NOT NULL,
                     unknown_1 INTEGER NOT NULL, unknown_2 TEXT NOT NULL,
                     protocol_major_version INTEGER NOT NULL, protocol_minor_version INTEGER NOT NULL,
                     orphaned INTEGER NOT NULL DEFAULT 0);
                     CREATE INDEX idx_chain_slot_number ON chain(slot_number);
                     CREATE INDEX idx_chain_orphaned ON chain(orphaned);
                     CREATE INDEX idx_chain_hash ON chain(hash);
                     CREATE INDEX idx_chain_block_number ON chain(block_number);",
                )
                .unwrap();
                db.execute(
                    "INSERT INTO chain (block_number, slot_number, hash, prev_hash, eta_v,
                     node_vkey, node_vrf_vkey, eta_vrf_0, eta_vrf_1, leader_vrf_0, leader_vrf_1,
                     block_size, block_body_hash, pool_opcert, unknown_0, unknown_1, unknown_2,
                     protocol_major_version, protocol_minor_version, orphaned)
                     VALUES (1, 10, ?1, ?2, ?2, ?3, '', '', '', '', '', 0, '', '', 0, 0, '', 2, 0, 0),
                            (2, 20, ?4, ?1, ?2, ?3, '', '', '', '', '', 0, '', '', 0, 0, '', 2, 0, 1)",
                    [
                        hex::encode([1; 32]),
                        hex::encode([0; 32]),
                        hex::encode([4; 32]),
                        hex::encode([99; 32]),
                    ],
                )
                .unwrap();
            }
            if version >= 2 {
                db.execute_batch(
                    "CREATE TABLE slots (
                     id INTEGER PRIMARY KEY AUTOINCREMENT, epoch INTEGER NOT NULL,
                     pool_id TEXT NOT NULL, slot_qty INTEGER NOT NULL, slots TEXT NOT NULL,
                     hash TEXT NOT NULL, UNIQUE(epoch,pool_id));",
                )
                .unwrap();
                db.execute(
                    "INSERT INTO slots(epoch,pool_id,slot_qty,slots,hash) VALUES (1,'pool',1,'[10]','old')",
                    [],
                )
                .unwrap();
            }
            if version >= 3 {
                db.execute_batch(
                    "CREATE INDEX idx_chain_node_vkey ON chain(node_vkey);
                     ALTER TABLE chain ADD COLUMN pool_id TEXT NOT NULL DEFAULT '';
                     CREATE INDEX idx_chain_pool_id ON chain(pool_id);",
                )
                .unwrap();
                db.execute(
                    "UPDATE chain SET pool_id=?1",
                    [hex::encode(Hasher::<224>::hash(&[4; 32]))],
                )
                .unwrap();
            }
            if version >= 4 {
                db.execute_batch(
                    "ALTER TABLE chain ADD COLUMN block_vrf_0 TEXT NOT NULL DEFAULT '';
                     ALTER TABLE chain ADD COLUMN block_vrf_1 TEXT NOT NULL DEFAULT '';",
                )
                .unwrap();
            }
            if version >= 5 {
                db.execute_batch(
                    "CREATE INDEX idx_chain_orphaned_slot_number ON chain(orphaned, slot_number);
                     CREATE INDEX idx_chain_orphaned_block_number ON chain(orphaned, block_number);",
                )
                .unwrap();
            }
            if version >= 6 {
                db.execute_batch(
                    "CREATE INDEX idx_chain_active_intersect ON chain(orphaned, block_number, slot_number, hash);
                     CREATE INDEX idx_chain_orphaned_slot_number_681 ON chain(orphaned, slot_number);
                     CREATE INDEX idx_chain_orphaned_block_number_681 ON chain(orphaned, block_number);",
                )
                .unwrap();
            }
            drop(db);

            let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
            assert_eq!(
                store
                    .db
                    .query_row::<i64, _, _>("SELECT version FROM db_version", [], |row| row.get(0))
                    .unwrap(),
                SqLiteBlockStore::DB_VERSION
            );
            assert_active_chain_indexes(&store.db);
            if version >= 1 {
                assert_eq!(store.sql_load_intersect_blocks().unwrap(), vec![(10, vec![1; 32])]);
                store.sql_save_block(&[header(2, 25, 2, 1)], &"00".repeat(32)).unwrap();
                assert_eq!(
                    store.sql_load_intersect_blocks().unwrap(),
                    vec![(25, vec![2; 32]), (10, vec![1; 32])]
                );
            } else {
                assert!(store.sql_load_intersect_blocks().unwrap().is_empty());
            }
        }

        let fixture = Fixture::new();
        let mut store = fixture.v5_store();
        store
            .sql_save_block(
                &[header(1, 10, 1, 0), header(2, 20, 2, 1), header(3, 30, 3, 2)],
                &"00".repeat(32),
            )
            .unwrap();
        store.sql_rollback_to(&Point::Specific(20, vec![2; 32])).unwrap();
        store.sql_save_slots(2, "pool", 1, "[20]", "v5-hash").unwrap();
        store
            .db
            .execute_batch("CREATE TABLE idx_chain_active_intersect (collision)")
            .unwrap();
        let v5_indexes = chain_indexes(&store.db);
        let chain = persisted_rows(&store.db, "chain");
        let slots = persisted_rows(&store.db, "slots");
        drop(store);

        assert!(matches!(
            SqLiteBlockStore::new(&fixture.db_path()),
            Err(Error::Sqlite(_))
        ));
        let db = Connection::open(fixture.db_path()).unwrap();
        assert_eq!(
            db.query_row::<i64, _, _>("SELECT version FROM db_version", [], |row| row.get(0))
                .unwrap(),
            5
        );
        assert_eq!(chain_indexes(&db), v5_indexes);
        assert_eq!(persisted_rows(&db, "chain"), chain);
        assert_eq!(persisted_rows(&db, "slots"), slots);
        db.execute_batch("DROP TABLE idx_chain_active_intersect").unwrap();
        drop(db);

        let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
        assert_active_chain_indexes(&store.db);
        assert_eq!(
            store
                .db
                .query_row::<i64, _, _>("SELECT version FROM db_version", [], |row| row.get(0))
                .unwrap(),
            SqLiteBlockStore::DB_VERSION
        );
        assert_eq!(
            store.sql_load_intersect_blocks().unwrap(),
            vec![(20, vec![2; 32]), (10, vec![1; 32])]
        );
        drop(store);

        let fixture = Fixture::new();
        let mut store = fixture.v6_store();
        store
            .sql_save_block(
                &[header(1, 10, 1, 0), header(2, 20, 2, 1), header(3, 30, 3, 2)],
                &"00".repeat(32),
            )
            .unwrap();
        store.sql_rollback_to(&Point::Specific(20, vec![2; 32])).unwrap();
        store.sql_save_slots(2, "pool", 1, "[20]", "v6-hash").unwrap();
        store
            .db
            .execute_batch(
                "CREATE INDEX idx_chain_orphaned_slot_number_681 ON chain(orphaned, slot_number);
                 CREATE INDEX idx_chain_orphaned_block_number_681 ON chain(orphaned, block_number);
                 CREATE TRIGGER fail_v7_upgrade BEFORE UPDATE ON db_version
                 BEGIN SELECT RAISE(ABORT, 'injected v7 upgrade failure'); END;",
            )
            .unwrap();
        let v6_indexes = chain_indexes(&store.db);
        assert_eq!(v6_indexes.len(), 11);
        let chain = persisted_rows(&store.db, "chain");
        let slots = persisted_rows(&store.db, "slots");
        drop(store);

        assert!(matches!(
            SqLiteBlockStore::new(&fixture.db_path()),
            Err(Error::Sqlite(_))
        ));
        let db = Connection::open(fixture.db_path()).unwrap();
        assert_eq!(
            db.query_row::<i64, _, _>("SELECT version FROM db_version", [], |row| row.get(0))
                .unwrap(),
            6
        );
        assert_eq!(chain_indexes(&db), v6_indexes);
        assert_eq!(persisted_rows(&db, "chain"), chain);
        assert_eq!(persisted_rows(&db, "slots"), slots);
        db.execute_batch("DROP TRIGGER fail_v7_upgrade").unwrap();
        drop(db);

        let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
        assert_active_chain_indexes(&store.db);
        assert_eq!(
            store
                .db
                .query_row::<i64, _, _>("SELECT version FROM db_version", [], |row| row.get(0))
                .unwrap(),
            SqLiteBlockStore::DB_VERSION
        );
        assert_eq!(
            store.sql_load_intersect_blocks().unwrap(),
            vec![(20, vec![2; 32]), (10, vec![1; 32])]
        );
    }

    #[test]
    fn intersect_blocks_uses_covering_index_under_500_vdbe_steps_on_300k_store() {
        const BLOCKS: u64 = 300_000;
        let fixture = Fixture::new();
        let mut store = fixture.v5_store();
        {
            let tx = store.db.transaction().unwrap();
            {
                let mut insert = tx
                    .prepare(
                        "INSERT INTO chain (
                         block_number, slot_number, hash, prev_hash, eta_v,
                         node_vkey, node_vrf_vkey, eta_vrf_0, eta_vrf_1, leader_vrf_0, leader_vrf_1,
                         block_size, block_body_hash, pool_opcert, unknown_0, unknown_1, unknown_2,
                         protocol_major_version, protocol_minor_version, pool_id, block_vrf_0, block_vrf_1, orphaned)
                         VALUES (?1, ?2, ?3, ?4, ?5, '', '', '', '', '', '',
                         0, '', '', 0, 0, '', 2, 0, '', '', '', ?6)",
                    )
                    .unwrap();
                let zero_hash = "00".repeat(32);
                for number in 1..=BLOCKS {
                    insert
                        .execute(rusqlite::params![
                            number,
                            20 * number,
                            format!("{number:064x}"),
                            format!("{:064x}", number - 1),
                            &zero_hash,
                            0,
                        ])
                        .unwrap();
                }
                // Add orphaned blocks at tip and checkpoint heights to ensure orphans are excluded.
                for orphan_number in [BLOCKS, BLOCKS - 1, BLOCKS - 1024, BLOCKS + 1] {
                    insert
                        .execute(rusqlite::params![
                            orphan_number,
                            20 * orphan_number + 5,
                            "ff".repeat(32),
                            &zero_hash,
                            &zero_hash,
                            1,
                        ])
                        .unwrap();
                }
            }
            tx.commit().unwrap();
        }
        drop(store);

        let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
        assert_active_chain_indexes(&store.db);
        for (sql, param_count) in [
            (SqLiteBlockStore::TIP_INTERSECT_BLOCK_SQL, 0usize),
            (SqLiteBlockStore::ANCESTOR_INTERSECT_BLOCKS_SQL, 19usize),
        ] {
            let plan_details: Vec<String> = store
                .db
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(
                    rusqlite::params_from_iter(std::iter::repeat_n(1_i64, param_count)),
                    |row| row.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            eprintln!("EXPLAIN QUERY PLAN for load_intersect_blocks: {plan_details:?}");
            assert!(
                plan_details
                    .iter()
                    .all(|detail| detail.contains("USING COVERING INDEX idx_chain_active_intersect")),
                "expected exclusively USING COVERING INDEX idx_chain_active_intersect in {plan_details:?}"
            );
        }

        let (checkpoints, work) = sqlite_work(&mut store, SqLiteBlockStore::sql_load_intersect_blocks);
        eprintln!("300k intersect lookup: {work} sampled VM operations");
        assert!(work < 500, "load_intersect_blocks used {work} VM operations (>= 500)");

        // Also verify exact 1-step granularity VDBE count stays strictly below 500.
        let exact_steps = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&exact_steps);
        store
            .db
            .progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
        let checkpoints_exact = store.sql_load_intersect_blocks().unwrap();
        store.db.progress_handler(0, None::<fn() -> bool>).unwrap();
        let steps = exact_steps.load(Ordering::Relaxed);
        eprintln!("300k intersect lookup exact VDBE steps: {steps}");
        assert!(steps < 500, "exact VDBE steps {steps} exceeded 500");
        assert_eq!(checkpoints, checkpoints_exact);

        assert_eq!(checkpoints.len(), 20);
        for (idx, &offset) in blockstore::INTERSECT_BLOCK_OFFSETS.iter().enumerate() {
            let expected_number = BLOCKS - offset;
            let expected_hash = hex::decode(format!("{expected_number:064x}")).unwrap();
            assert_eq!(checkpoints[idx], (20 * expected_number, expected_hash));
        }

        let sqlite_exact_steps =
            |store: &mut SqLiteBlockStore, op: &mut dyn FnMut(&mut SqLiteBlockStore) -> Result<(), Error>| -> usize {
                let steps = Arc::new(AtomicUsize::new(0));
                let counter = Arc::clone(&steps);
                store
                    .db
                    .progress_handler(
                        1,
                        Some(move || {
                            counter.fetch_add(1, Ordering::Relaxed);
                            false
                        }),
                    )
                    .unwrap();
                op(store).unwrap();
                store.db.progress_handler(0, None::<fn() -> bool>).unwrap();
                steps.load(Ordering::Relaxed)
            };

        let genesis = "00".repeat(32);
        let mut extension = header(BLOCKS + 1, 20 * (BLOCKS + 1), 23, 0);
        extension.hash = hex::decode(format!("{:064x}", BLOCKS + 1)).unwrap().try_into().unwrap();
        extension.prev_hash =
            crate::nodeclient::sync::HeaderBytes::from_slice(&hex::decode(format!("{BLOCKS:064x}")).unwrap());
        let append_steps = sqlite_exact_steps(&mut store, &mut |s| {
            s.sql_save_block(std::slice::from_ref(&extension), &genesis)
        });
        eprintln!("300k append exact VDBE steps: {append_steps}");
        assert!(
            append_steps < 170,
            "append exact VDBE steps {append_steps} exceeded v7 bound (< 170)"
        );

        let rollback_point = Point::Specific(20 * BLOCKS, extension.prev_hash.to_vec());
        let rollback_steps = sqlite_exact_steps(&mut store, &mut |s| s.sql_rollback_to(&rollback_point));
        eprintln!("300k specific rollback exact VDBE steps: {rollback_steps}");
        assert!(
            rollback_steps < 130,
            "specific rollback exact VDBE steps {rollback_steps} exceeded v7 bound (< 130)"
        );
    }

    #[test]
    fn v7_save_block_reduces_wal_frames_and_reuses_freelist_pages_without_vacuum() {
        const SEEDED_BLOCKS: u64 = 30_000;
        let batch_after_seed: Vec<BlockHeader> = (1..=1024_u64)
            .map(|offset| {
                let number = SEEDED_BLOCKS + offset;
                let mut blk = header(number, 20 * number, (number % 251) as u8, 0);
                blk.hash = *Hasher::<256>::hash(&number.to_be_bytes());
                blk.node_vkey = crate::nodeclient::sync::HeaderBytes::from_slice(
                    Hasher::<256>::hash(&(number ^ 0x55aa_55aa).to_be_bytes()).as_slice(),
                );
                blk.prev_hash = if offset == 1 {
                    crate::nodeclient::sync::HeaderBytes::from_slice(
                        &hex::decode(format!("{SEEDED_BLOCKS:064x}")).unwrap(),
                    )
                } else {
                    crate::nodeclient::sync::HeaderBytes::from_slice(
                        Hasher::<256>::hash(&(number - 1).to_be_bytes()).as_slice(),
                    )
                };
                blk
            })
            .collect();
        let genesis = "00".repeat(32);

        let measure_save = |with_legacy_indexes: bool| -> (i64, u64, std::time::Duration) {
            let fixture = Fixture::new();
            let wal_path = fixture.0.join("chain.db-wal");
            let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
            if with_legacy_indexes {
                store
                    .db
                    .execute_batch(
                        "CREATE INDEX idx_chain_slot_number ON chain(slot_number);
                         CREATE INDEX idx_chain_orphaned ON chain(orphaned);
                         CREATE INDEX idx_chain_block_number ON chain(block_number);
                         CREATE INDEX idx_chain_node_vkey ON chain(node_vkey);
                         CREATE INDEX idx_chain_pool_id ON chain(pool_id);
                         CREATE INDEX idx_chain_orphaned_block_number ON chain(orphaned, block_number);
                         CREATE INDEX idx_chain_orphaned_slot_number_681 ON chain(orphaned, slot_number);
                         CREATE INDEX idx_chain_orphaned_block_number_681 ON chain(orphaned, block_number);",
                    )
                    .unwrap();
            }
            store
                .db
                .execute(
                    "WITH RECURSIVE cnt(n) AS (
                         SELECT 1 UNION ALL SELECT n + 1 FROM cnt WHERE n < ?1
                     )
                     INSERT INTO chain (
                         block_number, slot_number, hash, prev_hash, eta_v,
                         node_vkey, node_vrf_vkey, eta_vrf_0, eta_vrf_1, leader_vrf_0, leader_vrf_1,
                         block_size, block_body_hash, pool_opcert, unknown_0, unknown_1, unknown_2,
                         protocol_major_version, protocol_minor_version, pool_id, block_vrf_0, block_vrf_1, orphaned
                     )
                     SELECT
                         n,
                         20 * n,
                         CASE WHEN n = ?1 THEN printf('%064x', n)
                              ELSE printf('%08x%016x%016x%024x', ((n * 2654435761 + 12345) & 4294967295), n, n, n)
                         END,
                         printf('%064x', n - 1),
                         ?2,
                         printf('%08x%016x%016x%024x', ((n * 2246822519 + 1) & 4294967295), n, n, n),
                         '', '', '', '', '', 0, '', '', 0, 0, '', 2, 0,
                         printf('%08x%016x%016x%016x', ((n * 3266489917 + 1013904223) & 4294967295), n, n, n),
                         '', '', 0
                     FROM cnt",
                    rusqlite::params![SEEDED_BLOCKS, &"00".repeat(32)],
                )
                .unwrap();
            store.db.execute_batch("PRAGMA wal_autocheckpoint = 0").unwrap();
            let _: (i64, i64, i64) = store
                .db
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .unwrap();

            let start = std::time::Instant::now();
            store.sql_save_block(&batch_after_seed, &genesis).unwrap();
            let elapsed = start.elapsed();
            let wal_bytes = std::fs::metadata(&wal_path).unwrap().len();
            let (busy, log_frames, checkpointed): (i64, i64, i64) = store
                .db
                .query_row("PRAGMA wal_checkpoint(RESTART)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .unwrap();
            assert_eq!(busy, 0);
            assert_eq!(log_frames, checkpointed);
            assert!(log_frames > 0);
            (log_frames, wal_bytes, elapsed)
        };

        let (v7_frames, v7_wal_bytes, v7_elapsed) = measure_save(false);
        let (legacy_frames, legacy_wal_bytes, legacy_elapsed) = measure_save(true);
        eprintln!(
            "sql_save_block (1024 blocks on 30k store): v7={v7_frames} WAL frames / {v7_wal_bytes} B ({v7_elapsed:?}), legacy={legacy_frames} WAL frames / {legacy_wal_bytes} B ({legacy_elapsed:?})"
        );
        assert!(
            v7_frames * 5 < legacy_frames * 3,
            "expected v7 WAL frames ({v7_frames}) to be < 60% of legacy 11-index WAL frames ({legacy_frames})"
        );
        assert!(
            v7_wal_bytes * 5 < legacy_wal_bytes * 3,
            "expected v7 WAL bytes ({v7_wal_bytes}) to be < 60% of legacy 11-index WAL bytes ({legacy_wal_bytes})"
        );

        // Verify v6 -> v7 upgrade moves redundant index pages onto the freelist without VACUUM and reuses them.
        let initial_batch: Vec<BlockHeader> = (1..=1024_u64)
            .map(|number| {
                let mut blk = header(number, 20 * number, (number % 251) as u8, 0);
                blk.hash = *Hasher::<256>::hash(&number.to_be_bytes());
                blk.prev_hash = if number == 1 {
                    crate::nodeclient::sync::HeaderBytes::from_slice(&[0; 32])
                } else {
                    crate::nodeclient::sync::HeaderBytes::from_slice(
                        Hasher::<256>::hash(&(number - 1).to_be_bytes()).as_slice(),
                    )
                };
                blk
            })
            .collect();
        let reuse_batch: Vec<BlockHeader> = (1025..=1152_u64)
            .map(|number| {
                let mut blk = header(number, 20 * number, (number % 251) as u8, 0);
                blk.hash = *Hasher::<256>::hash(&number.to_be_bytes());
                blk.prev_hash = crate::nodeclient::sync::HeaderBytes::from_slice(
                    Hasher::<256>::hash(&(number - 1).to_be_bytes()).as_slice(),
                );
                blk
            })
            .collect();

        let fixture = Fixture::new();
        let mut v6 = fixture.v6_store();
        v6.db
            .execute_batch(
                "CREATE INDEX idx_chain_orphaned_slot_number_681 ON chain(orphaned, slot_number);
                 CREATE INDEX idx_chain_orphaned_block_number_681 ON chain(orphaned, block_number);",
            )
            .unwrap();
        v6.sql_save_block(&initial_batch, &genesis).unwrap();
        let _: (i64, i64, i64) = v6
            .db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        let page_count_before: i64 = v6.db.query_row("PRAGMA page_count", [], |row| row.get(0)).unwrap();
        drop(v6);

        let mut v7 = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
        assert_active_chain_indexes(&v7.db);
        let _: (i64, i64, i64) = v7
            .db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        let page_count_after_upgrade: i64 = v7.db.query_row("PRAGMA page_count", [], |row| row.get(0)).unwrap();
        let freelist_after_upgrade: i64 = v7.db.query_row("PRAGMA freelist_count", [], |row| row.get(0)).unwrap();
        assert_eq!(page_count_after_upgrade, page_count_before);
        assert!(freelist_after_upgrade > 0);

        v7.sql_save_block(&reuse_batch, &genesis).unwrap();
        let _: (i64, i64, i64) = v7
            .db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        let page_count_after_reuse: i64 = v7.db.query_row("PRAGMA page_count", [], |row| row.get(0)).unwrap();
        let freelist_after_reuse: i64 = v7.db.query_row("PRAGMA freelist_count", [], |row| row.get(0)).unwrap();
        assert_eq!(page_count_after_reuse, page_count_before);
        assert!(freelist_after_reuse < freelist_after_upgrade);
    }

    #[test]
    fn find_block_by_hash_uses_index_and_preserves_tie_breaking_case_and_edge_inputs() {
        let fixture = Fixture::new();
        let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();

        for (sql, params) in [
            (SqLiteBlockStore::EXACT_HASH_SQL, vec!["01".repeat(32)]),
            (
                SqLiteBlockStore::RANGE_HASH_SQL,
                vec!["01ab".to_string(), "01ac".to_string()],
            ),
        ] {
            let plan_details: Vec<String> = store
                .db
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(rusqlite::params_from_iter(params), |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            eprintln!("EXPLAIN QUERY PLAN for {sql}: {plan_details:?}");
            assert!(
                plan_details
                    .iter()
                    .any(|detail| detail.contains("SEARCH chain USING INDEX idx_chain_hash")),
                "expected SEARCH chain USING INDEX idx_chain_hash in {plan_details:?}"
            );
        }

        let empty_plan: Vec<String> = store
            .db
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                SqLiteBlockStore::EMPTY_HASH_PREFIX_SQL
            ))
            .unwrap()
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            empty_plan
                .iter()
                .any(|detail| detail.contains("USING INDEX idx_chain_orphaned_slot_number")),
            "expected USING INDEX idx_chain_orphaned_slot_number in {empty_plan:?}"
        );

        let insert_row = |store: &SqLiteBlockStore, block_number: u64, slot: u64, hash: &str, orphaned: bool| {
            store
                .db
                .execute(
                    "INSERT INTO chain (
                     block_number, slot_number, hash, prev_hash, eta_v,
                     node_vkey, node_vrf_vkey, eta_vrf_0, eta_vrf_1, leader_vrf_0, leader_vrf_1,
                     block_size, block_body_hash, pool_opcert, unknown_0, unknown_1, unknown_2,
                     protocol_major_version, protocol_minor_version, pool_id, block_vrf_0, block_vrf_1, orphaned)
                     VALUES (?1, ?2, ?3, ?4, ?4, '', '', '', '', ?5, '',
                     0, '', '', 0, 0, '', 2, 0, ?6, '', '', ?7)",
                    rusqlite::params![
                        block_number,
                        slot,
                        hash,
                        "00".repeat(32),
                        format!("vrf-{block_number}"),
                        format!("pool-{block_number}"),
                        orphaned,
                    ],
                )
                .unwrap();
        };

        // Empty store returns None for all inputs.
        assert!(store.sql_find_block_by_hash("").unwrap().is_none());
        assert!(store.sql_find_block_by_hash("00").unwrap().is_none());

        // Orphaned block inserted first with smaller hash, active block inserted second with larger hash:
        // active block must win on prefix "aa".
        let orphan_aa = format!("aa00{}", "11".repeat(30));
        let active_aa = format!("aaff{}", "22".repeat(30));
        insert_row(&store, 1, 10, &orphan_aa, true);
        insert_row(&store, 2, 20, &active_aa, false);
        let matched_aa = store.sql_find_block_by_hash("aa").unwrap().unwrap();
        assert_eq!(matched_aa.hash, active_aa);
        assert!(!matched_aa.orphaned);

        // Two active blocks sharing prefix "bb", larger hash inserted first (smaller id):
        // earlier insertion id must win over smaller lexicographical hash.
        let first_active_bb = format!("bbff{}", "33".repeat(30));
        let second_active_bb = format!("bb00{}", "44".repeat(30));
        insert_row(&store, 3, 30, &first_active_bb, false);
        insert_row(&store, 4, 40, &second_active_bb, false);
        let matched_bb = store.sql_find_block_by_hash("bb").unwrap().unwrap();
        assert_eq!(matched_bb.hash, first_active_bb);

        // Two orphaned blocks sharing prefix "cc", larger hash inserted first: earlier id wins.
        let first_orphan_cc = format!("ccff{}", "55".repeat(30));
        let second_orphan_cc = format!("cc00{}", "66".repeat(30));
        insert_row(&store, 5, 50, &first_orphan_cc, true);
        insert_row(&store, 6, 60, &second_orphan_cc, true);
        let matched_cc = store.sql_find_block_by_hash("cc").unwrap().unwrap();
        assert_eq!(matched_cc.hash, first_orphan_cc);
        assert!(matched_cc.orphaned);

        // ASCII '9' -> ':' and 'f' -> 'g' half-open bound edges, plus odd/even and uppercase matching.
        let hash_09 = format!("09ff{}", "77".repeat(30));
        let hash_0a = format!("0a00{}", "88".repeat(30));
        let hash_ff = "ff".repeat(32);
        insert_row(&store, 7, 70, &hash_09, false);
        insert_row(&store, 8, 80, &hash_0a, false);
        insert_row(&store, 9, 90, &hash_ff, true);

        assert_eq!(store.sql_find_block_by_hash("09").unwrap().unwrap().hash, hash_09);
        assert_eq!(store.sql_find_block_by_hash("09f").unwrap().unwrap().hash, hash_09);
        assert_eq!(store.sql_find_block_by_hash("09FF").unwrap().unwrap().hash, hash_09);
        assert_eq!(
            store
                .sql_find_block_by_hash(&hash_09.to_ascii_uppercase())
                .unwrap()
                .unwrap()
                .hash,
            hash_09
        );
        assert_eq!(store.sql_find_block_by_hash("0A0").unwrap().unwrap().hash, hash_0a);
        assert_eq!(store.sql_find_block_by_hash("f").unwrap().unwrap().hash, hash_ff);
        assert_eq!(store.sql_find_block_by_hash("FF").unwrap().unwrap().hash, hash_ff);
        assert_eq!(store.sql_find_block_by_hash("FfF").unwrap().unwrap().hash, hash_ff);

        // Empty prefix and LIKE wildcards preserve existing SQLite return values.
        assert_eq!(store.sql_find_block_by_hash("").unwrap().unwrap().hash, active_aa);
        assert_eq!(store.sql_find_block_by_hash("%").unwrap().unwrap().hash, active_aa);
        assert_eq!(store.sql_find_block_by_hash("_").unwrap().unwrap().hash, active_aa);
        assert_eq!(store.sql_find_block_by_hash("09_f").unwrap().unwrap().hash, hash_09);

        // Non-hex and 65-character inputs return Ok(None).
        for invalid in [
            "zzzz",
            "09g0",
            "not_hex",
            "0x09ff",
            &format!("{hash_09}0"),
            &"f".repeat(65),
        ] {
            assert!(
                store.sql_find_block_by_hash(invalid).unwrap().is_none(),
                "expected None for {invalid:?}"
            );
        }
    }

    #[test]
    fn v5_uniform_hash_store_bounds_short_prefix_and_missing_lookups() {
        const BLOCKS: u64 = 100_000;
        let fixture = Fixture::new();
        let mut store = fixture.v5_store();
        let target_active_hash = hex::encode(Hasher::<256>::hash(&BLOCKS.to_be_bytes()));
        let orphan_hash = "ff".repeat(32);
        {
            let tx = store.db.transaction().unwrap();
            {
                let mut insert = tx
                    .prepare(
                        "INSERT INTO chain (
                         block_number, slot_number, hash, prev_hash, eta_v,
                         node_vkey, node_vrf_vkey, eta_vrf_0, eta_vrf_1, leader_vrf_0, leader_vrf_1,
                         block_size, block_body_hash, pool_opcert, unknown_0, unknown_1, unknown_2,
                         protocol_major_version, protocol_minor_version, pool_id, block_vrf_0, block_vrf_1, orphaned)
                         VALUES (?1, ?2, ?3, ?4, ?4, '', '', '', '', '', '',
                         0, '', '', 0, 0, '', 2, 0, '', '', '', ?5)",
                    )
                    .unwrap();
                let zero_hash = "00".repeat(32);
                for number in 1..=BLOCKS {
                    let hash = hex::encode(Hasher::<256>::hash(&number.to_be_bytes()));
                    insert
                        .execute(rusqlite::params![number, 20 * number, hash, &zero_hash, 0])
                        .unwrap();
                }
                insert
                    .execute(rusqlite::params![
                        BLOCKS + 1,
                        20 * (BLOCKS + 1),
                        &orphan_hash,
                        &zero_hash,
                        1,
                    ])
                    .unwrap();
            }
            tx.commit().unwrap();
        }
        drop(store);

        let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
        for query in [
            target_active_hash.as_str(),
            &target_active_hash[..6],
            &target_active_hash[..7],
            &target_active_hash[..7].to_ascii_uppercase(),
            orphan_hash.as_str(),
            "fffff",
            "",
        ] {
            let (found, work) = sqlite_work(&mut store, |store| store.sql_find_block_by_hash(query));
            assert!(found.is_some(), "expected match for {query:?}");
            assert!(work < 10_000, "query {query:?} used {work} VM operations");
        }

        for missing in ["zzzz", &"a".repeat(65)] {
            let (found, work) = sqlite_work(&mut store, |store| store.sql_find_block_by_hash(missing));
            assert!(found.is_none());
            assert_eq!(work, 0);
        }
    }

    #[test]
    fn sql_save_block_supports_block_zero_and_enforces_invariants() {
        let fixture = Fixture::new();
        let mut store = SqLiteBlockStore::new(&fixture.db_path()).unwrap();
        let genesis = "22".repeat(32);
        let genesis_hash = Hash::from([0x22; 32]);

        let mut bad_block_zero = blockstore::tests::header(0, 0, 1, 0);
        assert!(matches!(
            store.sql_save_block(&[bad_block_zero.clone()], &genesis),
            Err(Error::DataIntegrity(msg)) if msg == "Block 0 must have an empty prev_hash"
        ));

        bad_block_zero.prev_hash = crate::nodeclient::sync::HeaderBytes::new();
        let block_one = blockstore::tests::header(1, 20, 2, 1);
        store
            .sql_save_block(&[bad_block_zero.clone(), block_one.clone()], &genesis)
            .unwrap();
        let eta0 = generate_rolling_nonce(genesis_hash, &bad_block_zero.eta_vrf_0);
        assert_eq!(store.sql_get_eta_v_before_slot(1).unwrap(), eta0);
        assert_eq!(store.sql_get_prev_hash_before_slot(1).unwrap(), None);
        assert_eq!(
            store.sql_get_prev_hash_before_slot(21).unwrap(),
            Some(Hash::from([1; 32]))
        );

        // Missing predecessor for block_number > 0 fails on non-empty active chain.
        assert!(matches!(
            store.sql_save_block(&[blockstore::tests::header(3, 60, 4, 3)], &genesis),
            Err(Error::DataIntegrity(msg)) if msg == "Missing predecessor in nonempty active chain"
        ));

        // Rollback to block 0 orphans block 1 and keeps block 0 active.
        store.sql_rollback_to(&Point::Specific(0, vec![1; 32])).unwrap();
        assert_eq!(store.sql_load_blocks().unwrap(), vec![(0, vec![1; 32])]);

        // Saving a replacement block 0 orphans the existing active block 0.
        let replacement_zero = blockstore::tests::genesis_header(10, 9);
        store
            .sql_save_block(std::slice::from_ref(&replacement_zero), &genesis)
            .unwrap();
        assert_eq!(store.sql_load_blocks().unwrap(), vec![(10, vec![9; 32])]);
        assert!(
            store
                .sql_find_block_by_hash(&hex::encode([1; 32]))
                .unwrap()
                .unwrap()
                .orphaned
        );
        assert_eq!(
            store.sql_get_eta_v_before_slot(11).unwrap(),
            generate_rolling_nonce(genesis_hash, &replacement_zero.eta_vrf_0)
        );
    }
}
