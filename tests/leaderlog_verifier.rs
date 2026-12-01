use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dashu_int::ops::UnsignedAbs;
use dashu_int::{IBig, UBig};
use pallas_crypto::hash::Hasher;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};

const ROWS: usize = 100_000;
const POOL_ID: &str = "node-parity";
const GOLDEN_TESTS_SHA256: &str = "54da107c827bf9d21484f88bbbe8dc140071d44aa2a6d665113a1dfd26dcad9a";
const GOLDEN_RESULTS_SHA256: &str = "1918c67d0043dc4b03a430eac7c989c5e753c405b7d7e2d4d7cac177da7b1a69";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn resources_dir() -> PathBuf {
    repo_root().join("tests/data/leaderlog")
}

fn freeze_file_path() -> PathBuf {
    repo_root().join("tests/reference/leaderlog/cabal.project.freeze")
}

fn scale_ibig() -> IBig {
    IBig::from(10_u8).pow(34)
}

fn require(condition: bool, message: impl Into<String>) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, String> {
        let path = std::env::temp_dir().join(format!("{prefix}{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&path).map_err(|err| format!("failed to create temp dir {}: {err}", path.display()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VerifierMode {
    VerifyCli,
    Check,
    Refresh,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliConfig {
    mode: VerifierMode,
    ledger_source: Option<PathBuf>,
    oracle: Option<PathBuf>,
    cncli: Option<PathBuf>,
    benchmark: bool,
    max_slots: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedAction {
    Help,
    Run(CliConfig),
}

fn usage_text() -> &'static str {
    "Usage:
  leaderlog_verifier --verify-cli --cncli <PATH> [--max-slots <N>] [--benchmark]
  leaderlog_verifier --check --ledger-source <PATH> --oracle <PATH> [--cncli <PATH>] [--max-slots <N>] [--benchmark]
  leaderlog_verifier --refresh --ledger-source <PATH> --oracle <PATH>

Modes (mutually exclusive, one required):
  --verify-cli           Replay committed node-schedules.json through --cncli without C/Haskell toolchains
  --check                Validate C corpus and Haskell oracle fixtures against committed tests/data/leaderlog
  --refresh              Validate C corpus and regenerate tests/data/leaderlog from the Haskell oracle

Options:
  --cncli <PATH>         Path to built cncli executable
  --max-slots <N>        Only replay schedule fixtures with slotCount <= N
  --benchmark            With --cncli, run 1 warmup + 5 timed runs of each 432000-slot fixture
  --ledger-source <PATH> Path to pinned cardano-ledger checkout (required for --check and --refresh)
  --oracle <PATH>        Path to built jormanager-leaderlog-oracle executable (required for --check and --refresh)
  -h, --help             Print this help message"
}

fn parse_cli_args(args: &[String]) -> Result<ParsedAction, String> {
    let mut verify_cli = false;
    let mut check = false;
    let mut refresh = false;
    let mut ledger_source: Option<PathBuf> = None;
    let mut oracle: Option<PathBuf> = None;
    let mut cncli: Option<PathBuf> = None;
    let mut benchmark = false;
    let mut max_slots: Option<u64> = None;

    let take_value = |flag: &str, iter: &mut std::slice::Iter<'_, String>| -> Result<String, String> {
        iter.next().cloned().ok_or_else(|| format!("missing value for {flag}"))
    };

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(ParsedAction::Help),
            "--verify-cli" => verify_cli = true,
            "--check" => check = true,
            "--refresh" => refresh = true,
            "--benchmark" => benchmark = true,
            "--ledger-source" => {
                ledger_source = Some(PathBuf::from(take_value("--ledger-source", &mut iter)?));
            }
            "--oracle" => {
                oracle = Some(PathBuf::from(take_value("--oracle", &mut iter)?));
            }
            "--cncli" => {
                cncli = Some(PathBuf::from(take_value("--cncli", &mut iter)?));
            }
            "--max-slots" => {
                let raw = take_value("--max-slots", &mut iter)?;
                let parsed = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --max-slots value: {raw}"))?;
                max_slots = Some(parsed);
            }
            _ if arg.starts_with("--ledger-source=") => {
                ledger_source = Some(PathBuf::from(&arg["--ledger-source=".len()..]));
            }
            _ if arg.starts_with("--oracle=") => {
                oracle = Some(PathBuf::from(&arg["--oracle=".len()..]));
            }
            _ if arg.starts_with("--cncli=") => {
                cncli = Some(PathBuf::from(&arg["--cncli=".len()..]));
            }
            _ if arg.starts_with("--max-slots=") => {
                let raw = &arg["--max-slots=".len()..];
                let parsed = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --max-slots value: {raw}"))?;
                max_slots = Some(parsed);
            }
            other => return Err(format!("unrecognized argument: {other}")),
        }
    }

    let mode_count = usize::from(verify_cli) + usize::from(check) + usize::from(refresh);
    require(
        mode_count != 0,
        "one of --verify-cli, --check, or --refresh is required",
    )?;
    require(
        mode_count == 1,
        "--verify-cli, --check, and --refresh are mutually exclusive",
    )?;

    let mode = if verify_cli {
        require(cncli.is_some(), "--verify-cli requires --cncli")?;
        require(
            ledger_source.is_none() && oracle.is_none(),
            "--verify-cli cannot be combined with --ledger-source or --oracle",
        )?;
        VerifierMode::VerifyCli
    } else if check {
        require(ledger_source.is_some(), "--check requires --ledger-source")?;
        require(oracle.is_some(), "--check requires --oracle")?;
        if benchmark {
            require(cncli.is_some(), "--benchmark requires --cncli")?;
        }
        if max_slots.is_some() {
            require(cncli.is_some(), "--max-slots requires --cncli")?;
        }
        VerifierMode::Check
    } else {
        require(ledger_source.is_some(), "--refresh requires --ledger-source")?;
        require(oracle.is_some(), "--refresh requires --oracle")?;
        require(
            cncli.is_none(),
            "--cncli requires --check or --verify-cli so independent checks precede CLI replay",
        )?;
        require(!benchmark, "--benchmark requires --cncli")?;
        require(max_slots.is_none(), "--max-slots cannot be used with --refresh")?;
        VerifierMode::Refresh
    };

    Ok(ParsedAction::Run(CliConfig {
        mode,
        ledger_source,
        oracle,
        cncli,
        benchmark,
        max_slots,
    }))
}

fn is_verifier_flag_invocation(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--verify-cli"
                | "--check"
                | "--refresh"
                | "--ledger-source"
                | "--oracle"
                | "--cncli"
                | "--benchmark"
                | "--max-slots"
                | "-h"
                | "--help"
        ) || arg.starts_with("--ledger-source=")
            || arg.starts_with("--oracle=")
            || arg.starts_with("--cncli=")
            || arg.starts_with("--max-slots=")
    })
}

