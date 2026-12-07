use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pallas_network::facades::{KeepAliveHandle, KeepAliveLoop, PeerServer, DEFAULT_HANDSHAKE_TIMEOUT};
use pallas_network::miniprotocols::chainsync::{ClientRequest, HeaderContent, N2NServer, Tip};
use pallas_network::miniprotocols::{Point, MAINNET_MAGIC};
use pallas_network::multiplexer::RunningPlexer;
use pallas_traverse::MultiEraHeader;
use serde_json::Value;
use tokio::net::TcpListener;

const LIMIT: Duration = Duration::from_secs(20);

struct FixtureDir(PathBuf);
impl FixtureDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("cncli-outcomes-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// Every child is reaped even when a protocol assertion or deadline fails.
struct Process(Option<Child>);
impl Process {
    fn spawn(command: &mut Command) -> Self {
        Self(Some(command.spawn().unwrap()))
    }
    async fn output(mut self) -> Output {
        let deadline = Instant::now() + LIMIT;
        loop {
            if self.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                return self.0.take().unwrap().wait_with_output().unwrap();
            }
            assert!(Instant::now() < deadline, "CLI exceeded harness deadline");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    fn stop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            child.wait().unwrap();
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
    }
}

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cncli"));
    command
        .env("RUST_LOG", "error")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}
async fn run(args: &[&str]) -> Output {
    Process::spawn(cli().args(args)).output().await
}

fn resolve_git_dirs(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = root
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|path| path.exists())?;
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let contents = fs::read_to_string(&dot_git).ok()?;
        let raw = contents.lines().next()?.strip_prefix("gitdir:")?.trim();
        if raw.is_empty() {
            return None;
        }
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            dot_git.parent()?.join(path)
        }
    };
    if !git_dir.is_dir() {
        return None;
    }
    let common_dir = fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .and_then(|contents| {
            let raw = contents.lines().next()?.trim();
            (!raw.is_empty()).then(|| {
                let path = PathBuf::from(raw);
                if path.is_absolute() {
                    path
                } else {
                    git_dir.join(path)
                }
            })
        })
        .filter(|path| path.is_dir())
        .unwrap_or_else(|| git_dir.clone());
    Some((git_dir, common_dir))
}

fn lookup_packed_ref(packed_refs_path: &Path, ref_name: &str) -> Option<String> {
    let contents = fs::read_to_string(packed_refs_path).ok()?;
    let mut matched_oid: Option<String> = None;
    for line in contents.lines() {
        let line = line.trim();
        if let Some(peeled) = line.strip_prefix('^') {
            if matched_oid.is_some() {
                let peeled = peeled.trim();
                if peeled.len() >= 7 && peeled.chars().all(|ch| ch.is_ascii_hexdigit()) {
                    return Some(peeled.to_ascii_lowercase());
                }
            }
            continue;
        }
        if matched_oid.is_some() {
            return matched_oid;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        if let (Some(oid), Some(name), None) = (parts.next(), parts.next(), parts.next()) {
            if name == ref_name && oid.len() >= 7 && oid.chars().all(|ch| ch.is_ascii_hexdigit()) {
                matched_oid = Some(oid.to_ascii_lowercase());
            }
        }
    }
    matched_oid
}

fn resolve_git_head_oid(git_dir: &Path, common_dir: &Path) -> Option<String> {
    let mut current = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    for _ in 0..5 {
        let line = current.lines().next()?.trim();
        if let Some(ref_name) = line.strip_prefix("ref:").map(str::trim) {
            if ref_name.is_empty()
                || !Path::new(ref_name)
                    .components()
                    .all(|component| matches!(component, std::path::Component::Normal(_)))
            {
                return None;
            }
            if let Ok(loose) =
                fs::read_to_string(git_dir.join(ref_name)).or_else(|_| fs::read_to_string(common_dir.join(ref_name)))
            {
                current = loose;
                continue;
            }
            return lookup_packed_ref(&common_dir.join("packed-refs"), ref_name)
                .or_else(|| lookup_packed_ref(&git_dir.join("packed-refs"), ref_name));
        }
        if line.len() >= 7 && line.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Some(line.to_ascii_lowercase());
        }
        return None;
    }
    None
}

