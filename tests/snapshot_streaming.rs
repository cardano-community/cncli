#[cfg(unix)]
mod alloc_tracker {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};

    pub struct TrackingAlloc;

    pub static LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);
    pub static PEAK_LIVE_BYTES: AtomicIsize = AtomicIsize::new(0);
    pub static MAX_SINGLE_ALLOC: AtomicUsize = AtomicUsize::new(0);

    impl TrackingAlloc {
        pub fn reset_window() -> isize {
            let current = LIVE_BYTES.load(Ordering::SeqCst);
            PEAK_LIVE_BYTES.store(current, Ordering::SeqCst);
            MAX_SINGLE_ALLOC.store(0, Ordering::SeqCst);
            current
        }

        fn record_add(size: usize) {
            MAX_SINGLE_ALLOC.fetch_max(size, Ordering::Relaxed);
            let delta = isize::try_from(size).unwrap_or(isize::MAX);
            let prev = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed);
            PEAK_LIVE_BYTES.fetch_max(prev.saturating_add(delta), Ordering::Relaxed);
        }

        fn record_sub(size: usize) {
            let delta = isize::try_from(size).unwrap_or(isize::MAX);
            LIVE_BYTES.fetch_sub(delta, Ordering::Relaxed);
        }
    }

    unsafe impl GlobalAlloc for TrackingAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                Self::record_add(layout.size());
            }
            ptr
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let ptr = unsafe { System.alloc_zeroed(layout) };
            if !ptr.is_null() {
                Self::record_add(layout.size());
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) };
            Self::record_sub(layout.size());
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
            if !new_ptr.is_null() {
                MAX_SINGLE_ALLOC.fetch_max(new_size, Ordering::Relaxed);
                if new_size >= layout.size() {
                    Self::record_add(new_size - layout.size());
                } else {
                    Self::record_sub(layout.size() - new_size);
                }
            }
            new_ptr
        }
    }

    #[global_allocator]
    static ALLOC: TrackingAlloc = TrackingAlloc;
}

#[cfg(unix)]
mod unix_streaming {
    use super::alloc_tracker::{TrackingAlloc, MAX_SINGLE_ALLOC, PEAK_LIVE_BYTES};
    use std::path::{Path, PathBuf};
    use std::process::{Command as ProcessCommand, Stdio};
    use std::sync::atomic::Ordering;

    use minicbor::data::Tag;
    use pallas_network::miniprotocols::localstate::queries_v16::{self, BlockQuery, LedgerQuery, Request};
    use pallas_network::miniprotocols::localstate::Message;
    use pallas_network::miniprotocols::localtxsubmission::SMaybe;
    use pallas_network::miniprotocols::{handshake, MAINNET_MAGIC, PROTOCOL_N2C_HANDSHAKE, PROTOCOL_N2C_STATE_QUERY};
    use pallas_network::multiplexer::{Bearer, ChannelBuffer, Plexer, MAX_SEGMENT_PAYLOAD_LENGTH};
    use tokio::net::UnixListener;

    const SERVER_SOCKET_ENV: &str = "CNCLI_SNAPSHOT_STREAM_BENCH_SOCKET";
    const TARGET_SEGMENTS: usize = 4_720;
    const MAX_PORTABLE_SUN_PATH_LEN: usize = 100;
    const MAX_SOCKET_DIR_LEN: usize = 75;