fn is_integer_lexeme(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn is_decimal_34_lexeme(value: &str) -> bool {
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    let Some((whole, frac)) = unsigned.split_once('.') else {
        return false;
    };
    !whole.is_empty()
        && frac.len() == 34
        && whole.bytes().all(|b| b.is_ascii_digit())
        && frac.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_class(value: &str) -> bool {
    matches!(value, "ABOVE" | "BELOW" | "MAX_REACHED")
}

fn is_bounded_iterations(value: &str, require_digits_only: bool) -> bool {
    if require_digits_only {
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    } else if !is_integer_lexeme(value) {
        return false;
    }
    matches!(value.parse::<i64>(), Ok(n) if (1..=1000).contains(&n))
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

mod gzip {
    const fn build_crc32_table() -> [u32; 256] {
        let mut table = [0_u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut crc = i as u32;
            let mut bit = 0;
            while bit < 8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
                bit += 1;
            }
            table[i] = crc;
            i += 1;
        }
        table
    }

    const CRC32_TABLE: [u32; 256] = build_crc32_table();

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
        for &b in bytes {
            let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
            crc = (crc >> 8) ^ CRC32_TABLE[idx];
        }
        !crc
    }

    const MAX_BITS: usize = 15;
    const LENGTH_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227,
        258,
    ];
    const LENGTH_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097,
        6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13,
    ];
    const CL_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

    struct HuffmanTable {
        max_bits: u8,
        entries: Vec<u32>, // (bits << 16) | symbol, or 0 if invalid
    }

    fn reverse_bits(mut code: u16, len: u8) -> u16 {
        let mut rev = 0_u16;
        for _ in 0..len {
            rev = (rev << 1) | (code & 1);
            code >>= 1;
        }
        rev
    }

    impl HuffmanTable {
        fn build(lengths: &[u8]) -> Result<Self, String> {
            let mut count = [0_u16; MAX_BITS + 1];
            let mut max_bits = 0_u8;
            for &len in lengths {
                if usize::from(len) > MAX_BITS {
                    return Err("Huffman code length exceeds 15".to_string());
                }
                if len > 0 {
                    count[usize::from(len)] += 1;
                    if len > max_bits {
                        max_bits = len;
                    }
                }
            }
            if max_bits == 0 {
                return Ok(Self {
                    max_bits: 1,
                    entries: vec![0; 2],
                });
            }
            let mut next_code = [0_u16; MAX_BITS + 1];
            let mut code = 0_u32;
            for bits in 1..=usize::from(max_bits) {
                code = (code + u32::from(count[bits - 1])) << 1;
                if code + u32::from(count[bits]) > (1_u32 << bits) {
                    return Err("oversubscribed Huffman tree".to_string());
                }
                next_code[bits] = code as u16;
            }
            let table_size = 1_usize << max_bits;
            let mut entries = vec![0_u32; table_size];
            for (symbol, &len) in lengths.iter().enumerate() {
                if len > 0 {
                    let c = next_code[usize::from(len)];
                    next_code[usize::from(len)] += 1;
                    let rev = usize::from(reverse_bits(c, len));
                    let packed = (u32::from(len) << 16) | (symbol as u32);
                    let step = 1_usize << len;
                    let mut idx = rev;
                    while idx < table_size {
                        entries[idx] = packed;
                        idx += step;
                    }
                }
            }
            Ok(Self { max_bits, entries })
        }
    }

    struct BitReader<'a> {
        data: &'a [u8],
        pos: usize,
        bit_buf: u64,
        bit_count: u8,
    }

    impl<'a> BitReader<'a> {
        fn new(data: &'a [u8], pos: usize) -> Self {
            Self {
                data,
                pos,
                bit_buf: 0,
                bit_count: 0,
            }
        }

        #[inline]
        fn refill(&mut self) {
            while self.bit_count <= 56 && self.pos < self.data.len() {
                self.bit_buf |= u64::from(self.data[self.pos]) << self.bit_count;
                self.pos += 1;
                self.bit_count += 8;
            }
        }

        #[inline]
        fn read_bits(&mut self, n: u8) -> Result<u32, String> {
            if n == 0 {
                return Ok(0);
            }
            if self.bit_count < n {
                self.refill();
                if self.bit_count < n {
                    return Err("unexpected EOF in DEFLATE stream".to_string());
                }
            }
            let val = (self.bit_buf & ((1_u64 << n) - 1)) as u32;
            self.bit_buf >>= n;
            self.bit_count -= n;
            Ok(val)
        }

        #[inline]
        fn decode(&mut self, table: &HuffmanTable) -> Result<u16, String> {
            if self.bit_count < table.max_bits {
                self.refill();
            }
            let mask = (1_u64 << table.max_bits) - 1;
            let idx = (self.bit_buf & mask) as usize;
            let entry = table.entries[idx];
            let len = (entry >> 16) as u8;
            if len == 0 || self.bit_count < len {
                return Err("invalid Huffman code in DEFLATE stream".to_string());
            }
            self.bit_buf >>= len;
            self.bit_count -= len;
            Ok((entry & 0xFFFF) as u16)
        }

        fn align_to_byte(&mut self) {
            let drop_bits = self.bit_count % 8;
            self.bit_buf >>= drop_bits;
            self.bit_count -= drop_bits;
            let buffered_bytes = usize::from(self.bit_count / 8);
            self.pos -= buffered_bytes;
            self.bit_buf = 0;
            self.bit_count = 0;
        }
    }

    fn fixed_tables() -> (HuffmanTable, HuffmanTable) {
        let mut lit_lengths = [0_u8; 288];
        lit_lengths[..=143].fill(8);
        lit_lengths[144..=255].fill(9);
        lit_lengths[256..=279].fill(7);
        lit_lengths[280..=287].fill(8);
        let dist_lengths = [5_u8; 32];
        (
            HuffmanTable::build(&lit_lengths).expect("valid fixed lit table"),
            HuffmanTable::build(&dist_lengths).expect("valid fixed dist table"),
        )
    }

    fn inflate_member(data: &[u8], start_pos: usize, out: &mut Vec<u8>) -> Result<usize, String> {
        let mut reader = BitReader::new(data, start_pos);
        let (fixed_lit, fixed_dist) = fixed_tables();

        loop {
            let bfinal = reader.read_bits(1)?;
            let btype = reader.read_bits(2)?;
            match btype {
                0 => {
                    reader.align_to_byte();
                    if reader.pos + 4 > data.len() {
                        return Err("truncated stored DEFLATE block".to_string());
                    }
                    let len = u16::from_le_bytes([data[reader.pos], data[reader.pos + 1]]);
                    let nlen = u16::from_le_bytes([data[reader.pos + 2], data[reader.pos + 3]]);
                    reader.pos += 4;
                    if len != !nlen {
                        return Err("stored DEFLATE LEN/NLEN mismatch".to_string());
                    }
                    let end = reader.pos + usize::from(len);
                    if end > data.len() {
                        return Err("truncated stored DEFLATE payload".to_string());
                    }
                    out.extend_from_slice(&data[reader.pos..end]);
                    reader.pos = end;
                }
                1 | 2 => {
                    let dyn_tables;
                    let (lit_table, dist_table) = if btype == 1 {
                        (&fixed_lit, &fixed_dist)
                    } else {
                        let hlit = reader.read_bits(5)? as usize + 257;
                        let hdist = reader.read_bits(5)? as usize + 1;
                        let hclen = reader.read_bits(4)? as usize + 4;
                        let mut cl_lengths = [0_u8; 19];
                        for i in 0..hclen {
                            cl_lengths[CL_ORDER[i]] = reader.read_bits(3)? as u8;
                        }
                        let cl_table = HuffmanTable::build(&cl_lengths)?;
                        let total = hlit + hdist;
                        let mut lengths = Vec::with_capacity(total);
                        while lengths.len() < total {
                            let sym = reader.decode(&cl_table)?;
                            match sym {
                                0..=15 => lengths.push(sym as u8),
                                16 => {
                                    let prev = *lengths
                                        .last()
                                        .ok_or_else(|| "repeat code 16 with no previous length".to_string())?;
                                    let repeat = reader.read_bits(2)? as usize + 3;
                                    lengths.extend(std::iter::repeat_n(prev, repeat));
                                }
                                17 => {
                                    let repeat = reader.read_bits(3)? as usize + 3;
                                    lengths.extend(std::iter::repeat_n(0, repeat));
                                }
                                18 => {
                                    let repeat = reader.read_bits(7)? as usize + 11;
                                    lengths.extend(std::iter::repeat_n(0, repeat));
                                }
                                _ => return Err("invalid code-length symbol".to_string()),
                            }
                        }
                        if lengths.len() != total {
                            return Err("code-length run overflowed HLIT+HDIST".to_string());
                        }
                        dyn_tables = (
                            HuffmanTable::build(&lengths[..hlit])?,
                            HuffmanTable::build(&lengths[hlit..])?,
                        );
                        (&dyn_tables.0, &dyn_tables.1)
                    };

                    loop {
                        let sym = usize::from(reader.decode(lit_table)?);
                        if sym < 256 {
                            out.push(sym as u8);
                        } else if sym == 256 {
                            break;
                        } else if sym <= 285 {
                            let len_idx = sym - 257;
                            let length =
                                usize::from(LENGTH_BASE[len_idx]) + reader.read_bits(LENGTH_EXTRA[len_idx])? as usize;
                            let dist_sym = usize::from(reader.decode(dist_table)?);
                            if dist_sym >= 30 {
                                return Err("invalid DEFLATE distance symbol".to_string());
                            }
                            let dist =
                                usize::from(DIST_BASE[dist_sym]) + reader.read_bits(DIST_EXTRA[dist_sym])? as usize;
                            if dist == 0 || dist > out.len() {
                                return Err("DEFLATE backreference distance exceeds output".to_string());
                            }
                            let copy_start = out.len() - dist;
                            if dist >= length {
                                out.extend_from_within(copy_start..copy_start + length);
                            } else {
                                for i in 0..length {
                                    let byte = out[copy_start + i];
                                    out.push(byte);
                                }
                            }
                        } else {
                            return Err("invalid DEFLATE literal/length symbol".to_string());
                        }
                    }
                }
                _ => return Err("reserved DEFLATE block type 3".to_string()),
            }
            if bfinal == 1 {
                break;
            }
        }
        reader.align_to_byte();
        Ok(reader.pos)
    }

    pub fn decompress(compressed: &[u8]) -> Result<Vec<u8>, String> {
        if compressed.is_empty() {
            return Err("empty gzip input".to_string());
        }
        let mut pos = 0;
        let mut out = Vec::new();
        while pos < compressed.len() {
            if pos + 10 > compressed.len() {
                return Err("truncated gzip header".to_string());
            }
            if compressed[pos] != 0x1F || compressed[pos + 1] != 0x8B {
                return Err("invalid gzip magic bytes".to_string());
            }
            if compressed[pos + 2] != 8 {
                return Err("unsupported gzip compression method".to_string());
            }
            let flg = compressed[pos + 3];
            if flg & 0xE0 != 0 {
                return Err("reserved gzip header flags set".to_string());
            }
            pos += 10;
            if flg & 0x04 != 0 {
                if pos + 2 > compressed.len() {
                    return Err("truncated gzip FEXTRA".to_string());
                }
                let xlen = usize::from(u16::from_le_bytes([compressed[pos], compressed[pos + 1]]));
                pos += 2;
                if pos + xlen > compressed.len() {
                    return Err("truncated gzip FEXTRA data".to_string());
                }
                pos += xlen;
            }
            if flg & 0x08 != 0 {
                while pos < compressed.len() && compressed[pos] != 0 {
                    pos += 1;
                }
                if pos >= compressed.len() {
                    return Err("unterminated gzip FNAME".to_string());
                }
                pos += 1;
            }
            if flg & 0x10 != 0 {
                while pos < compressed.len() && compressed[pos] != 0 {
                    pos += 1;
                }
                if pos >= compressed.len() {
                    return Err("unterminated gzip FCOMMENT".to_string());
                }
                pos += 1;
            }
            if flg & 0x02 != 0 {
                if pos + 2 > compressed.len() {
                    return Err("truncated gzip FHCRC".to_string());
                }
                pos += 2;
            }

            let member_start = out.len();
            pos = inflate_member(compressed, pos, &mut out)?;
            if pos + 8 > compressed.len() {
                return Err("truncated gzip trailer".to_string());
            }
            let expected_crc = u32::from_le_bytes(compressed[pos..pos + 4].try_into().unwrap());
            let expected_isize = u32::from_le_bytes(compressed[pos + 4..pos + 8].try_into().unwrap());
            pos += 8;

            let member_slice = &out[member_start..];
            if crc32(member_slice) != expected_crc {
                return Err("gzip CRC32 mismatch".to_string());
            }
            if (member_slice.len() as u32) != expected_isize {
                return Err("gzip ISIZE mismatch".to_string());
            }
        }
        Ok(out)
    }

    struct BitWriter {
        out: Vec<u8>,
        bit_buf: u64,
        bit_count: u8,
    }

    impl BitWriter {
        fn with_capacity(cap: usize) -> Self {
            Self {
                out: Vec::with_capacity(cap),
                bit_buf: 0,
                bit_count: 0,
            }
        }

        #[inline]
        fn write_bits(&mut self, bits: u32, len: u8) {
            self.bit_buf |= u64::from(bits) << self.bit_count;
            self.bit_count += len;
            while self.bit_count >= 8 {
                self.out.push((self.bit_buf & 0xFF) as u8);
                self.bit_buf >>= 8;
                self.bit_count -= 8;
            }
        }

        #[inline]
        fn write_fixed_sym(&mut self, sym: u16) {
            let (code, len) = if sym <= 143 {
                (0x30 + sym, 8)
            } else if sym <= 255 {
                (0x190 + (sym - 144), 9)
            } else if sym <= 279 {
                (sym - 256, 7)
            } else {
                (0xC0 + (sym - 280), 8)
            };
            self.write_bits(u32::from(reverse_bits(code, len)), len);
        }

        fn flush_to_byte(&mut self) {
            if self.bit_count > 0 {
                self.out.push((self.bit_buf & 0xFF) as u8);
                self.bit_buf = 0;
                self.bit_count = 0;
            }
        }
    }

    fn encode_length(len: usize) -> (u16, u32, u8) {
        let mut idx = LENGTH_BASE.len() - 1;
        for (i, &base) in LENGTH_BASE.iter().enumerate() {
            if usize::from(base) <= len {
                idx = i;
            } else {
                break;
            }
        }
        let extra_bits = LENGTH_EXTRA[idx];
        let extra_val = (len - usize::from(LENGTH_BASE[idx])) as u32;
        (257 + idx as u16, extra_val, extra_bits)
    }

    fn encode_distance(dist: usize) -> (u16, u32, u8) {
        let mut idx = DIST_BASE.len() - 1;
        for (i, &base) in DIST_BASE.iter().enumerate() {
            if usize::from(base) <= dist {
                idx = i;
            } else {
                break;
            }
        }
        let extra_bits = DIST_EXTRA[idx];
        let extra_val = (dist - usize::from(DIST_BASE[idx])) as u32;
        (idx as u16, extra_val, extra_bits)
    }

    pub fn compress_deterministic(payload: &[u8]) -> Vec<u8> {
        let mut writer = BitWriter::with_capacity(payload.len() / 2 + 32);
        // RFC 1952 header with mtime = 0, xfl = 0, os = 255 (unknown/portable).
        writer
            .out
            .extend_from_slice(&[0x1F, 0x8B, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xFF]);

        // Single fixed-Huffman DEFLATE block (BFINAL = 1, BTYPE = 0b01).
        writer.write_bits(1, 1);
        writer.write_bits(1, 2);

        const WINDOW: usize = 32_768;
        const HASH_BITS: usize = 15;
        const HASH_SIZE: usize = 1 << HASH_BITS;
        let mut head = vec![usize::MAX; HASH_SIZE];
        let mut prev = vec![usize::MAX; WINDOW];

        let hash3 = |slice: &[u8]| -> usize {
            (((usize::from(slice[0]) << 10) ^ (usize::from(slice[1]) << 5) ^ usize::from(slice[2]))
                .wrapping_mul(0x9E37_79B1))
                & (HASH_SIZE - 1)
        };

        let mut pos = 0;
        while pos < payload.len() {
            let mut best_len = 0_usize;
            let mut best_dist = 0_usize;

            if pos + 3 <= payload.len() {
                let h = hash3(&payload[pos..pos + 3]);
                let mut candidate = head[h];
                prev[pos & (WINDOW - 1)] = candidate;
                head[h] = pos;

                let max_len = (payload.len() - pos).min(258);
                let mut steps = 0;
                while candidate != usize::MAX && pos - candidate <= WINDOW && steps < 16 {
                    if payload[candidate + best_len] == payload[pos + best_len]
                        && payload[candidate..candidate + 3] == payload[pos..pos + 3]
                    {
                        let mut l = 3;
                        while l < max_len && payload[candidate + l] == payload[pos + l] {
                            l += 1;
                        }
                        if l > best_len {
                            best_len = l;
                            best_dist = pos - candidate;
                            if l == max_len {
                                break;
                            }
                        }
                    }
                    let next = prev[candidate & (WINDOW - 1)];
                    if next >= candidate {
                        break;
                    }
                    candidate = next;
                    steps += 1;
                }
            }

            if best_len >= 3 {
                let (len_sym, len_extra, len_bits) = encode_length(best_len);
                writer.write_fixed_sym(len_sym);
                if len_bits > 0 {
                    writer.write_bits(len_extra, len_bits);
                }
                let (dist_sym, dist_extra, dist_bits) = encode_distance(best_dist);
                writer.write_bits(u32::from(reverse_bits(dist_sym, 5)), 5);
                if dist_bits > 0 {
                    writer.write_bits(dist_extra, dist_bits);
                }
                for step in 1..best_len {
                    let p = pos + step;
                    if p + 3 <= payload.len() {
                        let h = hash3(&payload[p..p + 3]);
                        prev[p & (WINDOW - 1)] = head[h];
                        head[h] = p;
                    }
                }
                pos += best_len;
            } else {
                writer.write_fixed_sym(u16::from(payload[pos]));
                pos += 1;
            }
        }

        writer.write_fixed_sym(256);
        writer.flush_to_byte();

        writer.out.extend_from_slice(&crc32(payload).to_le_bytes());
        writer.out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        writer.out
    }
}