#[tokio::test]
async fn version_reports_package_version_and_git_commit() {
    let output = run(&["--version"]).await;
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("--version output must be valid UTF-8");
    let line = stdout.trim_end_matches(['\r', '\n']);
    assert!(!line.contains('\n'), "unexpected multiline --version output: {line:?}");

    let expected_prefix = format!("cncli v{} <", env!("CARGO_PKG_VERSION"));
    let rest = line
        .strip_prefix(&expected_prefix)
        .unwrap_or_else(|| panic!("unexpected --version prefix: {line:?} (expected {expected_prefix:?})"));
    let (short_sha, target_part) = rest
        .split_once("> (")
        .unwrap_or_else(|| panic!("missing '<sha> (<target>)' in --version output: {line:?}"));
    let target = target_part
        .strip_suffix(')')
        .unwrap_or_else(|| panic!("missing closing ')' in --version output: {line:?}"));
    assert!(
        !target.is_empty() && !target.chars().any(char::is_whitespace),
        "invalid target in --version output: {line:?}"
    );

    if let Some((git_dir, common_dir)) = resolve_git_dirs(Path::new(env!("CARGO_MANIFEST_DIR"))) {
        assert_ne!(
            short_sha, "unknown",
            "--version reported unknown commit in git checkout"
        );
        assert!(
            (7..=40).contains(&short_sha.len()) && short_sha.chars().all(|ch| matches!(ch, '0'..='9' | 'a'..='f')),
            "expected lowercase hex commit prefix in --version output, got {short_sha:?}"
        );
        let head_oid =
            resolve_git_head_oid(&git_dir, &common_dir).expect("unable to resolve HEAD commit from .git metadata");
        assert!(
            head_oid.starts_with(short_sha),
            "version commit prefix {short_sha:?} does not match HEAD {head_oid:?}"
        );
    } else {
        assert!(
            short_sha == "unknown"
                || ((7..=40).contains(&short_sha.len())
                    && short_sha.chars().all(|ch| matches!(ch, '0'..='9' | 'a'..='f'))),
            "unexpected commit token without .git metadata: {short_sha:?}"
        );
    }
}
fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "invalid single JSON response: {error}; stdout={}; stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}
fn error(output: &Output) -> Value {
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body = json(output);
    assert_eq!(body["status"], "error");
    assert!(body["errorMessage"].is_string());
    body
}
async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(LIMIT, future)
        .await
        .expect("local peer exceeded harness deadline")
}

#[tokio::test]
async fn configuration_read_and_json_failures_are_command_errors() {
    let dir = FixtureDir::new();
    let config = dir.0.join("pooltool.json");
    for contents in [None, Some("{"), Some("{}"), Some("{\"api_key\":\"test\",\"pools\":[]}")] {
        if let Some(contents) = contents {
            fs::write(&config, contents).unwrap();
        }
        error(
            &run(&[
                "sendtip",
                "--config",
                config.to_str().unwrap(),
                "--cardano-node",
                "unused-node",
            ])
            .await,
        );
    }
    error(
        &run(&[
            "sendtip",
            "--config",
            dir.0.to_str().unwrap(),
            "--cardano-node",
            "unused-node",
        ])
        .await,
    );
}

fn write_node_script(dir: &Path, mode: &str) -> PathBuf {
    fs::write(dir.join("mode"), mode).unwrap();
    let _ = fs::remove_file(dir.join("spawns"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("cardano-node");
        let script = concat!(
            "#!/bin/sh\n",
            "dir=$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd)\n",
            "printf '1\\n' >> \"$dir/spawns\"\n",
            "mode=$(cat \"$dir/mode\")\n",
            "case \"$mode\" in\n",
            "  ok) printf 'cardano-node 10.1.0 linux\\ngit rev abcdef012345\\n' ;;\n",
            "  bad) printf 'unrecognized\\n' ;;\n",
            "  exit) exit 1 ;;\n",
            "  timeout) exec sleep 10 ;;\n",
            "  *) exit 2 ;;\n",
            "esac\n",
        );
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }
    #[cfg(windows)]
    {
        let path = dir.join("cardano-node.cmd");
        let script = concat!(
            "@echo off\r\n",
            "echo 1>>\"%~dp0spawns\"\r\n",
            "set /p mode=<\"%~dp0mode\"\r\n",
            "if \"%mode%\"==\"ok\" (\r\n",
            "  echo cardano-node 10.1.0 windows\r\n",
            "  echo git rev abcdef012345\r\n",
            "  exit /b 0\r\n",
            ")\r\n",
            "if \"%mode%\"==\"bad\" (\r\n",
            "  echo unrecognized\r\n",
            "  exit /b 0\r\n",
            ")\r\n",
            "if \"%mode%\"==\"exit\" exit /b 1\r\n",
            "if \"%mode%\"==\"timeout\" ping -n 11 127.0.0.1 >nul\r\n",
        );
        fs::write(&path, script).unwrap();
        path
    }
}

fn spawn_count(dir: &Path) -> usize {
    fs::read_to_string(dir.join("spawns"))
        .map(|contents| contents.lines().count())
        .unwrap_or(0)
}

#[tokio::test]
async fn sendtip_validates_node_version_once_before_opening_peer_sessions() {
    let dir = FixtureDir::new();
    let listeners = [
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
    ];
    let config = dir.0.join("pooltool.json");
    let pools: Vec<Value> = listeners
        .iter()
        .enumerate()
        .map(|(idx, listener)| {
            serde_json::json!({
                "name": format!("POOL{idx}"),
                "pool_id": format!("{:056x}", idx + 1),
                "host": "127.0.0.1",
                "port": listener.local_addr().unwrap().port(),
            })
        })
        .collect();
    fs::write(
        &config,
        serde_json::to_vec(&serde_json::json!({
            "api_key": "test-api-key",
            "pools": pools,
        }))
        .unwrap(),
    )
    .unwrap();

    for mode in ["bad", "exit", "timeout"] {
        let node = write_node_script(&dir.0, mode);
        let child = Process::spawn(cli().args([
            "sendtip",
            "--config",
            config.to_str().unwrap(),
            "--cardano-node",
            node.to_str().unwrap(),
        ]));
        tokio::select! {
            biased;
            accepted = listeners[0].accept() => panic!("peer 0 accepted connection on {mode}: {accepted:?}"),
            accepted = listeners[1].accept() => panic!("peer 1 accepted connection on {mode}: {accepted:?}"),
            accepted = listeners[2].accept() => panic!("peer 2 accepted connection on {mode}: {accepted:?}"),
            output = child.output() => { error(&output); }
        }
        assert_eq!(spawn_count(&dir.0), 1, "expected 1 version check on {mode}");
    }

    let node = write_node_script(&dir.0, "ok");
    let mut child = Process::spawn(cli().args([
        "sendtip",
        "--config",
        config.to_str().unwrap(),
        "--cardano-node",
        node.to_str().unwrap(),
    ]));
    let (peer0, peer1, peer2) = tokio::join!(
        Peer::accept(&listeners[0]),
        Peer::accept(&listeners[1]),
        Peer::accept(&listeners[2]),
    );
    assert_eq!(spawn_count(&dir.0), 1);
    child.stop();
    peer0.close().await;
    peer1.close().await;
    peer2.close().await;
}

fn ping(port: u16) -> Process {
    Process::spawn(cli().args([
        "ping",
        "--host",
        "127.0.0.1",
        "--port",
        &port.to_string(),
        "--timeout-seconds",
        "1",
    ]))
}

#[tokio::test]
async fn refused_and_silent_ping_obey_whole_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let body = error(&ping(port).output().await);
    assert_eq!(body["host"], "127.0.0.1");
    assert_eq!(body["port"], port);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let started = Instant::now();
    let child = ping(listener.local_addr().unwrap().port());
    let (_silent_connection, _) = bounded(listener.accept()).await.unwrap();
    let body = error(&child.output().await);
    assert_eq!(body["host"], "127.0.0.1");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "timeout did not cover handshake"
    );
}