    fn create_unix_socket_dir(prefix: &str) -> PathBuf {
        let uuid_hex = uuid::Uuid::now_v7().simple().to_string();
        let dir_name = format!("{prefix}-{}", &uuid_hex[16..]);
        let candidate = std::env::temp_dir().join(&dir_name);
        let dir = if candidate.as_os_str().len() <= MAX_SOCKET_DIR_LEN {
            candidate
        } else {
            PathBuf::from("/tmp").join(&dir_name)
        };
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    // 68-byte deterministic CBOR map entry: `[bytes(32), u8(0)] => [bytes(29), u32(1_000_000)]`
    // 0x82 0x58 0x20 <32B> 0x00  0x82 0x58 0x1d <29B> 0x1a 0x00 0x0f 0x42 0x40
    // = 1 + 2 + 32 + 1 + 1 + 2 + 29 + 5 = 73 bytes!
    fn encode_utxo_entry(index: u32, out: &mut [u8; 73]) {
        out[0] = 0x82;
        out[1] = 0x58;
        out[2] = 0x20;
        out[3..7].copy_from_slice(&index.to_be_bytes());
        out[7..35].fill(0xaa);
        out[35] = 0x00;
        out[36] = 0x82;
        out[37] = 0x58;
        out[38] = 0x1d;
        out[39] = 0x61;
        out[40..68].fill(0xbb);
        out[68..73].copy_from_slice(&[0x1a, 0x00, 0x0f, 0x42, 0x40]);
    }

    fn build_nes_prefix_before_utxo_entries(utxo_count: u32, pad_bytes: usize) -> Vec<u8> {
        let mut e = minicbor::Encoder::new(Vec::new());
        // NewEpochState: array(7)
        e.array(7).unwrap();
        e.u64(520).unwrap();
        e.map(0).unwrap();
        e.map(0).unwrap();
        // EpochState: array(4) -> [AccountState, LedgerState, SnapShots, NonMyopic]
        e.array(4).unwrap();
        // AccountState
        e.array(2).unwrap().u64(10_000_000).unwrap().u64(20_000_000).unwrap();
        // LedgerState: array(2) -> [CertState_pad, UTxO_map]
        e.array(2).unwrap();
        e.bytes(&vec![0x42u8; pad_bytes]).unwrap();
        // UTxO map header with `utxo_count` entries (followed on the wire by `utxo_count * 73` bytes)
        e.map(u64::from(utxo_count)).unwrap();
        e.into_writer()
    }

    fn build_nes_suffix_after_utxo_entries() -> Vec<u8> {
        let mut e = minicbor::Encoder::new(Vec::new());
        // SnapShots: array(4) -> [mark, set, go, feeSS]
        e.array(4).unwrap();
        for (snap_idx, base) in [(1u8, 1_500_000u64), (2u8, 2_500_000u64), (3u8, 3_500_000u64)] {
            e.array(3).unwrap();
            // ssStake: 2 delegators
            e.map(2).unwrap();
            e.array(2)
                .unwrap()
                .u8(0)
                .unwrap()
                .bytes(&[snap_idx; 28])
                .unwrap()
                .u64(base)
                .unwrap();
            e.array(2)
                .unwrap()
                .u8(0)
                .unwrap()
                .bytes(&[snap_idx + 10; 28])
                .unwrap()
                .u64(base * 3)
                .unwrap();
            // ssDelegations: 2 delegations to 2 pools
            e.map(2).unwrap();
            e.array(2)
                .unwrap()
                .u8(0)
                .unwrap()
                .bytes(&[snap_idx; 28])
                .unwrap()
                .bytes(&[0xaa; 28])
                .unwrap();
            e.array(2)
                .unwrap()
                .u8(0)
                .unwrap()
                .bytes(&[snap_idx + 10; 28])
                .unwrap()
                .bytes(&[0xbb; 28])
                .unwrap();
            // ssPoolParams
            e.map(0).unwrap();
        }
        // feeSS
        e.u64(12_345).unwrap();
        // NonMyopic
        e.u64(0).unwrap();
        // nesRu, nesPd, stashedAVVMAddresses
        e.u64(0).unwrap().u64(0).unwrap().u64(0).unwrap();
        e.into_writer()
    }

    fn build_outer_result_header(nes_len: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(16);
        let mut e = minicbor::Encoder::new(&mut out);
        // Message::Result([Tag24(Bytes(nes_len))])
        e.array(2).unwrap().u16(4).unwrap();
        e.array(1).unwrap().tag(Tag::new(24)).unwrap();
        // Definite-length CBOR byte string header for `nes_len`
        assert!(nes_len <= u64::from(u32::MAX));
        out.push(0x5a);
        out.extend_from_slice(&(nes_len as u32).to_be_bytes());
        out
    }

    async fn serve_streaming_benchmark_socket(socket_path: &Path) {
        assert!(
            socket_path.as_os_str().len() < MAX_PORTABLE_SUN_PATH_LEN,
            "Unix socket path ({} bytes) exceeds portable SUN_LEN budget: {}",
            socket_path.as_os_str().len(),
            socket_path.display()
        );
        let listener = UnixListener::bind(socket_path).unwrap();

        // Target exactly 4,720 segments of 65,535 bytes = 309,325,200 wire bytes (~294.995 MiB;
        // 4,719 full segments + 1 short segment = 294.96 MiB = 309,289,920 bytes).
        let total_wire_target: usize = 309_289_920; // 294.96185 MiB -> 4,720 segments (4,719 * 65,535 + 30,255)
        assert_eq!(total_wire_target.div_ceil(MAX_SEGMENT_PAYLOAD_LENGTH), TARGET_SEGMENTS);

        let suffix = build_nes_suffix_after_utxo_entries();
        let utxo_count: u32 = 4_236_000; // 4,236,000 * 73 = 309,228,000 bytes of structured UTxO map entries
        let utxo_bytes = (utxo_count as usize) * 73;

        // Compute exact pad_bytes so outer_header + prefix + utxo_bytes + suffix == total_wire_target
        let probe_prefix = build_nes_prefix_before_utxo_entries(utxo_count, 1_000);
        let probe_nes_len = probe_prefix.len() + utxo_bytes + suffix.len();
        let outer_hdr_len = build_outer_result_header(probe_nes_len as u64).len();
        let pad_bytes = 1_000 + total_wire_target - (outer_hdr_len + probe_nes_len);
        let prefix = build_nes_prefix_before_utxo_entries(utxo_count, pad_bytes);
        let nes_len = prefix.len() + utxo_bytes + suffix.len();
        let outer_header = build_outer_result_header(nes_len as u64);
        assert_eq!(outer_header.len() + nes_len, total_wire_target);

        // Serve 2 streaming DebugNewEpochState connections: 1 for `snapshot`, and 1 for
        // `pool-stake` after rejecting its initial `GetStakeSnapshots` probe as a legacy peer.
        let mut streamed = 0usize;
        while streamed < 2 {
            let (bearer, _) = Bearer::accept_unix(&listener).await.unwrap();
            let mut plexer = Plexer::new(bearer);
            let hs_ch = plexer.subscribe_server(PROTOCOL_N2C_HANDSHAKE);
            let sq_ch = plexer.subscribe_server(PROTOCOL_N2C_STATE_QUERY);
            let running = plexer.spawn();

            let mut hs = handshake::N2CServer::new(hs_ch);
            hs.handshake_negotiated(handshake::n2c::VersionTable::v10_and_above(MAINNET_MAGIC))
                .await
                .unwrap()
                .expect("handshake accepted");

            let mut sq_buf = ChannelBuffer::new(sq_ch);
            match sq_buf.recv_full_msg::<Message>().await.unwrap() {
                Message::Acquire(None) => sq_buf.send_msg_chunks(&Message::Acquired).await.unwrap(),
                other => panic!("expected Acquire(None), got {other:?}"),
            }
            match sq_buf.recv_full_msg::<Message>().await.unwrap() {
                Message::Query(_) => {
                    sq_buf
                        .send_msg_chunks(&Message::Result(queries_v16::Proposals::from_encode(6u16)))
                        .await
                        .unwrap();
                }
                other => panic!("expected GetCurrentEra query, got {other:?}"),
            }
            match sq_buf.recv_full_msg::<Message>().await.unwrap() {
                Message::Query(query_cbor) => {
                    let req: Request = query_cbor.into_decode().unwrap();
                    if req
                        == Request::LedgerQuery(LedgerQuery::BlockQuery(6, BlockQuery::GetStakeSnapshots(SMaybe::None)))
                    {
                        let err_cbor = minicbor::to_vec(Vec::<u8>::new()).unwrap();
                        sq_buf
                            .send_msg_chunks(&Message::Result(queries_v16::Proposals::from(err_cbor)))
                            .await
                            .unwrap();
                        assert!(matches!(
                            sq_buf.recv_full_msg::<Message>().await.unwrap(),
                            Message::Release
                        ));
                        assert!(matches!(
                            sq_buf.recv_full_msg::<Message>().await.unwrap(),
                            Message::Done
                        ));
                        running.abort().await;
                        continue;
                    }
                    assert_eq!(
                        req,
                        Request::LedgerQuery(LedgerQuery::BlockQuery(
                            6,
                            BlockQuery::GetCBOR(Box::new(BlockQuery::DebugNewEpochState)),
                        ))
                    );
                }
                other => panic!("expected snapshot query, got {other:?}"),
            }

            let mut sq_raw = sq_buf.unwrap();
            let mut seg = Vec::with_capacity(MAX_SEGMENT_PAYLOAD_LENGTH);
            let mut segments_sent = 0usize;

            let push_bytes = |seg: &mut Vec<u8>, mut src: &[u8], out_queue: &mut Vec<Vec<u8>>| {
                while !src.is_empty() {
                    let space = MAX_SEGMENT_PAYLOAD_LENGTH - seg.len();
                    let take = space.min(src.len());
                    seg.extend_from_slice(&src[..take]);
                    src = &src[take..];
                    if seg.len() == MAX_SEGMENT_PAYLOAD_LENGTH {
                        out_queue.push(std::mem::replace(seg, Vec::with_capacity(MAX_SEGMENT_PAYLOAD_LENGTH)));
                    }
                }
            };

            let mut ready = Vec::new();
            push_bytes(&mut seg, &outer_header, &mut ready);
            push_bytes(&mut seg, &prefix, &mut ready);
            for chunk in ready.drain(..) {
                sq_raw.enqueue_chunk(chunk).await.unwrap();
                segments_sent += 1;
            }

            let mut entry_buf = [0u8; 73];
            for idx in 0..utxo_count {
                encode_utxo_entry(idx, &mut entry_buf);
                push_bytes(&mut seg, &entry_buf, &mut ready);
                for chunk in ready.drain(..) {
                    sq_raw.enqueue_chunk(chunk).await.unwrap();
                    segments_sent += 1;
                }
            }

            push_bytes(&mut seg, &suffix, &mut ready);
            for chunk in ready.drain(..) {
                sq_raw.enqueue_chunk(chunk).await.unwrap();
                segments_sent += 1;
            }
            if !seg.is_empty() {
                sq_raw.enqueue_chunk(seg).await.unwrap();
                segments_sent += 1;
            }
            assert_eq!(segments_sent, TARGET_SEGMENTS);

            let mut sq_end = ChannelBuffer::new(sq_raw);
            assert!(matches!(
                sq_end.recv_full_msg::<Message>().await.unwrap(),
                Message::Release
            ));
            assert!(matches!(
                sq_end.recv_full_msg::<Message>().await.unwrap(),
                Message::Done
            ));
            running.abort().await;
            streamed += 1;
        }
    }

    #[tokio::test]
    async fn helper_n2c_benchmark_server_entrypoint() {
        let Ok(sock) = std::env::var(SERVER_SOCKET_ENV) else {
            return;
        };
        serve_streaming_benchmark_socket(Path::new(&sock)).await;
    }

    #[tokio::test]
    async fn streams_294_96_mib_across_4720_segments_under_16_mib_live_heap() {
        if std::env::var(SERVER_SOCKET_ENV).is_ok() {
            return;
        }

        let dir = create_unix_socket_dir("cncli-b295");
        let socket_path = dir.join("node.sock");
        let snapshot_csv = dir.join("set.csv");
        let pool_csv = dir.join("pool-set.csv");

        let mut server_proc = ProcessCommand::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "unix_streaming::helper_n2c_benchmark_server_entrypoint",
                "--nocapture",
            ])
            .env(SERVER_SOCKET_ENV, &socket_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        // Wait until the child server binds its Unix domain socket
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !socket_path.exists() {
            if let Some(status) = server_proc.try_wait().unwrap() {
                let out = server_proc.wait_with_output().unwrap();
                panic!(
                    "benchmark N2C server exited early ({status}): stderr={}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for server socket"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // 1. Measure `cncli snapshot` (`set`) across 294.96 MiB (4,720 segments)
        let baseline_live = TrackingAlloc::reset_window();
        cncli::start(&cncli::Command::Snapshot {
            socket_path: PathBuf::from(&socket_path),
            network_magic: MAINNET_MAGIC,
            name: "set".to_string(),
            network_id: 1,
            stake_prefix: "stake".to_string(),
            output_file: snapshot_csv.to_str().unwrap().to_string(),
        })
        .await
        .unwrap();
        let snapshot_peak_abs = PEAK_LIVE_BYTES.load(Ordering::SeqCst).max(0) as usize;
        let snapshot_peak_delta = snapshot_peak_abs.saturating_sub(baseline_live.max(0) as usize);
        let snapshot_max_alloc = MAX_SINGLE_ALLOC.load(Ordering::SeqCst);
        eprintln!(
            "294.96 MiB snapshot (4,720 segments): peak_live={} B ({:.2} MiB), delta={} B ({:.2} MiB), max_single_alloc={} B",
            snapshot_peak_abs,
            snapshot_peak_abs as f64 / (1024.0 * 1024.0),
            snapshot_peak_delta,
            snapshot_peak_delta as f64 / (1024.0 * 1024.0),
            snapshot_max_alloc
        );

        assert!(
            snapshot_peak_abs < 16 * 1024 * 1024,
            "expected peak live heap < 16 MiB at 294.96 MiB, got {} bytes ({:.2} MiB)",
            snapshot_peak_abs,
            snapshot_peak_abs as f64 / (1024.0 * 1024.0)
        );
        assert!(
            snapshot_max_alloc <= 128 * 1024,
            "expected zero full-ledger Vec<u8> allocations (<= 128 KiB max single alloc), got {} bytes",
            snapshot_max_alloc
        );

        let stake_lines: Vec<String> = std::fs::read_to_string(&snapshot_csv)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(stake_lines.len(), 2);
        assert!(stake_lines[0].starts_with("stake1") && stake_lines[0].ends_with(",2500000,"));
        assert!(stake_lines[1].starts_with("stake1") && stake_lines[1].ends_with(",7500000,"));

        // 2. Measure `cncli pool-stake` (`set`) across 294.96 MiB (4,720 segments)
        let _ = TrackingAlloc::reset_window();
        cncli::start(&cncli::Command::PoolStake {
            socket_path: PathBuf::from(&socket_path),
            network_magic: MAINNET_MAGIC,
            name: "set".to_string(),
            network_id: 1,
            output_file: pool_csv.to_str().unwrap().to_string(),
        })
        .await
        .unwrap();
        let pool_max_alloc = MAX_SINGLE_ALLOC.load(Ordering::SeqCst);
        assert!(
            pool_max_alloc <= 128 * 1024,
            "expected zero full-ledger Vec<u8> allocations in pool-stake, got {} bytes",
            pool_max_alloc
        );

        let expected_pool_csv = format!(
            "{},7500000,10000000,\n{},2500000,10000000,\n",
            "bb".repeat(28),
            "aa".repeat(28),
        );
        assert_eq!(std::fs::read_to_string(&pool_csv).unwrap(), expected_pool_csv);

        let server_output = server_proc.wait_with_output().unwrap();
        assert!(
            server_output.status.success(),
            "server stderr={}",
            String::from_utf8_lossy(&server_output.stderr)
        );

        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn snapshot_and_pool_stake_reject_invalid_arguments_before_io() {
    let missing_socket = std::path::PathBuf::from("/nonexistent/cncli-test-missing.sock");
    let err = cncli::start(&cncli::Command::Snapshot {
        socket_path: missing_socket.clone(),
        network_magic: 764824073,
        name: "unknown".to_string(),
        network_id: 1,
        stake_prefix: "stake".to_string(),
        output_file: "unused.csv".to_string(),
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("Unknown snapshot name"), "err={err}");

    let err = cncli::start(&cncli::Command::PoolStake {
        socket_path: missing_socket,
        network_magic: 764824073,
        name: "unknown".to_string(),
        network_id: 1,
        output_file: "unused.csv".to_string(),
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("Unknown snapshot name"), "err={err}");
}
