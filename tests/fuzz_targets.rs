#[path = "fuzz_support/mod.rs"]
mod fuzz_support;

use fuzz_support::{
    cases, diagnostic, fixture, seed, Rng, TempDir, LEXER_PARSER_SEED, SQLITE_IMPORT_SEED,
};
use rusql::lexer::{tokenize, Token};
use rusql::parser::parse_statements;
use rusql::v2::disk::Database as DiskDatabase;

fn pick_char(rng: &mut Rng, alphabet: &[char]) -> char {
    *rng.pick(alphabet)
}

fn mutate_sql(rng: &mut Rng, corpus: &[&str], alphabet: &[char]) -> String {
    let mut chars: Vec<char> = rng.pick(corpus).chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let edits = 1 + rng.below(4);
    for _ in 0..edits {
        if chars.is_empty() {
            chars.push(pick_char(rng, alphabet));
            continue;
        }
        match rng.below(6) {
            0 => {
                let index = rng.below(chars.len());
                chars[index] = pick_char(rng, alphabet);
            }
            1 => {
                let index = rng.below(chars.len() + 1);
                chars.insert(index, pick_char(rng, alphabet));
            }
            2 => {
                let index = rng.below(chars.len());
                chars.remove(index);
            }
            3 => {
                let end = 1 + rng.below(chars.len());
                chars.truncate(end);
            }
            4 => {
                let start = rng.below(chars.len());
                let end = start + 1 + rng.below(chars.len() - start);
                let copy: Vec<char> = chars[start..end].to_vec();
                let at = rng.below(chars.len() + 1);
                for (offset, value) in copy.into_iter().enumerate() {
                    chars.insert(at + offset, value);
                }
            }
            _ => {
                let left = rng.below(chars.len());
                let right = rng.below(chars.len());
                chars.swap(left, right);
            }
        }
        if chars.len() > 512 {
            chars.truncate(512);
        }
    }
    chars.into_iter().collect()
}

fn random_soup(rng: &mut Rng, alphabet: &[char]) -> String {
    let length = rng.below(96);
    (0..length).map(|_| pick_char(rng, alphabet)).collect()
}

fn structured_sql(rng: &mut Rng) -> String {
    let a = rng.range(-9, 9);
    let b = rng.range(-9, 9);
    let n = rng.below(20);
    let lim = rng.below(5);
    let off = rng.below(5);
    let text = rng.pick(&["a", "a b", "سلام", "", "x_y"]);
    match rng.below(8) {
        0 => format!("SELECT {a} + {b}, '{text}' AS label;"),
        1 => format!(
            "SELECT COUNT(*), SUM(x), AVG(x) FROM (SELECT {a} AS x UNION ALL SELECT {b}) d;"
        ),
        2 => format!(
            "CREATE TABLE t_{n}(a INT, b TEXT DEFAULT '{text}', PRIMARY KEY(a));"
        ),
        3 => format!("INSERT INTO t_{n} VALUES ({a}, '{text}'), ({b}, NULL);"),
        4 => format!("WITH c(x) AS (SELECT {a} UNION ALL SELECT {b}) SELECT x FROM c ORDER BY x;"),
        5 => format!(
            "SELECT a, COUNT(*) AS c FROM t WHERE a > {a} GROUP BY a HAVING COUNT(*) > {b} ORDER BY a DESC LIMIT {lim} OFFSET {off};"
        ),
        6 => format!("SELECT CASE WHEN {a} > {b} THEN '{text}' ELSE 'z' END AS v;"),
        _ => format!(
            "SELECT t_{n}.a FROM t_{n} JOIN u_{n} ON t_{n}.a = u_{n}.a ORDER BY t_{n}.a;"
        ),
    }
}

