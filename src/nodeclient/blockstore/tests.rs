use super::{redb::RedbBlockStore, sqlite::SqLiteBlockStore, BlockStore};
use crate::nodeclient::sync::{BlockHeader, HeaderBytes};
use pallas_crypto::{hash::Hash, nonce::generate_rolling_nonce};
use pallas_network::miniprotocols::Point;

pub(crate) fn header(number: u64, slot: u64, hash: u8, parent: u8) -> BlockHeader {
    BlockHeader {
        block_number: number,
        slot_number: slot,
        hash: [hash; 32],
        prev_hash: HeaderBytes::from_slice(&[parent; 32]),
        node_vkey: HeaderBytes::from_slice(&[4; 32]),
        node_vrf_vkey: HeaderBytes::from_slice(&[5; 32]),
        block_vrf_0: HeaderBytes::new(),
        block_vrf_1: HeaderBytes::new(),
        eta_vrf_0: HeaderBytes::from_slice(&[hash; 64]),
        eta_vrf_1: HeaderBytes::from_slice(&[6; 80]),
        leader_vrf_0: HeaderBytes::from_slice(&[7; 64]),
        leader_vrf_1: HeaderBytes::from_slice(&[8; 80]),
        block_size: 1,
        block_body_hash: [9; 32],
        pool_opcert: HeaderBytes::from_slice(&[10; 32]),
        unknown_0: 0,
        unknown_1: 0,
        unknown_2: HeaderBytes::from_slice(&[11; 64]),
        protocol_major_version: 2,
        protocol_minor_version: 0,
    }
}

pub(crate) fn genesis_header(slot: u64, hash: u8) -> BlockHeader {
    let mut header = header(0, slot, hash, 0);
    header.prev_hash = HeaderBytes::new();
    header
}

