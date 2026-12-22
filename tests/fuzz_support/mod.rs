#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Default deterministic seeds. Override every target with `RUSQL_FUZZ_SEED`
/// (decimal or `0x` hexadecimal). Failures print the seed and case index.
pub const LEXER_PARSER_SEED: u64 = 0x51a7_0001_5eed_0001;
pub const SQLITE_IMPORT_SEED: u64 = 0x1a09_0002_5eed_0002;
pub const WAL_DECODER_SEED: u64 = 0x0a1d_0003_5eed_0003;
pub const PAGE_DECODER_SEED: u64 = 0x9a9e_0004_5eed_0004;
pub const SQL_EVAL_SEED: u64 = 0xe7a1_0005_5eed_0005;
pub const SQLITE_FIXTURE_SEED: u64 = 0x5917_0006_5eed_0006;
pub const TRANSACTION_SEED: u64 = 0x7a25_0007_5eed_0007;
pub const RESOURCE_SEED: u64 = 0x1e50_0008_5eed_0008;
pub const CONCURRENCY_SEED: u64 = 0xc0c0_0009_5eed_0009;
pub const CORRUPTION_SEED: u64 = 0xc0a4_000a_5eed_000a;
pub const CRASH_SEED: u64 = 0xc7a5_000b_5eed_000b;
pub const PATH_SEED: u64 = 0x9a7a_000c_5eed_000c;

fn parse_seed(value: &str) -> u64 {
    let trimmed = value.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16)
    } else {
        trimmed.parse::<u64>()
    }
    .unwrap_or_else(|_| {
        panic!("RUSQL_FUZZ_SEED must be an unsigned 64-bit decimal or 0x hex value, got {value:?}")
    })
}

pub fn seed(base: u64) -> u64 {
    match std::env::var("RUSQL_FUZZ_SEED") {
        Ok(value) => parse_seed(&value),
        Err(_) => base,
    }
}

pub fn cases(default: usize) -> usize {
    match std::env::var("RUSQL_FUZZ_CASES") {
        Ok(value) => value
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|cases| (1..=100_000).contains(cases))
            .unwrap_or_else(|| {
                panic!("RUSQL_FUZZ_CASES must be an integer between 1 and 100000, got {value:?}")
            }),
        Err(_) => default,
    }
}

/// Deterministic failure context with the exact seed and case for reproduction.
pub fn diagnostic(seed: u64, target: &str, case: usize, detail: &str) -> String {
    let cases = std::env::var("RUSQL_FUZZ_CASES")
        .map(|value| format!(" RUSQL_FUZZ_CASES={value}"))
        .unwrap_or_default();
    format!(
        "fuzz failure: target={target} seed={seed} case={case}: {detail}\n\
         reproduce with RUSQL_FUZZ_SEED={seed}{cases} and the same test target"
    )
}

/// SplitMix64: tiny deterministic generator with no dependencies.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    pub fn below(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() % upper as u64) as usize
        }
    }

    pub fn range(&mut self, lower: i64, upper_inclusive: i64) -> i64 {
        if upper_inclusive <= lower {
            return lower;
        }
        let span = (upper_inclusive - lower) as u64 + 1;
        lower + (self.next_u64() % span) as i64
    }

    pub fn byte(&mut self) -> u8 {
        self.next_u64() as u8
    }

    pub fn pick<'a, T>(&mut self, values: &'a [T]) -> &'a T {
        &values[self.below(values.len())]
    }

    pub fn shuffle<T>(&mut self, values: &mut [T]) {
        for index in (1..values.len()).rev() {
            let other = self.below(index + 1);
            values.swap(index, other);
        }
    }
}

pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql-fuzz-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    pub fn dir(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/sqlite")
        .join(name)
}