#[tokio::test]
async fn accepted_and_rejected_ping_use_real_handshake() {
    for accepted in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let child = ping(port);
        let peer = bounded(PeerServer::accept_with_timeout(
            &listener,
            if accepted { MAINNET_MAGIC } else { MAINNET_MAGIC + 1 },
            DEFAULT_HANDSHAKE_TIMEOUT,
        ))
        .await;
        let output = child.output().await;
        if accepted {
            let peer = peer.unwrap();
            assert!(output.status.success());
            let body = json(&output);
            assert_eq!(body["status"], "ok");
            assert_eq!(body["host"], "127.0.0.1");
            assert_eq!(body["port"], port);
            peer.abort().await;
        } else {
            assert!(peer.is_err());
            error(&output);
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn closed_stdout_before_launch_is_exit_one_not_panic() {
    use std::os::fd::{FromRawFd, OwnedFd};
    unsafe extern "C" {
        fn pipe(fds: *mut std::ffi::c_int) -> std::ffi::c_int;
    }
    let closed_writer = || {
        let mut fds = [-1; 2];
        // Closing the reader before spawn makes writes fail without a race.
        assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
        let reader = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let writer = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        drop(reader);
        Stdio::from(writer)
    };
    for args in [
        vec!["challenge", "--domain", "example.test"],
        vec![
            "sendtip",
            "--config",
            "/dev/null/missing-config",
            "--cardano-node",
            "/dev/null/missing-node",
        ],
    ] {
        for close_stderr in [false, true] {
            let mut command = cli();
            command.args(&args).stdout(closed_writer());
            if close_stderr {
                command.stderr(closed_writer());
            }
            let output = Process::spawn(&mut command).output().await;
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
            assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked"));
        }
    }
}

fn sync(db: &Path, port: u16, redb: bool, no_service: bool) -> Process {
    let mut command = cli();
    command.args([
        "sync",
        "--db",
        db.to_str().unwrap(),
        "--host",
        "127.0.0.1",
        "--port",
        &port.to_string(),
        "--shelley-genesis-hash",
        &"00".repeat(32),
    ]);
    if redb {
        command.arg("--use-redb");
    }
    if no_service {
        command.arg("--no-service");
    }
    Process::spawn(&mut command)
}

#[tokio::test]
async fn no_service_returns_first_connection_failure() {
    let dir = FixtureDir::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    for redb in [false, true] {
        error(
            &sync(
                &dir.0.join(if redb { "failed.redb" } else { "failed.db" }),
                port,
                redb,
                true,
            )
            .output()
            .await,
        );
    }
}

#[tokio::test]
async fn no_service_does_not_reconnect_after_handshake_transport_failure() {
    let dir = FixtureDir::new();
    for redb in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let process = sync(
            &dir.0.join(if redb { "disconnected.redb" } else { "disconnected.db" }),
            listener.local_addr().unwrap().port(),
            redb,
            true,
        );
        // Fail the first handshake while retaining the listener to observe retries.
        let (stream, _) = bounded(listener.accept()).await.unwrap();
        drop(stream);
        tokio::select! {
            biased;
            retry = listener.accept() => panic!("no-service reconnected after transport failure: {retry:?}"),
            output = process.output() => { error(&output); }
        }
    }
}

#[derive(Clone)]
struct Header {
    content: HeaderContent,
    point: Point,
    hash: String,
    number: u64,
    slot: u64,
}
fn header(number: u64, slot: u64, previous: &[u8]) -> Header {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(2)
        .unwrap()
        .array(15)
        .unwrap()
        .u64(number)
        .unwrap()
        .u64(slot)
        .unwrap()
        .bytes(previous)
        .unwrap();
    e.bytes(&[11; 32]).unwrap().bytes(&[12; 32]).unwrap();
    for marker in [number as u8, (number + 10) as u8] {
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
    let hash = MultiEraHeader::decode(1, None, &cbor).unwrap().hash();
    Header {
        content: HeaderContent {
            variant: 1,
            byron_prefix: None,
            cbor,
        },
        point: Point::Specific(slot, hash.to_vec()),
        hash: hex::encode(hash),
        number,
        slot,
    }
}
fn chain() -> [Header; 3] {
    let a = header(1, 10, &[0; 32]);
    let b = header(2, 20, &hex::decode(&a.hash).unwrap());
    let c = header(3, 100, &hex::decode(&b.hash).unwrap());
    [a, b, c]
}

struct Peer {
    chain: N2NServer,
    plexer: RunningPlexer,
    keepalive: KeepAliveHandle,
}
impl Peer {
    async fn accept(listener: &TcpListener) -> Self {
        let peer = bounded(PeerServer::accept_with_timeout(
            listener,
            MAINNET_MAGIC,
            DEFAULT_HANDSHAKE_TIMEOUT,
        ))
        .await
        .unwrap();
        Self {
            chain: peer.chainsync,
            plexer: peer.plexer,
            keepalive: KeepAliveLoop::server(peer.keepalive).spawn(),
        }
    }
    async fn intersect(&mut self, point: Point, tip: Tip) -> Vec<Point> {
        let points = match bounded(self.chain.recv_while_idle()).await.unwrap() {
            Some(ClientRequest::Intersect(points)) => points,
            other => panic!("expected intersection, got {other:?}"),
        };
        assert!(points.contains(&point), "peer selected an unproposed intersection");
        bounded(self.chain.send_intersect_found(point, tip)).await.unwrap();
        points
    }
    async fn next(&mut self) {
        assert!(matches!(
            bounded(self.chain.recv_while_idle()).await.unwrap(),
            Some(ClientRequest::RequestNext)
        ));
    }
    async fn forward(&mut self, header: &Header, tip: &Tip) {
        self.next().await;
        bounded(self.chain.send_roll_forward(header.content.clone(), tip.clone()))
            .await
            .unwrap();
    }
    async fn close(self) {
        self.keepalive.abort();
        let _ = self.keepalive.await;
        self.plexer.abort().await;
    }
}

async fn validate(db: &Path, header: &Header, status: &str) {
    let output = run(&["validate", "--db", db.to_str().unwrap(), "--hash", &header.hash]).await;
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let body = json(&output);
    assert_eq!(body["status"], status);
    assert_eq!(body["hash"], header.hash);
    assert_eq!(body["block_number"], header.number.to_string());
    assert_eq!(body["slot_number"], header.slot.to_string());
}

async fn seed(db: &Path, redb: bool, headers: &[Header; 3]) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let child = sync(db, listener.local_addr().unwrap().port(), redb, true);
    let mut peer = Peer::accept(&listener).await;
    let tip = Tip(headers[2].point.clone(), 3);
    peer.intersect(Point::Origin, tip.clone()).await;
    for header in headers {
        peer.forward(header, &tip).await;
    }
    assert!(
        bounded(peer.chain.recv_while_idle()).await.unwrap().is_none(),
        "newly reached tip must send Done"
    );
    let output = child.output().await;
    assert!(
        output.status.success(),
        "stdout={}; stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    peer.close().await;
    for header in headers {
        validate(db, header, "ok").await;
    }
}

#[tokio::test]
async fn sqlite_v4_upgrade_preserves_status_freshness() {
    let dir = FixtureDir::new();
    let db_path = dir.0.join("status.db");
    let headers = chain();
    seed(&db_path, false, &headers).await;
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_chain_slot_number ON chain(slot_number);
             CREATE INDEX IF NOT EXISTS idx_chain_orphaned_slot_number_681 ON chain(orphaned, slot_number);
             DROP INDEX IF EXISTS idx_chain_orphaned_slot_number;
             DROP INDEX IF EXISTS idx_chain_orphaned_block_number;
             DROP INDEX IF EXISTS idx_chain_active_intersect;
             UPDATE db_version SET version = 4;",
        )
        .unwrap();

    let byron = dir.0.join("byron.json");
    let shelley = dir.0.join("shelley.json");
    fs::write(
        &shelley,
        r#"{"activeSlotsCoeff":0.05,"networkMagic":42,"slotLength":1,"epochLength":1000}"#,
    )
    .unwrap();
    let write_byron = |age| {
        let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() - headers[2].slot - age;
        fs::write(
            &byron,
            serde_json::to_vec(&serde_json::json!({
                "startTime": start,
                "protocolConsts": {"k": 1},
                "blockVersionData": {"slotDuration": "1000"}
            }))
            .unwrap(),
        )
        .unwrap();
    };
    let args = [
        "status",
        "--db",
        db_path.to_str().unwrap(),
        "--byron-genesis",
        byron.to_str().unwrap(),
        "--shelley-genesis",
        shelley.to_str().unwrap(),
        "--shelley-transition-epoch",
        "0",
    ];
    for _ in 0..2 {
        write_byron(10);
        let output = run(&args).await;
        assert!(
            output.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(json(&output), serde_json::json!({"status": "ok"}));
        let db = rusqlite::Connection::open(&db_path).unwrap();
        assert_eq!(
            db.query_row::<i64, _, _>("SELECT version FROM db_version", [], |row| row.get(0))
                .unwrap(),
            7
        );
        let indexes: Vec<String> = db
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'index' AND tbl_name = 'chain' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            indexes,
            [
                "idx_chain_active_intersect",
                "idx_chain_hash",
                "idx_chain_orphaned_slot_number",
            ]
        );
        let hashes: Vec<String> = db
            .prepare("SELECT hash FROM chain ORDER BY block_number")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(hashes.len(), headers.len());
        for (hash, header) in hashes.iter().zip(&headers) {
            assert_eq!(hash, &header.hash);
        }
    }

    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute(
        "INSERT INTO chain (
         block_number, slot_number, hash, prev_hash, eta_v,
         node_vkey, node_vrf_vkey, eta_vrf_0, eta_vrf_1, leader_vrf_0, leader_vrf_1,
         block_size, block_body_hash, pool_opcert, unknown_0, unknown_1, unknown_2,
         protocol_major_version, protocol_minor_version, pool_id, block_vrf_0, block_vrf_1, orphaned)
         SELECT block_number, slot_number + 300, ?1, prev_hash, eta_v,
         node_vkey, node_vrf_vkey, eta_vrf_0, eta_vrf_1, leader_vrf_0, leader_vrf_1,
         block_size, block_body_hash, pool_opcert, unknown_0, unknown_1, unknown_2,
         protocol_major_version, protocol_minor_version, pool_id, block_vrf_0, block_vrf_1, 1
         FROM chain ORDER BY slot_number DESC LIMIT 1",
        ["ff".repeat(32)],
    )
    .unwrap();
    drop(db);
    write_byron(300);
    error(&run(&args).await);
    for mutation in ["UPDATE chain SET orphaned = 1", "DELETE FROM chain"] {
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute(mutation, [])
            .unwrap();
        error(&run(&args).await);
    }
}