pub(crate) struct Fixture(pub(crate) std::path::PathBuf);
impl Fixture {
    pub(crate) fn new() -> Self {
        let path = std::env::temp_dir().join(format!("cncli-canonical-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn canonical_chain_matches_independent_state() {
    for redb in [false, true] {
        let fixture = Fixture::new();
        let path = fixture.0.join("chain.db");
        let mut store: Box<dyn BlockStore + Send> = if redb {
            Box::new(RedbBlockStore::new(&path).unwrap())
        } else {
            Box::new(SqLiteBlockStore::new(&path).unwrap())
        };
        let genesis = "00".repeat(32);
        assert_eq!(store.get_tip_slot_number().unwrap(), 0);
        assert!(store.load_blocks().unwrap().is_empty());
        store.save_block(&[], "invalid").unwrap();
        // Block 0 with non-empty prev_hash must be rejected.
        assert!(store.save_block(&[header(0, 10, 1, 0)], &genesis).is_err());
        let a = header(1, 10, 1, 0);
        let b = header(2, 20, 2, 1);
        let c = header(3, 100, 3, 2);
        store.save_block(&[a.clone(), b.clone(), c], &genesis).unwrap();
        let before = store.load_blocks().unwrap();
        assert!(store.rollback_to(&Point::Specific(20, vec![99; 32])).is_err());
        assert_eq!(store.load_blocks().unwrap(), before);
        store.rollback_to(&Point::Specific(20, vec![2; 32])).unwrap();
        assert_eq!(store.get_tip_slot_number().unwrap(), 20);
        assert_eq!(store.load_blocks().unwrap(), vec![(20, vec![2; 32]), (10, vec![1; 32])]);
        assert!(
            store
                .find_block_by_hash(&hex::encode([3; 32]))
                .unwrap()
                .unwrap()
                .orphaned
        );
        assert!(store.save_block(&[header(4, 110, 4, 3)], &genesis).is_err());
        assert_eq!(store.get_tip_slot_number().unwrap(), 20);
        let replacement = header(3, 90, 12, 2);
        let expected = generate_rolling_nonce(
            generate_rolling_nonce(generate_rolling_nonce(Hash::from([0; 32]), &a.eta_vrf_0), &b.eta_vrf_0),
            &replacement.eta_vrf_0,
        );
        store.save_block(&[replacement], &genesis).unwrap();
        assert_eq!(store.get_tip_slot_number().unwrap(), 90);
        assert_eq!(store.get_eta_v_before_slot(91).unwrap(), expected);
        assert_eq!(store.get_prev_hash_before_slot(91).unwrap(), Some(Hash::from([2; 32])));
        assert!(store.get_eta_v_before_slot(10).is_err());
        store.rollback_to(&Point::Origin).unwrap();
        assert_eq!(store.get_tip_slot_number().unwrap(), 0);
        assert!(store.load_blocks().unwrap().is_empty());
        assert!(store.load_intersect_blocks().unwrap().is_empty());
        assert!(
            store
                .find_block_by_hash(&hex::encode([1; 32]))
                .unwrap()
                .unwrap()
                .orphaned
        );
        store.save_block(&[header(42, 200, 42, 41)], &genesis).unwrap();
        assert_eq!(store.load_intersect_blocks().unwrap(), vec![(200, vec![42; 32])]);
        assert_eq!(
            store.get_eta_v_before_slot(201).unwrap(),
            generate_rolling_nonce(Hash::from([0; 32]), &[42; 64])
        );
        drop(store);
    }
}

#[test]
fn block_zero_sync_rollback_and_orphan_replacement() {
    for redb in [false, true] {
        let fixture = Fixture::new();
        let path = fixture.0.join("block0.db");
        let mut store: Box<dyn BlockStore + Send> = if redb {
            Box::new(RedbBlockStore::new(&path).unwrap())
        } else {
            Box::new(SqLiteBlockStore::new(&path).unwrap())
        };
        let genesis = "11".repeat(32);
        let genesis_hash = Hash::from([0x11; 32]);

        // 1. Saving block 0 with non-empty prev_hash fails.
        assert!(store.save_block(&[header(0, 0, 1, 0)], &genesis).is_err());
        assert!(store.load_blocks().unwrap().is_empty());

        // 2. Saving block 0 with empty prev_hash into an empty store succeeds and seeds eta_v from genesis.
        let b0 = genesis_header(0, 1);
        let b1 = header(1, 20, 2, 1);
        let b2 = header(2, 40, 3, 2);
        store.save_block(&[b0.clone(), b1.clone(), b2], &genesis).unwrap();

        let expected_eta0 = generate_rolling_nonce(genesis_hash, &b0.eta_vrf_0);
        let expected_eta1 = generate_rolling_nonce(expected_eta0, &b1.eta_vrf_0);
        assert_eq!(store.get_tip_slot_number().unwrap(), 40);
        assert_eq!(store.get_eta_v_before_slot(1).unwrap(), expected_eta0);
        assert_eq!(store.get_eta_v_before_slot(21).unwrap(), expected_eta1);
        assert_eq!(store.get_prev_hash_before_slot(1).unwrap(), None);
        assert_eq!(store.get_prev_hash_before_slot(21).unwrap(), Some(Hash::from([1; 32])));
        assert_eq!(
            store.load_intersect_blocks().unwrap(),
            vec![(40, vec![3; 32]), (20, vec![2; 32]), (0, vec![1; 32])]
        );

        // 3. Rolling back to block 0 keeps block 0 active and orphans blocks > 0.
        store.rollback_to(&Point::Specific(0, vec![1; 32])).unwrap();
        assert_eq!(store.load_blocks().unwrap(), vec![(0, vec![1; 32])]);
        assert_eq!(store.load_intersect_blocks().unwrap(), vec![(0, vec![1; 32])]);
        assert!(
            store
                .find_block_by_hash(&hex::encode([2; 32]))
                .unwrap()
                .unwrap()
                .orphaned
        );
        assert!(
            store
                .find_block_by_hash(&hex::encode([3; 32]))
                .unwrap()
                .unwrap()
                .orphaned
        );

        // 4. Missing predecessor for block_number > 0 still fails on non-empty active chain.
        assert!(store.save_block(&[header(2, 50, 4, 2)], &genesis).is_err());

        // 5. Saving a replacement block 0 over a non-empty active chain orphans all existing active blocks.
        let b0_alt = genesis_header(5, 9);
        store.save_block(std::slice::from_ref(&b0_alt), &genesis).unwrap();
        assert_eq!(store.get_tip_slot_number().unwrap(), 5);
        assert_eq!(store.load_blocks().unwrap(), vec![(5, vec![9; 32])]);
        assert!(
            store
                .find_block_by_hash(&hex::encode([1; 32]))
                .unwrap()
                .unwrap()
                .orphaned
        );
        assert_eq!(
            store.get_eta_v_before_slot(6).unwrap(),
            generate_rolling_nonce(genesis_hash, &b0_alt.eta_vrf_0)
        );
        assert_eq!(store.get_prev_hash_before_slot(6).unwrap(), None);
    }
}