#[test]
fn lexer_parser_fuzz_target() {
    let target = "lexer_parser";
    let seed = seed(LEXER_PARSER_SEED);
    let mut rng = Rng::new(seed);
    let corpus = [
        "SELECT 1;",
        "SELECT a, COUNT(*) FROM t GROUP BY a HAVING COUNT(*) > 1 ORDER BY a LIMIT 2 OFFSET 1",
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3) SELECT x FROM c",
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT COLLATE NOCASE DEFAULT 'x');",
        "CREATE TABLE t(a INT, b TEXT, PRIMARY KEY(a, b), CHECK (a > 0));",
        "CREATE INDEX ix ON t(a COLLATE NOCASE, lower(b)) WHERE a > 0;",
        "INSERT INTO t VALUES (1, 'a'), (2, NULL);",
        "UPDATE t SET a = a + 1 WHERE id = 1;",
        "DELETE FROM t WHERE id IN (1, 2);",
        "CREATE VIEW v AS SELECT a FROM t;",
        "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW BEGIN UPDATE t SET a = 1 WHERE rowid = NEW.id; END;",
        "SELECT 'a''b', \"quoted\"\"name\", X'00FF', .5, 1e-3 FROM \"odd table\";",
        "SELECT * FROM a LEFT JOIN b ON a.id = b.id WHERE b.id IS NULL;",
        "SELECT DISTINCT tag FROM c ORDER BY tag DESC;",
        "SELECT 1 UNION SELECT 2 INTERSECT SELECT 2;",
        "SELECT ROW_NUMBER() OVER (PARTITION BY a ORDER BY b) FROM t;",
        "SELECT CASE WHEN a BETWEEN 1 AND 2 THEN COALESCE(b, 'x') ELSE NULL END FROM t;",
        "/* nested /* comment */ */ SELECT 1; -- tail",
        "SELECT 1 /* unfinished",
        "SELECT \"\" FROM t",
        "SELECT 9223372036854775808;",
        "SELECT a FROM t WHERE a IN (1, 2, NULL) AND b NOT LIKE 'x%';",
        "BEGIN; SAVEPOINT s; RELEASE s; COMMIT;",
    ];
    let alphabet: Vec<char> = " \t\n\r'\"`-/*.;,()[]+<>=!?:%&|~^\\_0123456789azAZم س😀"
        .chars()
        .collect();
    let count = cases(180);
    for case in 0..count {
        let sql = match case % 5 {
            0 => mutate_sql(&mut rng, &corpus, &alphabet),
            1 => random_soup(&mut rng, &alphabet),
            2 => structured_sql(&mut rng),
            3 => mutate_sql(&mut rng, &corpus, &alphabet),
            _ => mutate_sql(&mut rng, &corpus, &alphabet),
        };
        let diag = diagnostic(seed, target, case, &format!("sql={sql:?}"));
        let tokens = tokenize(&sql);
        let again = tokenize(&sql);
        assert_eq!(tokens, again, "tokenizer not deterministic; {diag}");
        if let Ok(tokens) = &tokens {
            assert_eq!(tokens.last(), Some(&Token::Eof), "missing EOF; {diag}");
        }
        let parsed = parse_statements(&sql);
        let parsed_again = parse_statements(&sql);
        match (&parsed, &parsed_again) {
            (Ok(first), Ok(second)) => assert_eq!(first.len(), second.len(), "{diag}"),
            (Err(first), Err(second)) => assert_eq!(first, second, "{diag}"),
            _ => panic!("parser not deterministic; {diag}"),
        }
        if tokens.is_err() {
            assert!(parsed.is_err(), "parser accepted untokenizable SQL; {diag}");
        }
        if let Err(error) = &parsed {
            assert!(!error.message.is_empty(), "empty parse error; {diag}");
        }
        if case % 5 == 2 {
            assert!(tokens.is_ok(), "structured SQL did not tokenize; {diag}");
            assert!(parsed.is_ok(), "structured SQL did not parse; {diag}");
        }
    }
}

fn mutate_import_bytes(rng: &mut Rng, mut bytes: Vec<u8>, kind: usize) -> (Vec<u8>, String) {
    match kind % 5 {
        0 => {
            let end = if bytes.is_empty() {
                0
            } else {
                rng.below(bytes.len() + 1)
            };
            bytes.truncate(end);
            (bytes, format!("truncate to {end}"))
        }
        1 => {
            if bytes.is_empty() {
                return (bytes, "flip on empty file".into());
            }
            let count = 1 + rng.below(4);
            let mut offsets = Vec::with_capacity(count);
            for _ in 0..count {
                let offset = rng.below(bytes.len());
                let bit = rng.below(8);
                bytes[offset] ^= 1 << bit;
                offsets.push((offset, bit));
            }
            (bytes, format!("flip bits {offsets:?}"))
        }
        2 => {
            if bytes.is_empty() {
                return (bytes, "zero on empty file".into());
            }
            let start = rng.below(bytes.len());
            let length = 1 + rng.below((bytes.len() - start).min(8));
            bytes[start..start + length].fill(0);
            (bytes, format!("zero {start}..{}", start + length))
        }
        3 => {
            let extra = rng.below(17);
            let start = bytes.len();
            for _ in 0..extra {
                bytes.push(rng.byte());
            }
            (bytes, format!("append {extra} random bytes at {start}"))
        }
        _ => {
            let offsets = [0usize, 15, 16, 17, 20, 28, 56, 60, 100];
            let offset = *rng.pick(&offsets);
            if offset < bytes.len() {
                let value = rng.byte();
                bytes[offset] = value;
                return (bytes, format!("write header byte {offset}={value:#04x}"));
            }
            if bytes.is_empty() {
                return (bytes, "header patch on empty file".into());
            }
            let offset = rng.below(bytes.len());
            let value = rng.byte();
            bytes[offset] = value;
            (bytes, format!("write byte {offset}={value:#04x}"))
        }
    }
}

#[test]
fn sqlite_import_fuzz_target() {
    let target = "sqlite_import";
    let seed = seed(SQLITE_IMPORT_SEED);
    let mut rng = Rng::new(seed);
    let names = [
        "empty.sqlite",
        "basic.sqlite",
        "utf16le.sqlite",
        "utf16be.sqlite",
        "overflow.sqlite",
        "without_rowid.sqlite",
    ];
    let count = cases(12);
    for case in 0..count {
        let name = names[rng.below(names.len())];
        let original = std::fs::read(fixture(name)).unwrap();
        let kind = rng.below(5);
        let (mutated, mutation) = mutate_import_bytes(&mut rng, original.clone(), kind);
        let diag = diagnostic(
            seed,
            target,
            case,
            &format!(
                "fixture={name} mutation={mutation} original={} mutated={}",
                original.len(),
                mutated.len()
            ),
        );
        let temp = TempDir::new("sqlite-import");
        let source = temp.path("source.sqlite");
        let destination = temp.path("imported.db");
        std::fs::write(&source, &mutated).unwrap();
        let outcome = DiskDatabase::import(&source, &destination);
        assert_eq!(
            std::fs::read(&source).unwrap(),
            mutated,
            "import changed its source file; {diag}"
        );
        match outcome {
            Ok(mut db) => {
                let probe = db.execute_sql("SELECT 1").map_err(|e| e.to_string());
                assert!(
                    probe.is_ok(),
                    "imported database unusable: {probe:?}; {diag}"
                );
                drop(db);
            }
            Err(error) => {
                assert!(!error.to_string().is_empty(), "empty import error; {diag}");
            }
        }
    }
}