#[tokio::test]
async fn newly_reached_tip_is_committed_and_already_at_tip_sends_done() {
    let dir = FixtureDir::new();
    let headers = chain();
    for redb in [false, true] {
        let db = dir.0.join(if redb { "tip.redb" } else { "tip.db" });
        seed(&db, redb, &headers).await;
        if !redb {
            rusqlite::Connection::open(&db)
                .unwrap()
                .execute_batch(
                    "DROP INDEX IF EXISTS idx_chain_orphaned_slot_number;
                     DROP INDEX IF EXISTS idx_chain_orphaned_block_number;
                     DROP INDEX IF EXISTS idx_chain_active_intersect;
                     UPDATE db_version SET version = 4;",
                )
                .unwrap();
        } else {
            let raw = redb::Database::open(&db).unwrap();
            let tx = raw.begin_write().unwrap();
            {
                let active_def: redb::TableDefinition<u64, (u64, [u8; 32])> =
                    redb::TableDefinition::new("chain_active_block_index");
                let version_def: redb::TableDefinition<&str, u16> = redb::TableDefinition::new("version");
                tx.delete_table(active_def).unwrap();
                tx.open_table(version_def).unwrap().insert("version", 1).unwrap();
            }
            tx.commit().unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let child = sync(&db, listener.local_addr().unwrap().port(), redb, true);
        let mut peer = Peer::accept(&listener).await;
        let points = peer
            .intersect(headers[2].point.clone(), Tip(headers[2].point.clone(), 3))
            .await;
        assert_eq!(points.first(), Some(&headers[2].point));
        assert!(
            bounded(peer.chain.recv_while_idle()).await.unwrap().is_none(),
            "already-at-tip must send Done without RequestNext"
        );
        assert!(child.output().await.status.success());
        peer.close().await;
        if !redb {
            let conn = rusqlite::Connection::open(&db).unwrap();
            assert_eq!(
                conn.query_row::<i64, _, _>("SELECT version FROM db_version", [], |row| row.get(0))
                    .unwrap(),
                7
            );
        }
        validate(&db, &headers[2], "ok").await;
    }
}

#[tokio::test]
async fn rollback_is_durable_before_any_replacement_header() {
    let dir = FixtureDir::new();
    let headers = chain();
    for redb in [false, true] {
        let db = dir.0.join(if redb { "rollback.redb" } else { "rollback.db" });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut child = sync(&db, listener.local_addr().unwrap().port(), redb, false);
        let mut peer = Peer::accept(&listener).await;
        let tip = Tip(headers[2].point.clone(), 3);
        peer.intersect(Point::Origin, tip.clone()).await;
        for header in &headers {
            peer.forward(header, &tip).await;
        }
        peer.next().await;
        bounded(peer.chain.send_roll_backward(headers[1].point.clone(), tip))
            .await
            .unwrap();
        // This request proves the rollback callback returned before the peer
        // sends Await; no replacement header can accidentally perform the fix.
        peer.next().await;
        bounded(peer.chain.send_await_reply()).await.unwrap();
        child.stop();
        peer.close().await;
        validate(&db, &headers[0], "ok").await;
        validate(&db, &headers[1], "ok").await;
        validate(&db, &headers[2], "orphaned").await;

        let child = sync(&db, listener.local_addr().unwrap().port(), redb, true);
        let mut peer = Peer::accept(&listener).await;
        let points = peer
            .intersect(headers[1].point.clone(), Tip(headers[1].point.clone(), 2))
            .await;
        assert_eq!(points.first(), Some(&headers[1].point));
        assert!(
            !points.contains(&headers[2].point),
            "orphan proposed as canonical intersection"
        );
        assert!(bounded(peer.chain.recv_while_idle()).await.unwrap().is_none());
        assert!(child.output().await.status.success());
        peer.close().await;
    }
}

#[tokio::test]
async fn reconnect_intersection_orphans_stale_suffix_before_forward_data() {
    let dir = FixtureDir::new();
    let headers = chain();
    for redb in [false, true] {
        let db = dir.0.join(if redb { "reconnect.redb" } else { "reconnect.db" });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut child = sync(&db, listener.local_addr().unwrap().port(), redb, false);
        let mut peer = Peer::accept(&listener).await;
        let tip = Tip(headers[2].point.clone(), 3);
        peer.intersect(Point::Origin, tip.clone()).await;
        for header in &headers {
            peer.forward(header, &tip).await;
        }
        peer.next().await;
        bounded(peer.chain.send_await_reply()).await.unwrap();
        peer.close().await;
        // Same executable reconnects after transport loss, reusing its store.
        let mut peer = Peer::accept(&listener).await;
        let points = peer.intersect(headers[1].point.clone(), tip).await;
        assert_eq!(points.first(), Some(&headers[2].point));
        peer.next().await;
        bounded(peer.chain.send_await_reply()).await.unwrap();
        child.stop();
        peer.close().await;
        validate(&db, &headers[0], "ok").await;
        validate(&db, &headers[1], "ok").await;
        validate(&db, &headers[2], "orphaned").await;
    }
}

#[tokio::test]
async fn cli_version_host_short_flag_and_env_contracts() {
    let version_out = run(&["--version"]).await;
    assert!(version_out.status.success());
    let version_text = String::from_utf8(version_out.stdout).unwrap();
    let version_line = version_text.trim_end();
    let expected_prefix = format!("cncli v{} <", env!("CARGO_PKG_VERSION"));
    assert!(version_line.starts_with(&expected_prefix), "version={version_line}");
    assert!(version_line.ends_with(')'), "version={version_line}");
    assert!(version_line.contains("> ("), "version={version_line}");

    for sub in ["ping", "dump-block", "sync"] {
        let help_out = run(&[sub, "--help"]).await;
        assert!(help_out.status.success(), "{sub} --help failed");
        let help_text = String::from_utf8(help_out.stdout).unwrap();
        assert!(help_text.contains("-h, --host"), "{sub} help={help_text}");
        assert!(help_text.contains("--help"), "{sub} help={help_text}");
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);
    let port_str = closed_port.to_string();

    let ping_body = error(&run(&["ping", "-h", "127.0.0.1", "-p", &port_str, "-t", "1"]).await);
    assert_eq!(ping_body["host"], "127.0.0.1");
    assert_eq!(ping_body["port"], closed_port);

    error(
        &run(&[
            "dump-block",
            "-h",
            "127.0.0.1",
            "-p",
            &port_str,
            "--intersect-slot",
            "1",
            "--intersect-hash",
            "00",
        ])
        .await,
    );

    let dir = FixtureDir::new();
    let sync_db = dir.0.join("host-short.db");
    error(
        &run(&[
            "sync",
            "-h",
            "127.0.0.1",
            "-p",
            &port_str,
            "-d",
            sync_db.to_str().unwrap(),
            "--no-service",
        ])
        .await,
    );

    for args in [
        vec![
            "leaderlog",
            "--byron-genesis",
            "byron.json",
            "--shelley-genesis",
            "shelley.json",
            "--pool-stake",
            "1",
            "--active-stake",
            "10",
            "--pool-id",
            "pool",
            "--pool-vrf-skey",
            "vrf.skey",
        ],
        vec![
            "sendslots",
            "--byron-genesis",
            "byron.json",
            "--shelley-genesis",
            "shelley.json",
        ],
        vec![
            "status",
            "--byron-genesis",
            "byron.json",
            "--shelley-genesis",
            "shelley.json",
        ],
        vec![
            "nonce",
            "--byron-genesis",
            "byron.json",
            "--shelley-genesis",
            "shelley.json",
        ],
    ] {
        let mut cmd = cli();
        cmd.args(&args).env("SHELLEY_TRANS_EPOCH", "not-a-u64");
        let out = Process::spawn(&mut cmd).output().await;
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--shelley-transition-epoch"),
            "subcommand={} stderr={stderr}",
            args[0]
        );
    }

    let status_db = dir.0.join("env-status.db");
    let headers = chain();
    seed(&status_db, false, &headers).await;
    let byron = dir.0.join("byron.json");
    let shelley = dir.0.join("shelley.json");
    let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() - headers[2].slot - 10;
    fs::write(
        &byron,
        serde_json::to_vec(&serde_json::json!({
            "startTime": start,
            "protocolConsts": {"k": 1},
            "blockVersionData": {"slotDuration": "1000"}
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        &shelley,
        r#"{"activeSlotsCoeff":0.05,"networkMagic":42,"slotLength":1,"epochLength":1000}"#,
    )
    .unwrap();
    let mut status_cmd = cli();
    status_cmd
        .args([
            "status",
            "--db",
            status_db.to_str().unwrap(),
            "--byron-genesis",
            byron.to_str().unwrap(),
            "--shelley-genesis",
            shelley.to_str().unwrap(),
        ])
        .env("SHELLEY_TRANS_EPOCH", "0");
    let status_out = Process::spawn(&mut status_cmd).output().await;
    assert!(
        status_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    assert_eq!(json(&status_out), serde_json::json!({"status": "ok"}));

    let mut help_cmd = cli();
    help_cmd
        .args(["sendslots", "--help"])
        .env("OVERRIDE_TIME", "secret-override-timestamp");
    let sendslots_help = Process::spawn(&mut help_cmd).output().await;
    assert!(sendslots_help.status.success());
    let sendslots_help_text = String::from_utf8(sendslots_help.stdout).unwrap();
    assert!(!sendslots_help_text.contains("override-time"));
    assert!(!sendslots_help_text.contains("OVERRIDE_TIME"));
    assert!(!sendslots_help_text.contains("secret-override-timestamp"));
}

#[tokio::test]
async fn pool_stake_cli_preserves_flags_and_validates_name_before_connect() {
    let help_out = run(&["pool-stake", "--help"]).await;
    assert!(help_out.status.success());
    let help_text = String::from_utf8(help_out.stdout).unwrap();
    for flag in [
        "--socket-path",
        "--network-magic",
        "--name",
        "--network-id",
        "--output-file",
    ] {
        assert!(help_text.contains(flag), "missing {flag} in help={help_text}");
    }

    let invalid = error(
        &run(&[
            "pool-stake",
            "--socket-path",
            "/nonexistent/cncli-pool-stake.socket",
            "--network-magic",
            "2",
            "--name",
            "invalid",
            "--network-id",
            "0",
            "--output-file",
            "unused.csv",
        ])
        .await,
    );
    assert!(
        invalid["errorMessage"]
            .as_str()
            .unwrap_or_default()
            .contains("Unknown snapshot name: invalid"),
        "body={invalid}"
    );

    #[cfg(unix)]
    {
        use pallas_network::facades::NodeServer;
        use pallas_network::miniprotocols::localstate::queries_v16::primitives::Bytes;
        use pallas_network::miniprotocols::localstate::queries_v16::{
            BlockQuery, HardForkQuery, LedgerQuery, Request, StakeSnapshots, Stakes,
        };
        use pallas_network::miniprotocols::localstate::ClientQueryRequest;
        use pallas_network::miniprotocols::localtxsubmission::SMaybe;
        use tokio::net::UnixListener;

        let sock_dir = std::env::temp_dir().join(format!("co-{:x}", uuid::Uuid::now_v7().as_u128()));
        fs::create_dir(&sock_dir).unwrap();
        let socket = sock_dir.join("s");
        let output_csv = sock_dir.join("set.csv");
        let listener = UnixListener::bind(&socket).unwrap();

        let child = Process::spawn(cli().args([
            "pool-stake",
            "--socket-path",
            socket.to_str().unwrap(),
            "--network-magic",
            &MAINNET_MAGIC.to_string(),
            "--name",
            "set",
            "--network-id",
            "0",
            "--output-file",
            output_csv.to_str().unwrap(),
        ]));

        let mut server = bounded(NodeServer::accept_with_timeout(
            &listener,
            MAINNET_MAGIC,
            DEFAULT_HANDSHAKE_TIMEOUT,
        ))
        .await
        .unwrap();
        let acquire = bounded(server.statequery().recv_while_idle()).await.unwrap().unwrap();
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
            other => panic!("expected GetCurrentEra, got {other:?}"),
        }
        bounded(server.statequery().send_result(minicbor::to_vec(6u16).unwrap().into()))
            .await
            .unwrap();

        match bounded(server.statequery().recv_while_acquired()).await.unwrap() {
            ClientQueryRequest::Query(cbor) => {
                let req: Request = cbor.into_decode().unwrap();
                assert_eq!(
                    req,
                    Request::LedgerQuery(LedgerQuery::BlockQuery(6, BlockQuery::GetStakeSnapshots(SMaybe::None),))
                );
            }
            other => panic!("expected GetStakeSnapshots, got {other:?}"),
        }

        let snapshots = StakeSnapshots {
            stake_snapshots: vec![
                (
                    Bytes::from(vec![0x01; 28]),
                    Stakes {
                        snapshot_mark_pool: 500,
                        snapshot_set_pool: 0,
                        snapshot_go_pool: 0,
                    },
                ),
                (
                    Bytes::from(vec![0x02; 28]),
                    Stakes {
                        snapshot_mark_pool: 0,
                        snapshot_set_pool: 420,
                        snapshot_go_pool: 0,
                    },
                ),
            ]
            .into(),
            snapshot_stake_mark_total: 500,
            snapshot_stake_set_total: 420,
            snapshot_stake_go_total: 0,
        };
        let payload = minicbor::to_vec(&(snapshots,)).unwrap();
        bounded(server.statequery().send_result(payload.into())).await.unwrap();
        assert!(matches!(
            bounded(server.statequery().recv_while_acquired()).await.unwrap(),
            ClientQueryRequest::Release
        ));
        assert!(bounded(server.statequery().recv_while_idle()).await.unwrap().is_none());
        server.abort().await;

        let out = child.output().await;
        assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(
            fs::read_to_string(&output_csv).unwrap(),
            format!("{},420,420,\n", "02".repeat(28))
        );
        let _ = fs::remove_dir_all(&sock_dir);
    }
}

#[tokio::test]
async fn validate_supports_full_and_partial_hashes_case_rules_and_missing_inputs() {
    let dir = FixtureDir::new();
    let headers = chain();
    for redb in [false, true] {
        let db = dir.0.join(if redb { "validate.redb" } else { "validate.db" });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut child = sync(&db, listener.local_addr().unwrap().port(), redb, false);
        let mut peer = Peer::accept(&listener).await;
        let tip = Tip(headers[2].point.clone(), 3);
        peer.intersect(Point::Origin, tip.clone()).await;
        for header in &headers {
            peer.forward(header, &tip).await;
        }
        peer.next().await;
        bounded(peer.chain.send_roll_backward(headers[1].point.clone(), tip))
            .await
            .unwrap();
        peer.next().await;
        bounded(peer.chain.send_await_reply()).await.unwrap();
        child.stop();
        peer.close().await;

        let db_str = db.to_str().unwrap();

        // Active block: full hash, even prefix, and odd prefix.
        for query in [&headers[1].hash[..], &headers[1].hash[..8], &headers[1].hash[..9]] {
            let output = run(&["validate", "--db", db_str, "--hash", query]).await;
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            let body = json(&output);
            assert_eq!(body["status"], "ok");
            assert_eq!(body["block_number"], headers[1].number.to_string());
            assert_eq!(body["slot_number"], headers[1].slot.to_string());
            assert_eq!(body["hash"], headers[1].hash);
            assert_eq!(body["prev_hash"], headers[0].hash);
            assert!(body["pool_id"].as_str().is_some_and(|s| s.len() == 56));
            assert!(body["leader_vrf"].as_str().is_some_and(|s| !s.is_empty()));
        }

        // Orphaned block: full hash, even prefix, and odd prefix.
        for query in [&headers[2].hash[..], &headers[2].hash[..8], &headers[2].hash[..9]] {
            let output = run(&["validate", "--db", db_str, "--hash", query]).await;
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            let body = json(&output);
            assert_eq!(body["status"], "orphaned");
            assert_eq!(body["block_number"], headers[2].number.to_string());
            assert_eq!(body["slot_number"], headers[2].slot.to_string());
            assert_eq!(body["hash"], headers[2].hash);
            assert_eq!(body["prev_hash"], headers[1].hash);
            assert!(body["pool_id"].as_str().is_some_and(|s| s.len() == 56));
            assert!(body["leader_vrf"].as_str().is_some_and(|s| !s.is_empty()));
        }

        // Uppercase matching is supported in SQLite and rejected as not-found in Redb.
        let upper_full = headers[0].hash.to_ascii_uppercase();
        let upper_out = run(&["validate", "--db", db_str, "--hash", &upper_full]).await;
        if redb {
            let err_body = error(&upper_out);
            assert_eq!(err_body["errorMessage"], "Block not found");
        } else {
            assert!(upper_out.status.success());
            let body = json(&upper_out);
            assert_eq!(body["status"], "ok");
            assert_eq!(body["hash"], headers[0].hash);
        }

        // Missing, non-hex, and overlong 65-char hashes return exit 1 not-found JSON (not clap exit 2).
        let overlong = format!("{}0", headers[0].hash);
        for missing in ["ba53ba11ffffffff", "not-hex!", &overlong] {
            let err_body = error(&run(&["validate", "--db", db_str, "--hash", missing]).await);
            assert_eq!(err_body["errorMessage"], "Block not found");
        }
    }
}