fn gunzip_bytes(compressed: &[u8]) -> Result<Vec<u8>, String> {
    gzip::decompress(compressed)
}

fn write_gzip_deterministic(path: &Path, payload: &[u8]) -> Result<(), String> {
    let encoded = gzip::compress_deterministic(payload);
    fs::write(path, encoded).map_err(|err| format!("failed to write gzip {}: {err}", path.display()))
}

fn write_json_pretty(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let mut text =
        serde_json::to_string_pretty(value).map_err(|err| format!("JSON serialize {}: {err}", path.display()))?;
    text.push('\n');
    fs::write(path, text.as_bytes()).map_err(|err| format!("failed to write {}: {err}", path.display()))
}

type ParsedRows = Vec<Vec<String>>;

fn parse_lines(data: &[u8], count: usize, fields: usize, label: &str) -> Result<ParsedRows, String> {
    require(data.ends_with(b"\n"), format!("{label}: truncated final row"))?;
    require(data.is_ascii(), format!("{label}: non-ASCII payload"))?;
    let text = std::str::from_utf8(data).map_err(|err| format!("{label}: UTF-8 decode error: {err}"))?;
    let without_final_nl = text.strip_suffix('\n').unwrap_or(text);
    let raw_lines: Vec<&str> = if without_final_nl.is_empty() {
        Vec::new()
    } else {
        without_final_nl
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect()
    };
    require(
        raw_lines.len() == count,
        format!("{label}: expected {count} rows, got {}", raw_lines.len()),
    )?;
    let mut result = Vec::with_capacity(count);
    for row in raw_lines {
        let cols: Vec<String> = row.split_ascii_whitespace().map(ToOwned::to_owned).collect();
        require(cols.len() == fields, format!("{label}: malformed field count"))?;
        result.push(cols);
    }
    Ok(result)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExactFraction {
    num: IBig,
    den: IBig,
}

fn gcd_ibig(mut a: IBig, mut b: IBig) -> IBig {
    if a < IBig::ZERO {
        a = -a;
    }
    if b < IBig::ZERO {
        b = -b;
    }
    while b != IBig::ZERO {
        let r = &a % &b;
        a = b;
        b = r;
    }
    a
}

impl ExactFraction {
    fn new(mut num: IBig, mut den: IBig) -> Result<Self, String> {
        require(den != IBig::ZERO, "fraction denominator must be non-zero")?;
        if den < IBig::ZERO {
            num = -num;
            den = -den;
        }
        let g = gcd_ibig(num.clone(), den.clone());
        num /= &g;
        den /= &g;
        Ok(Self { num, den })
    }

    fn parse_text(text: &str) -> Result<Self, String> {
        if let Some((n_str, d_str)) = text.split_once('/') {
            let n = IBig::from_str(n_str).map_err(|_| format!("invalid numerator: {n_str}"))?;
            let d = IBig::from_str(d_str).map_err(|_| format!("invalid denominator: {d_str}"))?;
            return Self::new(n, d);
        }
        let negative = text.starts_with('-');
        let unsigned = text
            .strip_prefix('-')
            .or_else(|| text.strip_prefix('+'))
            .unwrap_or(text);
        if let Some((whole, frac)) = unsigned.split_once('.') {
            require(
                (!whole.is_empty() || !frac.is_empty())
                    && whole.bytes().all(|b| b.is_ascii_digit())
                    && frac.bytes().all(|b| b.is_ascii_digit()),
                format!("invalid decimal fraction: {text}"),
            )?;
            let den = IBig::from(10_u8).pow(frac.len());
            let whole_int = if whole.is_empty() {
                IBig::ZERO
            } else {
                IBig::from_str(whole).map_err(|_| format!("invalid whole part: {text}"))?
            };
            let frac_int = if frac.is_empty() {
                IBig::ZERO
            } else {
                IBig::from_str(frac).map_err(|_| format!("invalid fractional part: {text}"))?
            };
            let mut num = whole_int * &den + frac_int;
            if negative {
                num = -num;
            }
            Self::new(num, den)
        } else {
            let num = IBig::from_str(text).map_err(|_| format!("invalid integer fraction: {text}"))?;
            Self::new(num, IBig::ONE)
        }
    }

    fn to_ratio_text(&self) -> String {
        let mut remaining = self.den.clone();
        let two = IBig::from(2_u8);
        let five = IBig::from(5_u8);
        let mut twos: usize = 0;
        let mut fives: usize = 0;
        while &remaining % &two == IBig::ZERO {
            remaining /= &two;
            twos += 1;
        }
        while &remaining % &five == IBig::ZERO {
            remaining /= &five;
            fives += 1;
        }
        if remaining != IBig::ONE {
            return format!("{}/{}", self.num, self.den);
        }
        let digits = twos.max(fives);
        let pow10 = IBig::from(10_u8).pow(digits);
        let scaled = &self.num * (&pow10 / &self.den);
        if digits == 0 {
            return scaled.to_string();
        }
        let sign = if scaled < IBig::ZERO { "-" } else { "" };
        let abs_scaled: UBig = scaled.unsigned_abs();
        let pow10_u = UBig::try_from(pow10).expect("positive power of ten");
        let integer = &abs_scaled / &pow10_u;
        let fraction = &abs_scaled % &pow10_u;
        let frac_padded = format!("{fraction:0>width$}", width = digits);
        let frac_trimmed = frac_padded.trim_end_matches('0');
        if frac_trimmed.is_empty() {
            format!("{sign}{integer}")
        } else {
            format!("{sign}{integer}.{frac_trimmed}")
        }
    }
}

fn ratio_text(numerator: &str, denominator: &str) -> Result<String, String> {
    let num = IBig::from_str(numerator).map_err(|_| format!("invalid numerator: {numerator}"))?;
    let den = IBig::from_str(denominator).map_err(|_| format!("invalid denominator: {denominator}"))?;
    Ok(ExactFraction::new(num, den)?.to_ratio_text())
}

fn fixed_float(raw: &IBig, scale: &IBig) -> Result<f64, String> {
    require(*raw >= IBig::ZERO, "expected non-negative scaled fixed value")?;
    let whole = raw / scale;
    let rem: UBig = (raw % scale).unsigned_abs();
    let formatted = format!("{whole}.{rem:0>34}");
    formatted
        .parse::<f64>()
        .map_err(|err| format!("failed to parse fixed float {formatted}: {err}"))
}

fn display_round(value: f64) -> f64 {
    // Round non-negative display values halfway away from zero to two decimal places.
    (value * 100.0).round() / 100.0
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleCase {
    mode: String,
    first_slot: u64,
    slot_count: u64,
    pool_stake: String,
    active_stake: String,
    f_numerator: String,
    f_denominator: String,
    d_numerator: String,
    d_denominator: String,
    nonce_hex: String,
    vrf_skey_hex: String,
    assigned_slots: Vec<u64>,
}

#[derive(Deserialize)]
struct ScheduleFixtures {
    cases: Vec<ScheduleCase>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExpectedSlot {
    no: usize,
    slot: u64,
    slot_in_epoch: u64,
    at: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExpectedLeaderLog<'a> {
    status: &'a str,
    epoch: u64,
    epoch_nonce: &'a str,
    consensus: &'a str,
    epoch_slots: usize,
    epoch_slots_ideal: f64,
    max_performance: Option<f64>,
    pool_id: &'a str,
    sigma: f64,
    active_stake: u64,
    total_active_stake: u64,
    f: f64,
    d: f64,
    assigned_slots: Vec<ExpectedSlot>,
}

#[derive(Clone, Copy, Debug)]
enum TimeUtility {
    Gnu,
    Bsd { rss_in_bytes: bool },
    None,
}

fn detect_time_utility(cncli: &Path) -> TimeUtility {
    let time_bin = Path::new("/usr/bin/time");
    if !time_bin.is_file() {
        return TimeUtility::None;
    }
    if let Ok(temp) = TempDir::new("leaderlog-time-probe-") {
        let metrics = temp.path().join("metrics.txt");
        if let Ok(out) = Command::new(time_bin)
            .arg("-v")
            .arg("-o")
            .arg(&metrics)
            .arg(cncli)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            if out.status.success() {
                if let Ok(text) = fs::read_to_string(&metrics) {
                    if parse_gnu_rss_kib(&text).is_some() {
                        return TimeUtility::Gnu;
                    }
                }
            }
        }
        if let Ok(out) = Command::new(time_bin)
            .arg("-l")
            .arg(cncli)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
        {
            if out.status.success() {
                let stderr_text = String::from_utf8_lossy(&out.stderr);
                if parse_bsd_rss_raw(&stderr_text).is_some() {
                    return TimeUtility::Bsd {
                        rss_in_bytes: cfg!(target_os = "macos"),
                    };
                }
            }
        }
    }
    TimeUtility::None
}

fn parse_gnu_rss_kib(metrics_text: &str) -> Option<u64> {
    let mut matches = Vec::new();
    for line in metrics_text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Maximum resident set size (kbytes):") {
            if let Ok(val) = rest.trim().parse::<u64>() {
                matches.push(val);
            }
        }
    }
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

fn parse_bsd_rss_raw(stderr_text: &str) -> Option<u64> {
    let mut matches = Vec::new();
    for line in stderr_text.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.ends_with("maximum resident set size") {
            if let Some(num_token) = trimmed.split_ascii_whitespace().next() {
                if let Ok(val) = num_token.parse::<u64>() {
                    matches.push(val);
                }
            }
        }
    }
    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

fn run_with_deadline(
    program: &Path,
    args: &[String],
    deadline_secs: u64,
    label: &str,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), String> {
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("{label}: failed to spawn {}: {err}", program.display()))?;

    let drain = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    };
    let stdout_handle = drain(Box::new(child.stdout.take().expect("piped stdout")));
    let stderr_handle = drain(Box::new(child.stderr.take().expect("piped stderr")));

    let deadline = Instant::now() + Duration::from_secs(deadline_secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(err) => return Err(format!("{label}: failed waiting on child: {err}")),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            return Err(format!("{label}: CLI exceeded {deadline_secs}-second deadline"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let stdout = stdout_handle
        .join()
        .map_err(|_| format!("{label}: stdout reader thread panicked"))?;
    let stderr = stderr_handle
        .join()
        .map_err(|_| format!("{label}: stderr reader thread panicked"))?;
    Ok((status, stdout, stderr))
}

#[derive(Clone, Debug)]
struct BenchmarkSample {
    wall_seconds: f64,
    peak_rss_kib: Option<u64>,
}

fn run_cli_case(
    cncli: &Path,
    case: &ScheduleCase,
    consensus: &str,
    d_text: &str,
    measured: Option<TimeUtility>,
) -> Result<Option<BenchmarkSample>, String> {
    let label = format!(
        "{consensus}, first={}, count={}, stake={}/{}, f={}/{}, d={d_text}",
        case.first_slot, case.slot_count, case.pool_stake, case.active_stake, case.f_numerator, case.f_denominator
    );
    let first = case.first_slot;
    let count = case.slot_count;
    require(
        first > count && (first - count).is_multiple_of(10),
        format!("{label}: unsupported epoch mapping"),
    )?;

    let temporary = TempDir::new("leaderlog-cli-")?;
    let directory = temporary.path();
    let database = directory.join("chain.db");
    {
        let connection = rusqlite::Connection::open(&database)
            .map_err(|err| format!("{label}: failed to open {}: {err}", database.display()))?;
        connection
            .execute_batch("VACUUM;")
            .map_err(|err| format!("{label}: failed to initialize SQLite database: {err}"))?;
    }

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| format!("{label}: system clock before UNIX_EPOCH: {err}"))?
        .as_secs();
    let start = now_secs
        .checked_sub(first + 2 * count + 300)
        .ok_or_else(|| format!("{label}: start time underflow"))?;

    write_json_pretty(
        &directory.join("byron.json"),
        &json!({
            "blockVersionData": {"slotDuration": "1000"},
            "protocolConsts": {"k": (first - count) / 10},
            "startTime": start,
        }),
    )?;

    let f_text = ratio_text(&case.f_numerator, &case.f_denominator)?;
    let coefficient = if f_text.contains('/') {
        let num_json = Number::from_str(&case.f_numerator)
            .map_err(|err| format!("{label}: invalid fNumerator {}: {err}", case.f_numerator))?;
        let den_json = Number::from_str(&case.f_denominator)
            .map_err(|err| format!("{label}: invalid fDenominator {}: {err}", case.f_denominator))?;
        let mut obj = Map::new();
        obj.insert("denominator".to_string(), Value::Number(den_json));
        obj.insert("numerator".to_string(), Value::Number(num_json));
        serde_json::to_string(&Value::Object(obj)).map_err(|err| format!("{label}: {err}"))?
    } else {
        f_text
    };
    fs::write(
        directory.join("shelley.json"),
        format!(
            "{{\"activeSlotsCoeff\":{coefficient},\"networkMagic\":42,\"slotLength\":1,\"epochLength\":{count}}}\n"
        ),
    )
    .map_err(|err| format!("{label}: failed writing shelley.json: {err}"))?;

    write_json_pretty(
        &directory.join("pool.vrf.skey"),
        &json!({
            "cborHex": format!("5840{}", case.vrf_skey_hex),
            "description": "public zero-seed node oracle fixture",
            "type": "VrfSigningKey_PraosVRF",
        }),
    )?;

    let cncli_args = vec![
        "leaderlog".to_string(),
        "--db".to_string(),
        database.display().to_string(),
        "--byron-genesis".to_string(),
        directory.join("byron.json").display().to_string(),
        "--shelley-genesis".to_string(),
        directory.join("shelley.json").display().to_string(),
        "--pool-stake".to_string(),
        case.pool_stake.clone(),
        "--active-stake".to_string(),
        case.active_stake.clone(),
        format!("--d={d_text}"),
        "--pool-id".to_string(),
        POOL_ID.to_string(),
        "--pool-vrf-skey".to_string(),
        directory.join("pool.vrf.skey").display().to_string(),
        "--tz".to_string(),
        "UTC".to_string(),
        "--consensus".to_string(),
        consensus.to_string(),
        "--shelley-transition-epoch".to_string(),
        "1".to_string(),
        "--nonce".to_string(),
        case.nonce_hex.clone(),
        "--epoch".to_string(),
        "2".to_string(),
    ];

    let metrics_file = directory.join("time.txt");
    let (program, full_args): (PathBuf, Vec<String>) = match measured {
        Some(TimeUtility::Gnu) => {
            let mut args = vec!["-v".to_string(), "-o".to_string(), metrics_file.display().to_string()];
            args.push(cncli.display().to_string());
            args.extend(cncli_args);
            (PathBuf::from("/usr/bin/time"), args)
        }
        Some(TimeUtility::Bsd { .. }) => {
            let mut args = vec!["-l".to_string(), cncli.display().to_string()];
            args.extend(cncli_args);
            (PathBuf::from("/usr/bin/time"), args)
        }
        Some(TimeUtility::None) | None => (cncli.to_path_buf(), cncli_args),
    };

    let began = Instant::now();
    let (status, stdout, stderr) = run_with_deadline(&program, &full_args, 600, &label)?;
    let elapsed = began.elapsed().as_secs_f64();

    require(
        status.success(),
        format!(
            "{label}: CLI exit {:?}: {}",
            status.code(),
            String::from_utf8_lossy(&stderr)
        ),
    )?;

    let body: Value = serde_json::from_slice(&stdout).map_err(|err| {
        format!(
            "{label}: invalid CLI JSON ({err}); stdout: {}; stderr: {}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        )
    })?;

    let slots = &case.assigned_slots;
    require(
        slots.windows(2).all(|pair| pair[0] < pair[1]),
        format!("{label}: oracle slots not ordered/unique"),
    )?;

    let scale = scale_ibig();
    let pool_stake = IBig::from_str(&case.pool_stake).map_err(|_| format!("{label}: invalid poolStake"))?;
    let active_stake = IBig::from_str(&case.active_stake).map_err(|_| format!("{label}: invalid activeStake"))?;
    let f_num = IBig::from_str(&case.f_numerator).map_err(|_| format!("{label}: invalid fNumerator"))?;
    let f_den = IBig::from_str(&case.f_denominator).map_err(|_| format!("{label}: invalid fDenominator"))?;
    let d_frac = ExactFraction::parse_text(d_text)?;

    let sigma_raw = (&pool_stake * &scale) / &active_stake;
    let f_raw = (&f_num * &scale) / &f_den;
    let multiplier = if consensus == "tpraos" {
        ((&d_frac.den - &d_frac.num) * &scale) / &d_frac.den
    } else {
        scale.clone()
    };
    let mut ideal_raw = (&sigma_raw * (IBig::from(count) * &f_raw)) / &scale;
    ideal_raw = (&ideal_raw * &multiplier) / &scale;
    let ideal = display_round(fixed_float(&ideal_raw, &scale)?);
    let max_performance = if ideal == 0.0 {
        None
    } else {
        Some((slots.len() as f64 / ideal * 10000.0).round() / 100.0)
    };
    let d_raw = (&d_frac.num * &scale) / &d_frac.den;

    let assigned_slots: Vec<ExpectedSlot> = slots
        .iter()
        .enumerate()
        .map(|(index, &slot)| {
            let timestamp = chrono::DateTime::from_timestamp((start + slot) as i64, 0)
                .ok_or_else(|| format!("{label}: invalid UTC timestamp for slot {slot}"))?
                .to_rfc3339();
            Ok(ExpectedSlot {
                no: index + 1,
                slot,
                slot_in_epoch: slot - first,
                at: timestamp,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;

    let expected_struct = ExpectedLeaderLog {
        status: "ok",
        epoch: 2,
        epoch_nonce: &case.nonce_hex,
        consensus,
        epoch_slots: slots.len(),
        epoch_slots_ideal: ideal,
        max_performance,
        pool_id: POOL_ID,
        sigma: fixed_float(&sigma_raw, &scale)?,
        active_stake: case
            .pool_stake
            .parse::<u64>()
            .map_err(|_| format!("{label}: poolStake out of u64"))?,
        total_active_stake: case
            .active_stake
            .parse::<u64>()
            .map_err(|_| format!("{label}: activeStake out of u64"))?,
        f: fixed_float(&f_raw, &scale)?,
        d: fixed_float(&d_raw, &scale)?,
        assigned_slots,
    };
    let expected_bytes = serde_json::to_vec(&expected_struct).map_err(|err| format!("{label}: {err}"))?;
    let expected_value: Value = serde_json::from_slice(&expected_bytes).map_err(|err| format!("{label}: {err}"))?;
    require(
        body == expected_value,
        format!("{label}: full CLI JSON differs from oracle schedule/display contract"),
    )?;

    let compact = serde_json::to_string(slots).map_err(|err| format!("{label}: {err}"))?;
    {
        let connection = rusqlite::Connection::open(&database)
            .map_err(|err| format!("{label}: failed to reopen {}: {err}", database.display()))?;
        let mut stmt = connection
            .prepare("SELECT slot_qty,slots,hash FROM slots WHERE epoch=2 AND pool_id='node-parity'")
            .map_err(|err| format!("{label}: SQLite prepare failed: {err}"))?;
        let rows: Vec<(u64, String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(|err| format!("{label}: SQLite query failed: {err}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| format!("{label}: SQLite row decode failed: {err}"))?;
        let total: i64 = connection
            .query_row("SELECT COUNT(*) FROM slots", [], |row| row.get(0))
            .map_err(|err| format!("{label}: SQLite count failed: {err}"))?;
        require(
            total == 1 && rows.len() == 1,
            format!("{label}: missing or extra stored schedules"),
        )?;
        let (quantity, stored, digest) = &rows[0];
        let parsed_stored: Vec<u64> =
            serde_json::from_str(stored).map_err(|err| format!("{label}: stored slots invalid JSON: {err}"))?;
        require(
            *quantity == slots.len() as u64 && &parsed_stored == slots && stored == &compact,
            format!("{label}: stored ordered slots differ"),
        )?;
        let expected_hash = Hasher::<256>::hash(compact.as_bytes()).to_string();
        require(digest == &expected_hash, format!("{label}: stored slot hash differs"))?;
    }

    let Some(time_mode) = measured else {
        return Ok(None);
    };

    let peak_rss_kib = match time_mode {
        TimeUtility::Gnu => {
            let text = fs::read_to_string(&metrics_file)
                .map_err(|err| format!("{label}: failed reading {}: {err}", metrics_file.display()))?;
            let rss = parse_gnu_rss_kib(&text).ok_or_else(|| format!("{label}: missing/ambiguous child peak RSS"))?;
            Some(rss)
        }
        TimeUtility::Bsd { rss_in_bytes } => {
            let stderr_text = String::from_utf8_lossy(&stderr);
            let raw_rss =
                parse_bsd_rss_raw(&stderr_text).ok_or_else(|| format!("{label}: missing/ambiguous child peak RSS"))?;
            Some(if rss_in_bytes { raw_rss / 1024 } else { raw_rss })
        }
        TimeUtility::None => None,
    };

    Ok(Some(BenchmarkSample {
        wall_seconds: elapsed,
        peak_rss_kib,
    }))
}

fn check_executable(cncli: &Path) -> Result<(), String> {
    require(cncli.is_file(), format!("CNCLI is not executable: {}", cncli.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(cncli)
            .map_err(|err| format!("failed reading metadata for {}: {err}", cncli.display()))?
            .permissions()
            .mode();
        require(
            mode & 0o111 != 0,
            format!("CNCLI is not executable: {}", cncli.display()),
        )?;
    }
    Ok(())
}

fn median_f64(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.total_cmp(b));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    }
}

fn median_u64(mut values: Vec<u64>) -> Value {
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        json!(values[mid])
    } else {
        let sum = values[mid - 1] + values[mid];
        if sum.is_multiple_of(2) {
            json!(sum / 2)
        } else {
            json!(sum as f64 / 2.0)
        }
    }
}

fn verify_cli_from_schedules_file(
    schedules_path: &Path,
    cncli: &Path,
    benchmark: bool,
    max_slots: Option<u64>,
) -> Result<usize, String> {
    check_executable(cncli)?;
    let raw = fs::read_to_string(schedules_path)
        .map_err(|err| format!("failed reading {}: {err}", schedules_path.display()))?;
    let fixtures: ScheduleFixtures =
        serde_json::from_str(&raw).map_err(|err| format!("invalid {}: {err}", schedules_path.display()))?;

    let filtered_cases: Vec<&ScheduleCase> = fixtures
        .cases
        .iter()
        .filter(|case| max_slots.is_none_or(|limit| case.slot_count <= limit))
        .collect();

    let mut runs: usize = 0;
    for case in &filtered_cases {
        let d_text = ratio_text(&case.d_numerator, &case.d_denominator)?;
        let modes: &[&str] = if case.mode == "praos" {
            &["praos", "cpraos"]
        } else {
            &["tpraos"]
        };
        for &consensus in modes {
            run_cli_case(cncli, case, consensus, &d_text, None)?;
            runs += 1;
            if case.mode == "praos" {
                for nonzero_d in ["0.0004", "1/3", "1"] {
                    run_cli_case(cncli, case, consensus, nonzero_d, None)?;
                    runs += 1;
                }
            }
        }
    }

    require(
        runs > 0,
        match max_slots {
            Some(limit) => format!("--max-slots {limit} excluded all schedule fixtures (0 runs)"),
            None => "no schedule fixtures found to replay".to_string(),
        },
    )?;

    println!("Validated {runs} actual CLI schedules, full JSON, stored slots and Blake2b hashes");

    if benchmark {
        let long_cases: Vec<&&ScheduleCase> = filtered_cases.iter().filter(|c| c.slot_count == 432_000).collect();
        let long_modes: HashSet<&str> = long_cases.iter().map(|c| c.mode.as_str()).collect();
        let expected_modes: HashSet<&str> = HashSet::from(["tpraos", "praos"]);
        require(
            long_cases.len() == 2 && long_modes == expected_modes,
            "benchmark requires the two original 432000-slot fixtures",
        )?;

        let time_utility = detect_time_utility(cncli);
        let mut summaries = Vec::with_capacity(long_cases.len());
        for &&case in &long_cases {
            let d_text = ratio_text(&case.d_numerator, &case.d_denominator)?;
            // One verified warmup.
            run_cli_case(cncli, case, &case.mode, &d_text, None)?;
            let mut samples = Vec::with_capacity(5);
            for _ in 0..5 {
                let sample = run_cli_case(cncli, case, &case.mode, &d_text, Some(time_utility))?
                    .expect("measured run must return sample");
                samples.push(sample);
            }
            let sample_values: Vec<Value> = samples
                .iter()
                .map(|s| {
                    let mut map = Map::new();
                    if let Some(rss) = s.peak_rss_kib {
                        map.insert("peakRssKiB".to_string(), json!(rss));
                    }
                    map.insert("wallSeconds".to_string(), json!(s.wall_seconds));
                    Value::Object(map)
                })
                .collect();

            let mut summary = Map::new();
            summary.insert("assignedSlots".to_string(), json!(case.assigned_slots.len()));
            summary.insert("consensus".to_string(), json!(case.mode));
            summary.insert("firstSlot".to_string(), json!(case.first_slot));
            if samples.iter().all(|s| s.peak_rss_kib.is_some()) {
                let rss_vals: Vec<u64> = samples.iter().filter_map(|s| s.peak_rss_kib).collect();
                summary.insert("medianPeakRssKiB".to_string(), median_u64(rss_vals));
            }
            summary.insert(
                "medianWallSeconds".to_string(),
                json!(median_f64(samples.iter().map(|s| s.wall_seconds).collect())),
            );
            summary.insert("samples".to_string(), Value::Array(sample_values));
            summary.insert("slotCount".to_string(), json!(case.slot_count));
            summaries.push(Value::Object(summary));
        }

        let report = json!({
            "benchmark": summaries,
            "rayonNumThreads": std::env::var("RAYON_NUM_THREADS").ok(),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|err| format!("benchmark JSON error: {err}"))?
        );
    }

    Ok(runs)
}

fn validate_corpus(
    ledger_source: &Path,
    resources: &Path,
    expected_rows: usize,
    hashes: &[(&str, &str)],
) -> Result<(ParsedRows, ParsedRows), String> {
    let reference = ledger_source.join("libs/non-integral/reference");
    let mut payloads: HashMap<String, Vec<u8>> = HashMap::new();
    for &(name, expected_digest) in hashes {
        let upstream_path = reference.join(name);
        let data =
            fs::read(&upstream_path).map_err(|err| format!("failed reading {}: {err}", upstream_path.display()))?;
        require(
            sha256_hex(&data) == expected_digest,
            format!("{name}: wrong upstream SHA-256"),
        )?;
        let gz_path = resources.join(format!("{name}.gz"));
        let gz_bytes = fs::read(&gz_path).map_err(|err| format!("failed reading {}: {err}", gz_path.display()))?;
        require(
            gunzip_bytes(&gz_bytes)? == data,
            format!("{name}: committed compressed corpus differs"),
        )?;
        payloads.insert(name.to_string(), data);
    }

    let inputs = parse_lines(
        payloads.get("golden_tests.txt").ok_or("missing golden_tests.txt")?,
        expected_rows,
        3,
        "C inputs",
    )?;
    let outputs = parse_lines(
        payloads
            .get("golden_tests_result.txt")
            .ok_or("missing golden_tests_result.txt")?,
        expected_rows,
        6,
        "C outputs",
    )?;

    require(
        inputs.iter().all(|row| row.iter().all(|v| is_integer_lexeme(v))),
        "malformed C input",
    )?;
    require(
        outputs.iter().all(|row| {
            row[..4].iter().all(|v| is_decimal_34_lexeme(v))
                && matches!(row[4].as_str(), "LT" | "GT")
                && is_bounded_iterations(&row[5], false)
        }),
        "malformed C output",
    )?;

    let temp = TempDir::new("leaderlog-c-")?;
    let work = temp.path();
    // Keep upstream source untouched, including headers. Build products stay temporary.
    for name in [
        "non_integral.c",
        "non_integral.h",
        "non_integral.hpp",
        "non_integral_test.cpp",
    ] {
        fs::copy(reference.join(name), work.join(name))
            .map_err(|err| format!("failed copying {name} from {}: {err}", reference.display()))?;
    }

    let cc_status = Command::new("cc")
        .args(["-O2", "-fPIC", "-c", "non_integral.c", "-o", "non_integral.o"])
        .current_dir(work)
        .status()
        .map_err(|err| format!("failed invoking cc: {err}"))?;
    require(cc_status.success(), format!("cc exited with {cc_status}"))?;

    let cxx_status = Command::new("g++")
        .args([
            "-O2",
            "non_integral_test.cpp",
            "non_integral.o",
            "-lgmp",
            "-lgmpxx",
            "-o",
            "runner",
        ])
        .current_dir(work)
        .status()
        .map_err(|err| format!("failed invoking g++: {err}"))?;
    require(cxx_status.success(), format!("g++ exited with {cxx_status}"))?;

    let stdin_file = File::open(reference.join("golden_tests.txt"))
        .map_err(|err| format!("failed opening golden_tests.txt: {err}"))?;
    let result_path = work.join("result");
    let stdout_file =
        File::create(&result_path).map_err(|err| format!("failed creating {}: {err}", result_path.display()))?;
    let runner_status = Command::new(work.join("runner"))
        .stdin(Stdio::from(stdin_file))
        .stdout(Stdio::from(stdout_file))
        .status()
        .map_err(|err| format!("failed running C corpus runner: {err}"))?;
    require(runner_status.success(), format!("C runner exited with {runner_status}"))?;

    let actual = fs::read(&result_path).map_err(|err| format!("failed reading C output: {err}"))?;
    parse_lines(&actual, expected_rows, 6, "C regenerated output")?;
    require(
        &actual == payloads.get("golden_tests_result.txt").unwrap(),
        "C regenerated stdout differs byte-for-byte",
    )?;

    Ok((inputs, outputs))
}

fn run_oracle_command(oracle: &Path, args: &[String], input: &[u8]) -> Result<std::process::Output, String> {
    let mut child = Command::new(oracle)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed spawning oracle {}: {err}", oracle.display()))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let payload = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&payload));
    let output = child
        .wait_with_output()
        .map_err(|err| format!("failed waiting on oracle: {err}"))?;
    let write_res = writer.join().map_err(|_| "oracle stdin writer panicked".to_string())?;
    if output.status.success() {
        write_res.map_err(|err| format!("failed writing oracle stdin: {err}"))?;
    }
    Ok(output)
}

fn oracle_rows(
    oracle: &Path,
    mode: &str,
    rows: &[Vec<String>],
    expected_fields: usize,
) -> Result<(Vec<u8>, ParsedRows), String> {
    let mut payload = String::new();
    for row in rows {
        payload.push_str(&row.join(" "));
        payload.push('\n');
    }
    let output = run_oracle_command(oracle, &[mode.to_string()], payload.as_bytes())?;
    require(
        output.status.success(),
        format!(
            "oracle {mode} failed ({:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        ),
    )?;
    let parsed = parse_lines(&output.stdout, rows.len(), expected_fields, &format!("node {mode}"))?;
    Ok((output.stdout, parsed))
}

type ValueQueryRow = [IBig; 6];

fn value_rows(oracle: &Path, rows: &[ValueQueryRow]) -> Result<Vec<Vec<String>>, String> {
    let string_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|r| r.iter().map(ToString::to_string).collect())
        .collect();
    let (_, result) = oracle_rows(oracle, "values", &string_rows, 5)?;
    for (row, output) in rows.iter().zip(&result) {
        require(matches!(output[0].as_str(), "true" | "false"), "invalid node boolean")?;
        require(
            is_integer_lexeme(&output[1]) && is_integer_lexeme(&output[3]),
            "invalid node sigma/q",
        )?;
        let valid_c_x = if row[4] != row[5] {
            is_integer_lexeme(&output[2]) && is_integer_lexeme(&output[4])
        } else {
            output[2] == "none" && output[4] == "none"
        };
        require(valid_c_x, "invalid node c/x")?;
    }
    Ok(result)
}

fn parse_json_ibig(value: &Value, label: &str) -> Result<IBig, String> {
    let text = match value {
        Value::Number(num) => num.to_string(),
        Value::String(s) => s.clone(),
        _ => return Err(format!("{label}: expected integer JSON value")),
    };
    require(is_integer_lexeme(&text), format!("{label}: invalid integer {text}"))?;
    IBig::from_str(&text).map_err(|_| format!("{label}: failed parsing integer {text}"))
}

fn parse_pair_list(value: &Value, label: &str) -> Result<Vec<(IBig, IBig)>, String> {
    let arr = value.as_array().ok_or_else(|| format!("{label}: expected array"))?;
    let mut pairs = Vec::with_capacity(arr.len());
    for item in arr {
        let pair = item
            .as_array()
            .ok_or_else(|| format!("{label}: expected 2-element array"))?;
        require(pair.len() == 2, format!("{label}: expected 2 elements"))?;
        pairs.push((parse_json_ibig(&pair[0], label)?, parse_json_ibig(&pair[1], label)?));
    }
    Ok(pairs)
}

fn generate(
    oracle: &Path,
    directory: &Path,
    inputs: &[Vec<String>],
    c_outputs: &[Vec<String>],
    specs: &Value,
    freeze_path: &Path,
) -> Result<(), String> {
    let (arithmetic, node) = oracle_rows(oracle, "arithmetic", inputs, 5)?;
    require(
        node.iter().all(|row| {
            row[..3].iter().all(|v| is_decimal_34_lexeme(v))
                && is_valid_class(&row[3])
                && is_bounded_iterations(&row[4], true)
        }),
        "malformed node arithmetic",
    )?;
    write_gzip_deterministic(&directory.join("node-arithmetic.tsv.gz"), &arithmetic)?;

    let mut divergences = Vec::new();
    for (index, ((inp, c_row), node_row)) in inputs.iter().zip(c_outputs).zip(&node).enumerate() {
        for ((field, c_result), node_result) in ["exp", "negativeLn", "threshold"]
            .iter()
            .zip(&c_row[..3])
            .zip(&node_row[..3])
        {
            if c_result != node_result {
                divergences.push(json!({
                    "cResult": c_result,
                    "field": field,
                    "input": inp.join(" "),
                    "nodeResult": node_result,
                    "row": index,
                }));
            }
        }
    }
    write_json_pretty(&directory.join("oracle-divergences.json"), &divergences)?;

    let scale = scale_ibig();
    let neg_scale = -&scale;
    let two_scale = &scale * IBig::from(2_u8);
    let neg_two_scale = -&two_scale;
    let three_scale = &scale * IBig::from(3_u8);
    let neg_three_scale = -&three_scale;

    let multiply_cases = vec![
        (IBig::from(-1), IBig::from(1)),
        (IBig::from(1), IBig::from(-1)),
        (IBig::from(-1), IBig::from(-1)),
        (IBig::from(1), IBig::from(1)),
        (neg_scale.clone(), scale.clone()),
        (scale.clone(), neg_scale.clone()),
        (neg_scale.clone(), neg_scale.clone()),
        (IBig::ZERO, IBig::from(-1)),
    ];
    let mut divide_cases = Vec::new();
    for a in [-7_i32, -6, 0, 6, 7] {
        divide_cases.push((IBig::from(a), neg_three_scale.clone()));
        divide_cases.push((IBig::from(a), three_scale.clone()));
    }
    divide_cases.push((IBig::from(-1), two_scale.clone()));
    divide_cases.push((IBig::from(1), neg_two_scale.clone()));

    let mut ratio_cases = Vec::new();
    for a in [-3_i32, -1, 0, 1, 3] {
        ratio_cases.push((IBig::from(a), IBig::from(-3)));
        ratio_cases.push((IBig::from(a), IBig::from(3)));
    }
    ratio_cases.push((IBig::from(-1), two_scale.clone()));
    ratio_cases.push((IBig::from(1), neg_two_scale));

    let mut primitive_text = String::new();
    for (operation, arguments) in [
        ("multiply", multiply_cases),
        ("divide", divide_cases),
        ("ratio", ratio_cases),
    ] {
        let query_rows: Vec<Vec<String>> = arguments
            .iter()
            .map(|(a, b)| vec![a.to_string(), b.to_string()])
            .collect();
        let (_, results) = oracle_rows(oracle, operation, &query_rows, 1)?;
        require(
            results.iter().all(|row| is_integer_lexeme(&row[0])),
            "invalid primitive output",
        )?;
        for ((a, b), out) in arguments.iter().zip(&results) {
            primitive_text.push_str(&format!("{operation}\t{a}\t{b}\t{}\n", out[0]));
        }
    }
    fs::write(directory.join("node-primitives.tsv"), primitive_text.as_bytes())
        .map_err(|err| format!("failed writing node-primitives.tsv: {err}"))?;

    let xs = [
        neg_scale,
        IBig::from(-1),
        IBig::ZERO,
        IBig::ONE,
        scale.clone(),
        two_scale.clone(),
        three_scale,
    ];
    let as_vals = [
        IBig::ONE,
        IBig::from(10_u8).pow(15),
        &scale - IBig::ONE,
        scale.clone(),
        two_scale,
    ];
    let bs = [IBig::ZERO, IBig::ONE, &scale / IBig::from(3_u8), &scale - IBig::ONE];

    let mut extra_inputs: Vec<[IBig; 3]> = Vec::new();
    for x in &xs {
        for a in &as_vals {
            for b in &bs {
                extra_inputs.push([x.clone(), a.clone(), b.clone()]);
            }
        }
    }
    let regular_rows: Vec<Vec<String>> = extra_inputs
        .iter()
        .filter(|args| args[1] != scale)
        .map(|args| args.iter().map(ToString::to_string).collect())
        .collect();
    let (_, regular_outputs) = oracle_rows(oracle, "arithmetic", &regular_rows, 5)?;
    let mut extra_map: HashMap<[IBig; 3], Vec<String>> = HashMap::new();
    for (args, out) in extra_inputs
        .iter()
        .filter(|args| args[1] != scale)
        .cloned()
        .zip(regular_outputs)
    {
        extra_map.insert(args, out);
    }
    for args in &extra_inputs {
        if args[1] == scale {
            let line = format!("{} {} {}\n", args[0], args[1], args[2]);
            let failure = run_oracle_command(oracle, &["arithmetic".to_string()], line.as_bytes())?;
            let stderr_bytes = &failure.stderr;
            require(
                !failure.status.success()
                    && failure.stdout.is_empty()
                    && String::from_utf8_lossy(stderr_bytes).contains("divide by zero"),
                format!("singular arithmetic row did not produce the expected oracle error: {args:?}"),
            )?;
            extra_map.insert(args.clone(), vec!["ERROR".to_string(), "divide-by-zero".to_string()]);
        }
    }
    let mut extra_text = String::new();
    for args in &extra_inputs {
        let out = extra_map.get(args).expect("extra arithmetic result");
        extra_text.push_str(&format!("{}\t{}\t{}\t{}\n", args[0], args[1], args[2], out.join("\t")));
    }
    fs::write(directory.join("node-extra-arithmetic.tsv"), extra_text.as_bytes())
        .map_err(|err| format!("failed writing node-extra-arithmetic.tsv: {err}"))?;

    let widths_arr = specs["widths"]
        .as_array()
        .ok_or_else(|| "specs.widths must be an array".to_string())?;
    let mut widths = Vec::with_capacity(widths_arr.len());
    for w in widths_arr {
        widths.push(
            w.as_u64()
                .ok_or_else(|| "specs.widths entries must be u64".to_string())? as usize,
        );
    }
    let stakes = parse_pair_list(&specs["stakes"], "specs.stakes")?;
    let coefficients = parse_pair_list(&specs["coefficients"], "specs.coefficients")?;
    let boundary_stakes = parse_pair_list(&specs["boundaryStakes"], "specs.boundaryStakes")?;
    let boundary_coefficients = parse_pair_list(&specs["boundaryCoefficients"], "specs.boundaryCoefficients")?;

    let mut vector_rows: Vec<ValueQueryRow> = Vec::new();
    for &width in &widths {
        let maximum = IBig::ONE << (8 * width);
        for (pool, active) in &stakes {
            for (f_num, f_den) in &coefficients {
                for cert in [IBig::ZERO, IBig::ONE, &maximum - IBig::ONE, maximum.clone()] {
                    vector_rows.push([
                        IBig::from(width),
                        cert,
                        pool.clone(),
                        active.clone(),
                        f_num.clone(),
                        f_den.clone(),
                    ]);
                }
            }
        }
    }

    // Batch each bisection round across all boundaries to amortize oracle startup.
    struct Boundary {
        width: usize,
        pool: IBig,
        active: IBig,
        f_num: IBig,
        f_den: IBig,
        lo: IBig,
        hi: IBig,
    }
    let mut boundaries = Vec::new();
    for &width in &widths {
        for (pool, active) in &boundary_stakes {
            for (f_num, f_den) in &boundary_coefficients {
                boundaries.push(Boundary {
                    width,
                    pool: pool.clone(),
                    active: active.clone(),
                    f_num: f_num.clone(),
                    f_den: f_den.clone(),
                    lo: IBig::ZERO,
                    hi: IBig::ONE << (8 * width),
                });
            }
        }
    }

    let mut endpoint_rows = Vec::with_capacity(boundaries.len() * 2);
    for b in &boundaries {
        for cert in [&b.lo, &b.hi] {
            endpoint_rows.push([
                IBig::from(b.width),
                cert.clone(),
                b.pool.clone(),
                b.active.clone(),
                b.f_num.clone(),
                b.f_den.clone(),
            ]);
        }
    }
    let endpoints = value_rows(oracle, &endpoint_rows)?;
    require(
        endpoints
            .iter()
            .enumerate()
            .all(|(index, output)| output[0] == if index % 2 == 0 { "true" } else { "false" }),
        "invalid boundary endpoints",
    )?;

    loop {
        let pending_indices: Vec<usize> = boundaries
            .iter()
            .enumerate()
            .filter_map(|(i, b)| if &b.hi - &b.lo > IBig::ONE { Some(i) } else { None })
            .collect();
        if pending_indices.is_empty() {
            break;
        }
        let mut queries = Vec::with_capacity(pending_indices.len());
        let mut mids = Vec::with_capacity(pending_indices.len());
        for &idx in &pending_indices {
            let b = &boundaries[idx];
            let mid = (&b.lo + &b.hi) / IBig::from(2_u8);
            queries.push([
                IBig::from(b.width),
                mid.clone(),
                b.pool.clone(),
                b.active.clone(),
                b.f_num.clone(),
                b.f_den.clone(),
            ]);
            mids.push(mid);
        }
        let responses = value_rows(oracle, &queries)?;
        for ((idx, mid), output) in pending_indices.into_iter().zip(mids).zip(responses) {
            if output[0] == "true" {
                boundaries[idx].lo = mid;
            } else {
                boundaries[idx].hi = mid;
            }
        }
    }

    for b in &boundaries {
        for cert in [&b.lo - IBig::ONE, b.lo.clone(), &b.lo + IBig::ONE] {
            if cert >= IBig::ZERO {
                vector_rows.push([
                    IBig::from(b.width),
                    cert,
                    b.pool.clone(),
                    b.active.clone(),
                    b.f_num.clone(),
                    b.f_den.clone(),
                ]);
            }
        }
    }

    let mut seen = HashSet::new();
    let deduped_rows: Vec<ValueQueryRow> = vector_rows.into_iter().filter(|row| seen.insert(row.clone())).collect();
    let vector_outputs = value_rows(oracle, &deduped_rows)?;
    let mut vectors_text = String::new();
    for (row, output) in deduped_rows.iter().zip(&vector_outputs) {
        let in_cols: Vec<String> = row.iter().map(ToString::to_string).collect();
        vectors_text.push_str(&in_cols.join("\t"));
        vectors_text.push('\t');
        vectors_text.push_str(&output.join("\t"));
        vectors_text.push('\n');
    }
    fs::write(directory.join("node-vectors.tsv"), vectors_text.as_bytes())
        .map_err(|err| format!("failed writing node-vectors.tsv: {err}"))?;

    let comparisons_pairs = parse_pair_list(&specs["comparisons"], "specs.comparisons")?;
    let comparison_queries: Vec<Vec<String>> = comparisons_pairs
        .iter()
        .map(|(q, x)| vec![q.to_string(), x.to_string()])
        .collect();
    let (_, comparison_outputs) = oracle_rows(oracle, "comparison", &comparison_queries, 2)?;
    require(
        comparison_outputs
            .iter()
            .all(|row| is_valid_class(&row[0]) && is_bounded_iterations(&row[1], true)),
        "invalid node comparison",
    )?;
    let mut comparisons_text = String::new();
    for ((q, x), output) in comparisons_pairs.iter().zip(&comparison_outputs) {
        comparisons_text.push_str(&format!("{q}\t{x}\t{}\t{}\n", output[0], output[1]));
    }
    fs::write(directory.join("node-comparisons.tsv"), comparisons_text.as_bytes())
        .map_err(|err| format!("failed writing node-comparisons.tsv: {err}"))?;

    let schedules_spec = specs["schedules"]
        .as_array()
        .ok_or_else(|| "specs.schedules must be an array".to_string())?;
    let schedule_keys = [
        "mode",
        "firstSlot",
        "slotCount",
        "poolStake",
        "activeStake",
        "fNumerator",
        "fDenominator",
        "dNumerator",
        "dDenominator",
        "nonceHex",
    ];
    let mut generated_cases = Vec::with_capacity(schedules_spec.len());
    for case in schedules_spec {
        let obj = case
            .as_object()
            .ok_or_else(|| "schedule specification must be an object".to_string())?;
        let mut cmd_args = vec!["schedule".to_string()];
        for key in schedule_keys {
            let val = obj.get(key).ok_or_else(|| format!("missing schedule field {key}"))?;
            let rendered = match val {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => return Err(format!("invalid schedule field type for {key}")),
            };
            cmd_args.push(rendered);
        }
        let out = run_oracle_command(oracle, &cmd_args, b"")?;
        require(
            out.status.success(),
            format!(
                "oracle schedule failed ({:?}): {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            ),
        )?;
        require(out.stdout.ends_with(b"\n"), "truncated schedule output")?;
        require(out.stdout.is_ascii(), "non-ASCII schedule output")?;
        let text = std::str::from_utf8(&out.stdout).map_err(|err| err.to_string())?;
        let lines: Vec<&str> = text
            .strip_suffix('\n')
            .unwrap_or(text)
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        require(
            !lines.is_empty()
                && lines[0].len() == 128
                && lines[0].bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "invalid synthetic VRF key",
        )?;
        require(
            lines[1..].iter().all(|slot| is_integer_lexeme(slot)),
            "invalid schedule slot",
        )?;
        let first_slot = obj["firstSlot"]
            .as_u64()
            .ok_or_else(|| "firstSlot must be u64".to_string())?;
        let slot_count = obj["slotCount"]
            .as_u64()
            .ok_or_else(|| "slotCount must be u64".to_string())?;
        let lower = IBig::from(first_slot);
        let upper = IBig::from(first_slot) + IBig::from(slot_count);

        let mut parsed_slots = Vec::with_capacity(lines.len() - 1);
        for &slot_str in &lines[1..] {
            let slot_ibig = IBig::from_str(slot_str).map_err(|_| "invalid schedule slot".to_string())?;
            require(slot_ibig >= lower && slot_ibig < upper, "schedule slot outside range")?;
            let slot_u64 = u64::try_from(&slot_ibig).map_err(|_| "schedule slot exceeds u64".to_string())?;
            parsed_slots.push(slot_u64);
        }
        let mut sorted_unique = parsed_slots.clone();
        sorted_unique.sort_unstable();
        sorted_unique.dedup();
        require(parsed_slots == sorted_unique, "schedule not sorted/unique")?;

        let mut full_case = obj.clone();
        full_case.insert("vrfSkeyHex".to_string(), Value::String(lines[0].to_string()));
        full_case.insert("assignedSlots".to_string(), json!(parsed_slots));
        generated_cases.push(Value::Object(full_case));
    }

    require(
        freeze_path.is_file(),
        "record resolved transitive pins first: cabal freeze --project-file=tests/reference/leaderlog/cabal.project",
    )?;
    let freeze_bytes =
        fs::read(freeze_path).map_err(|err| format!("failed reading {}: {err}", freeze_path.display()))?;
    let mut metadata = specs["metadata"]
        .as_object()
        .ok_or_else(|| "specs.metadata must be an object".to_string())?
        .clone();
    metadata.insert("freezeSha256".to_string(), Value::String(sha256_hex(&freeze_bytes)));

    let mut root_doc = BTreeMap::new();
    root_doc.insert("cases", Value::Array(generated_cases));
    root_doc.insert("metadata", Value::Object(metadata));
    write_json_pretty(&directory.join("node-schedules.json"), &root_doc)?;

    Ok(())
}

fn compare_generated_file(generated: &Path, committed: &Path) -> Result<(), String> {
    require(
        committed.is_file(),
        format!("missing committed fixture: {}", committed.display()),
    )?;
    let gen_bytes = fs::read(generated).map_err(|err| format!("failed reading {}: {err}", generated.display()))?;
    let com_bytes = fs::read(committed).map_err(|err| format!("failed reading {}: {err}", committed.display()))?;
    if gen_bytes == com_bytes {
        return Ok(());
    }
    if generated.extension().and_then(|e| e.to_str()) == Some("gz") {
        let gen_payload = gunzip_bytes(&gen_bytes)?;
        let com_payload = gunzip_bytes(&com_bytes)?;
        require(
            gen_payload == com_payload,
            format!("node fixture differs: {}", committed.display()),
        )?;
        return Ok(());
    }
    Err(format!("node fixture differs: {}", committed.display()))
}

fn run_verifier_cli(config: &CliConfig) -> Result<(), String> {
    let resources = resources_dir();
    match config.mode {
        VerifierMode::VerifyCli => {
            let cncli = config.cncli.as_ref().expect("--cncli validated");
            let cncli = fs::canonicalize(cncli).unwrap_or_else(|_| cncli.clone());
            verify_cli_from_schedules_file(
                &resources.join("node-schedules.json"),
                &cncli,
                config.benchmark,
                config.max_slots,
            )?;
            Ok(())
        }
        VerifierMode::Check | VerifierMode::Refresh => {
            let ledger_source = config.ledger_source.as_ref().expect("--ledger-source validated");
            let oracle_raw = config.oracle.as_ref().expect("--oracle validated");
            let oracle = fs::canonicalize(oracle_raw).unwrap_or_else(|_| oracle_raw.clone());

            let specs_raw = fs::read_to_string(resources.join("fixture-specifications.json"))
                .map_err(|err| format!("failed reading fixture-specifications.json: {err}"))?;
            let specs: Value = serde_json::from_str(&specs_raw)
                .map_err(|err| format!("invalid fixture-specifications.json: {err}"))?;

            let hashes = [
                ("golden_tests.txt", GOLDEN_TESTS_SHA256),
                ("golden_tests_result.txt", GOLDEN_RESULTS_SHA256),
            ];
            let (inputs, outputs) = validate_corpus(ledger_source, &resources, ROWS, &hashes)?;

            {
                let temp = TempDir::new("leaderlog-node-")?;
                let target = temp.path();
                generate(&oracle, target, &inputs, &outputs, &specs, &freeze_file_path())?;

                let mut entries: Vec<PathBuf> = fs::read_dir(target)
                    .map_err(|err| format!("failed reading {}: {err}", target.display()))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|err| format!("failed iterating {}: {err}", target.display()))?
                    .into_iter()
                    .map(|e| e.path())
                    .collect();
                entries.sort();

                for generated in entries {
                    let name = generated.file_name().expect("generated file name");
                    let committed = resources.join(name);
                    if config.mode == VerifierMode::Refresh {
                        fs::copy(&generated, &committed)
                            .map_err(|err| format!("failed copying to {}: {err}", committed.display()))?;
                    } else {
                        compare_generated_file(&generated, &committed)?;
                    }
                }
            }

            let verb = if config.mode == VerifierMode::Refresh {
                "refreshed"
            } else {
                "checked"
            };
            println!("Validated all {ROWS} C rows and {verb} every node fixture");

            if let Some(cncli_raw) = &config.cncli {
                let cncli = fs::canonicalize(cncli_raw).unwrap_or_else(|_| cncli_raw.clone());
                verify_cli_from_schedules_file(
                    &resources.join("node-schedules.json"),
                    &cncli,
                    config.benchmark,
                    config.max_slots,
                )?;
            }
            Ok(())
        }
    }
}

mod self_tests {
    use super::*;

    fn args_vec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    pub fn cli_flag_validation_rules() {
        assert_eq!(parse_cli_args(&args_vec(&["--help"])), Ok(ParsedAction::Help));
        assert_eq!(parse_cli_args(&args_vec(&["-h"])), Ok(ParsedAction::Help));

        // Missing mode or mutually exclusive modes.
        assert!(parse_cli_args(&args_vec(&[])).is_err());
        assert!(parse_cli_args(&args_vec(&["--cncli", "cncli"])).is_err());
        assert!(parse_cli_args(&args_vec(&["--verify-cli", "--check", "--cncli", "cncli"])).is_err());
        assert!(parse_cli_args(&args_vec(&["--verify-cli", "--refresh", "--cncli", "cncli"])).is_err());
        assert!(parse_cli_args(&args_vec(&[
            "--check",
            "--refresh",
            "--ledger-source",
            "src",
            "--oracle",
            "ora"
        ]))
        .is_err());

        // --verify-cli requirements and rejections.
        assert!(parse_cli_args(&args_vec(&["--verify-cli"])).is_err());
        assert!(parse_cli_args(&args_vec(&[
            "--verify-cli",
            "--cncli",
            "bin/cncli",
            "--ledger-source",
            "ledger"
        ]))
        .is_err());
        assert!(parse_cli_args(&args_vec(&[
            "--verify-cli",
            "--cncli",
            "bin/cncli",
            "--oracle",
            "oracle"
        ]))
        .is_err());
        assert!(parse_cli_args(&args_vec(&[
            "--verify-cli",
            "--cncli",
            "bin/cncli",
            "--max-slots",
            "not-a-number"
        ]))
        .is_err());

        assert_eq!(
            parse_cli_args(&args_vec(&[
                "--verify-cli",
                "--cncli",
                "bin/cncli",
                "--max-slots",
                "3600",
                "--benchmark"
            ])),
            Ok(ParsedAction::Run(CliConfig {
                mode: VerifierMode::VerifyCli,
                ledger_source: None,
                oracle: None,
                cncli: Some(PathBuf::from("bin/cncli")),
                benchmark: true,
                max_slots: Some(3600),
            }))
        );

        // --check requirements.
        assert!(parse_cli_args(&args_vec(&["--check", "--ledger-source", "ledger"])).is_err());
        assert!(parse_cli_args(&args_vec(&["--check", "--oracle", "oracle"])).is_err());
        assert!(parse_cli_args(&args_vec(&[
            "--check",
            "--ledger-source",
            "ledger",
            "--oracle",
            "oracle",
            "--benchmark"
        ]))
        .is_err());
        assert!(parse_cli_args(&args_vec(&[
            "--check",
            "--ledger-source",
            "ledger",
            "--oracle",
            "oracle",
            "--max-slots",
            "60"
        ]))
        .is_err());

        assert_eq!(
            parse_cli_args(&args_vec(&[
                "--check",
                "--ledger-source=ledger",
                "--oracle=oracle",
                "--cncli=bin/cncli",
                "--max-slots=3600"
            ])),
            Ok(ParsedAction::Run(CliConfig {
                mode: VerifierMode::Check,
                ledger_source: Some(PathBuf::from("ledger")),
                oracle: Some(PathBuf::from("oracle")),
                cncli: Some(PathBuf::from("bin/cncli")),
                benchmark: false,
                max_slots: Some(3600),
            }))
        );

        // --refresh requirements and rejections.
        assert!(parse_cli_args(&args_vec(&[
            "--refresh",
            "--ledger-source",
            "ledger",
            "--oracle",
            "oracle",
            "--cncli",
            "bin/cncli"
        ]))
        .is_err());
        assert!(parse_cli_args(&args_vec(&[
            "--refresh",
            "--ledger-source",
            "ledger",
            "--oracle",
            "oracle",
            "--max-slots",
            "3600"
        ]))
        .is_err());

        // Verify subprocess CLI exit code on invalid invocations.
        let self_exe = std::env::current_exe().expect("current test binary");
        let missing_cncli = Command::new(&self_exe).arg("--verify-cli").output().unwrap();
        assert!(!missing_cncli.status.success());
        assert!(String::from_utf8_lossy(&missing_cncli.stderr).contains("--verify-cli requires --cncli"));

        let mixed_oracle = Command::new(&self_exe)
            .args(["--verify-cli", "--cncli", "foo", "--oracle", "bar"])
            .output()
            .unwrap();
        assert!(!mixed_oracle.status.success());
    }

    pub fn ratio_text_and_rounding_contracts() {
        assert_eq!(ratio_text("0", "1").unwrap(), "0");
        assert_eq!(ratio_text("1", "1").unwrap(), "1");
        assert_eq!(ratio_text("1", "20").unwrap(), "0.05");
        assert_eq!(ratio_text("2", "4").unwrap(), "0.5");
        assert_eq!(ratio_text("1", "2500").unwrap(), "0.0004");
        assert_eq!(ratio_text("1", "100000").unwrap(), "0.00001");
        assert_eq!(ratio_text("1", "3").unwrap(), "1/3");
        assert_eq!(ratio_text("2", "6").unwrap(), "1/3");
        assert_eq!(
            ratio_text("12345678901234567", "100000000000000000").unwrap(),
            "0.12345678901234567"
        );
        assert_eq!(
            ratio_text("9999999999999999999", "10000000000000000000").unwrap(),
            "0.9999999999999999999"
        );
        assert_eq!(
            ratio_text("18446744073709551614", "18446744073709551615").unwrap(),
            "18446744073709551614/18446744073709551615"
        );

        let scale = scale_ibig();
        assert_eq!(fixed_float(&IBig::ZERO, &scale).unwrap(), 0.0);
        assert_eq!(fixed_float(&(&scale / IBig::from(20_u8)), &scale).unwrap(), 0.05);
        assert_eq!(display_round(0.005), 0.01);
        assert_eq!(display_round(1.234), 1.23);
        assert_eq!(display_round(1.235), 1.24);
    }

    pub fn committed_corpus_digests_and_gzip_comparison() {
        let resources = resources_dir();
        for (name, expected_sha, cols) in [
            ("golden_tests.txt", GOLDEN_TESTS_SHA256, 3),
            ("golden_tests_result.txt", GOLDEN_RESULTS_SHA256, 6),
        ] {
            let compressed = fs::read(resources.join(format!("{name}.gz"))).unwrap();
            let decompressed = gunzip_bytes(&compressed).unwrap();
            assert_eq!(sha256_hex(&decompressed), expected_sha, "{name} sha256");
            let parsed = parse_lines(&decompressed, ROWS, cols, name).unwrap();
            assert_eq!(parsed.len(), ROWS);
        }

        // Verify .gz payload comparison handles differing gzip headers while catching content diffs.
        let temp = TempDir::new("leaderlog-gz-test-").unwrap();
        let alt_header_gz = temp.path().join("alt_header.gz");
        let best_gz = temp.path().join("best.gz");
        let diff_gz = temp.path().join("diff.gz");

        let sample_payload =
            b"alpha\tbeta\t0.0000000000000000000000000000000000\nalpha\tbeta\t0.0000000000000000000000000000000000\n";
        let mut alt_bytes = gzip::compress_deterministic(sample_payload);
        // Set non-zero mtime in header bytes 4..8 while keeping valid DEFLATE stream and CRC32.
        alt_bytes[4..8].copy_from_slice(&12345_u32.to_le_bytes());
        fs::write(&alt_header_gz, &alt_bytes).unwrap();
        write_gzip_deterministic(&best_gz, sample_payload).unwrap();
        write_gzip_deterministic(&diff_gz, b"alpha\tgamma\n").unwrap();

        assert_eq!(gunzip_bytes(&fs::read(&best_gz).unwrap()).unwrap(), sample_payload);
        assert!(compare_generated_file(&alt_header_gz, &best_gz).is_ok());
        assert!(compare_generated_file(&alt_header_gz, &diff_gz).is_err());
    }

    pub fn verify_cli_replays_short_schedules_and_rejects_empty_filter() {
        let cncli = Path::new(env!("CARGO_BIN_EXE_cncli"));
        let schedules_path = resources_dir().join("node-schedules.json");

        // Zero matching schedules must fail rather than silently passing.
        let empty_err = verify_cli_from_schedules_file(&schedules_path, cncli, false, Some(59)).unwrap_err();
        assert!(empty_err.contains("0 runs"), "unexpected error: {empty_err}");

        // Replay the 60-slot schedules (2 tpraos + 2 praos * 8 = 18 CLI runs) end-to-end via subprocess.
        let self_exe = std::env::current_exe().expect("current test binary");
        let out = Command::new(&self_exe)
            .args([
                "--verify-cli",
                "--max-slots",
                "60",
                "--cncli",
                &cncli.display().to_string(),
            ])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "stdout={stdout}; stderr={stderr}");
        assert!(
            stdout.contains("Validated 18 actual CLI schedules, full JSON, stored slots and Blake2b hashes"),
            "stdout={stdout}"
        );
    }

    pub fn mock_oracle_generate_and_time_parsers() {
        // Verify GNU and BSD /usr/bin/time RSS parsers and median helpers.
        let gnu_out = "  User time (seconds): 1.23\n  Maximum resident set size (kbytes): 45678\n";
        assert_eq!(parse_gnu_rss_kib(gnu_out), Some(45_678));
        assert_eq!(parse_gnu_rss_kib("no rss line\n"), None);
        assert_eq!(parse_gnu_rss_kib(&format!("{gnu_out}{gnu_out}")), None);

        let bsd_out =
            "        1.23 real         1.10 user         0.05 sys\n            46774272  maximum resident set size\n";
        assert_eq!(parse_bsd_rss_raw(bsd_out), Some(46_774_272));
        assert_eq!(parse_bsd_rss_raw("no rss line\n"), None);

        assert_eq!(median_f64(vec![9.0, 1.0, 5.0, 3.0, 7.0]), 5.0);
        assert_eq!(median_f64(vec![4.0, 1.0, 3.0, 2.0]), 2.5);
        assert_eq!(median_u64(vec![50, 10, 30, 20, 40]), json!(30));
        assert_eq!(median_u64(vec![10, 20, 31, 40]), json!(25.5));

        // Also decompress committed node-arithmetic.tsv.gz to verify dynamic Huffman multi-block streams.
        let arith_gz = fs::read(resources_dir().join("node-arithmetic.tsv.gz")).unwrap();
        let arith_plain = gunzip_bytes(&arith_gz).unwrap();
        assert_eq!(
            parse_lines(&arith_plain, ROWS, 5, "committed node-arithmetic")
                .unwrap()
                .len(),
            ROWS
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let temp = TempDir::new("leaderlog-mock-oracle-").unwrap();
            let mock_oracle = temp.path().join("mock-oracle.sh");
            let script = r#"#!/usr/bin/env bash
set -euo pipefail
mode="${1:-}"
case "$mode" in
  arithmetic)
    while IFS= read -r line || [[ -n "$line" ]]; do
      set -- $line
      if [[ "$2" == "10000000000000000000000000000000000" ]]; then
        echo "Exception: divide by zero" >&2
        exit 1
      fi
      echo "1.0000000000000000000000000000000000 0.5000000000000000000000000000000000 0.0500000000000000000000000000000000 ABOVE 2"
    done
    ;;
  multiply|divide|ratio)
    while IFS= read -r row_line || [[ -n "$row_line" ]]; do
      echo "-42"
    done
    ;;
  values)
    while IFS= read -r line || [[ -n "$line" ]]; do
      set -- $line
      cert="$2"
      fn="$5"
      fd="$6"
      if [[ "$cert" == "0" || "$cert" == "1" || "$cert" == "2" ]]; then
        elected="true"
      else
        elected="false"
      fi
      if [[ "$fn" == "$fd" ]]; then
        echo "$elected 5000000000000000000000000000000000 none 10000000000000000000000000000000000 none"
      else
        echo "$elected 5000000000000000000000000000000000 -100 10000000000000000000000000000000000 50"
      fi
    done
    ;;
  comparison)
    while IFS= read -r row_line || [[ -n "$row_line" ]]; do
      echo "BELOW 3"
    done
    ;;
  schedule)
    printf '%0128d\n' 0
    echo "10000001"
    echo "10000005"
    ;;
  *)
    exit 1
    ;;
esac
"#;
            fs::write(&mock_oracle, script).unwrap();
            let mut perms = fs::metadata(&mock_oracle).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&mock_oracle, perms).unwrap();

            let inputs = vec![vec!["0".to_string(), "1".to_string(), "0".to_string()]];
            let c_outputs = vec![vec![
                "1.0000000000000000000000000000000000".to_string(),
                "0.4000000000000000000000000000000000".to_string(),
                "0.0500000000000000000000000000000000".to_string(),
                "0.0000000000000000000000000000000000".to_string(),
                "GT".to_string(),
                "2".to_string(),
            ]];
            let specs = json!({
                "widths": [32],
                "stakes": [[1, 2], [1, 1]],
                "coefficients": [[1, 20], [1, 1]],
                "boundaryStakes": [[1, 2]],
                "boundaryCoefficients": [[1, 20]],
                "comparisons": [[100, -1]],
                "metadata": {"authority": "test"},
                "schedules": [{
                    "mode": "tpraos",
                    "firstSlot": 10000000,
                    "slotCount": 60,
                    "poolStake": "1",
                    "activeStake": "2",
                    "fNumerator": "1",
                    "fDenominator": "20",
                    "dNumerator": "0",
                    "dDenominator": "1",
                    "nonceHex": "0000000000000000000000000000000000000000000000000000000000000000"
                }]
            });

            let out_dir = temp.path().join("generated");
            fs::create_dir_all(&out_dir).unwrap();
            generate(&mock_oracle, &out_dir, &inputs, &c_outputs, &specs, &freeze_file_path()).unwrap();

            for expected_file in [
                "node-arithmetic.tsv.gz",
                "oracle-divergences.json",
                "node-primitives.tsv",
                "node-extra-arithmetic.tsv",
                "node-vectors.tsv",
                "node-comparisons.tsv",
                "node-schedules.json",
            ] {
                let p = out_dir.join(expected_file);
                assert!(p.is_file(), "missing generated {expected_file}");
                assert!(compare_generated_file(&p, &p).is_ok());
            }

            let divergences: Value =
                serde_json::from_str(&fs::read_to_string(out_dir.join("oracle-divergences.json")).unwrap()).unwrap();
            assert_eq!(divergences.as_array().unwrap().len(), 1);
            assert_eq!(divergences[0]["field"], "negativeLn");

            // Confirm system gzip (if installed) also decodes our deterministic gzip output cleanly.
            if let Ok(sys_gunzip) = Command::new("gzip")
                .args(["-dc", &out_dir.join("node-arithmetic.tsv.gz").display().to_string()])
                .output()
            {
                if sys_gunzip.status.success() {
                    assert_eq!(
                        sys_gunzip.stdout,
                        gunzip_bytes(&fs::read(out_dir.join("node-arithmetic.tsv.gz")).unwrap()).unwrap()
                    );
                }
            }
        }
    }
}

fn run_self_tests(raw_args: &[String]) {
    let tests: &[(&str, fn())] = &[
        ("cli_flag_validation_rules", self_tests::cli_flag_validation_rules),
        (
            "ratio_text_and_rounding_contracts",
            self_tests::ratio_text_and_rounding_contracts,
        ),
        (
            "committed_corpus_digests_and_gzip_comparison",
            self_tests::committed_corpus_digests_and_gzip_comparison,
        ),
        (
            "verify_cli_replays_short_schedules_and_rejects_empty_filter",
            self_tests::verify_cli_replays_short_schedules_and_rejects_empty_filter,
        ),
        (
            "mock_oracle_generate_and_time_parsers",
            self_tests::mock_oracle_generate_and_time_parsers,
        ),
    ];

    let mut exact = false;
    let mut ignored_only = false;
    let mut include_ignored = false;
    let mut list_only = false;
    let mut quiet = false;
    let mut filters: Vec<String> = Vec::new();

    let mut iter = raw_args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--exact" => exact = true,
            "--ignored" => ignored_only = true,
            "--include-ignored" => include_ignored = true,
            "--list" => list_only = true,
            "-q" | "--quiet" => quiet = true,
            "--nocapture" | "--show-output" | "--test" => {}
            "--color" | "--format" | "--logfile" | "--test-threads" | "--skip" => {
                let _ = iter.next();
            }
            _ if arg.starts_with("--color=")
                || arg.starts_with("--format=")
                || arg.starts_with("--logfile=")
                || arg.starts_with("--test-threads=")
                || arg.starts_with("--skip=")
                || arg.starts_with("-Z") => {}
            _ if !arg.starts_with('-') => filters.push(arg.clone()),
            other => {
                eprintln!("error: {other}\n\n{}", usage_text());
                std::process::exit(2);
            }
        }
    }

    let selected: Vec<&(&str, fn())> = tests
        .iter()
        .filter(|(name, _)| {
            if ignored_only && !include_ignored {
                return false;
            }
            if filters.is_empty() {
                return true;
            }
            filters.iter().any(|f| if exact { name == f } else { name.contains(f) })
        })
        .collect();

    if list_only {
        for (name, _) in &selected {
            println!("{name}: test");
        }
        return;
    }

    let filtered_out = tests.len() - selected.len();
    if !quiet {
        println!("\nrunning {} tests", selected.len());
    }

    let mut passed = 0;
    let mut failed = Vec::new();
    for (name, test_fn) in selected {
        match std::panic::catch_unwind(test_fn) {
            Ok(()) => {
                passed += 1;
                if !quiet {
                    println!("test {name} ... ok");
                }
            }
            Err(_) => {
                failed.push(name);
                if !quiet {
                    println!("test {name} ... FAILED");
                }
            }
        }
    }

    if !quiet {
        let status = if failed.is_empty() { "ok" } else { "FAILED" };
        println!(
            "\ntest result: {status}. {passed} passed; {} failed; 0 ignored; 0 measured; {filtered_out} filtered out\n",
            failed.len()
        );
    }

    if !failed.is_empty() {
        std::process::exit(101);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if is_verifier_flag_invocation(&args) {
        match parse_cli_args(&args) {
            Ok(ParsedAction::Help) => {
                println!("{}", usage_text());
            }
            Ok(ParsedAction::Run(config)) => {
                if let Err(err) = run_verifier_cli(&config) {
                    eprintln!("error: {err}");
                    std::process::exit(1);
                }
            }
            Err(err) => {
                eprintln!("error: {err}\n\n{}", usage_text());
                std::process::exit(2);
            }
        }
    } else {
        run_self_tests(&args);
    }
}
