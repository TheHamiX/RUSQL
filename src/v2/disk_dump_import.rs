//! PostgreSQL and MySQL SQL dump import.
//!
//! The reader is zero-dependency and accepts the DDL/DML subset emitted by
//! `pg_dump` and `mysqldump` (CREATE TABLE, CREATE INDEX, INSERT and COPY
//! blocks), normalising dialect quirks into RUSQL DDL before restoring into a
//! fresh database. Unsupported statements are ignored explicitly.
use crate::v2::{disk::Database, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DumpDialect {
    PostgreSql,
    MySql,
}

fn strip_comments(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active) = quote {
            out.push(byte);
            if byte == active && (index == 0 || bytes[index - 1] != b'\\') {
                quote = None;
            }
            index += 1;
            continue;
        }
        if byte == b'\'' || byte == b'"' || byte == b'`' {
            quote = Some(byte);
            out.push(byte);
            index += 1;
            continue;
        }
        if byte == b'-' && bytes.get(index + 1) == Some(&b'-') {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index += 2;
            while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                index += 1;
            }
            index = (index + 2).min(bytes.len());
            continue;
        }
        out.push(byte);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in sql.chars() {
        if let Some(active) = quote {
            current.push(ch);
            if ch == active {
                quote = None;
            }
            continue;
        }
        if ch == '\'' || ch == '"' || ch == '`' {
            quote = Some(ch);
            current.push(ch);
            continue;
        }
        if ch == ';' {
            if !current.trim().is_empty() {
                out.push(current.trim().to_string());
            }
            current.clear();
        } else {
            current.push(ch);
        }
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_string());
    }
    out
}

fn normalize_statement(statement: &str, dialect: DumpDialect) -> Option<String> {
    let trimmed = statement.trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    let skip = [
        "SET ",
        "SELECT PG_CATALOG",
        "SELECT SETVAL",
        "SELECT CURRVAL",
        "ALTER TABLE",
        "ALTER SEQUENCE",
        "CREATE SEQUENCE",
        "CREATE TYPE",
        "CREATE EXTENSION",
        "COMMENT ON",
        "GRANT ",
        "REVOKE ",
        "USE ",
        "LOCK TABLES",
        "UNLOCK TABLES",
        "BEGIN",
        "COMMIT",
        "START TRANSACTION",
        "DELIMITER",
        "DROP TABLE",
        "DROP SEQUENCE",
    ];
    if skip.iter().any(|prefix| upper.starts_with(prefix)) {
        // Keep ALTER TABLE only when adding a supported constraint.
        if upper.starts_with("ALTER TABLE")
            && (upper.contains("ADD CONSTRAINT") || upper.contains("PRIMARY KEY"))
        {
            // Fall through to normalisation.
        } else {
            return None;
        }
    }
    let mut text = trimmed.replace('`', "\"");
    if dialect == DumpDialect::PostgreSql {
        text = text
            .replace("public.", "")
            .replace("::character varying", "")
            .replace("::text", "")
            .replace("::integer", "");
    }
    let replacements = [
        ("double precision", "REAL"),
        ("character varying", "TEXT"),
        ("timestamp without time zone", "TEXT"),
        ("timestamp with time zone", "TEXT"),
        ("bigserial", "INTEGER"),
        ("smallserial", "INTEGER"),
        ("serial", "INTEGER"),
        ("bigint", "INTEGER"),
        ("smallint", "INTEGER"),
        ("integer", "INTEGER"),
        ("int4", "INTEGER"),
        ("int8", "INTEGER"),
        ("int", "INTEGER"),
        ("boolean", "INTEGER"),
        ("bool", "INTEGER"),
        ("numeric", "REAL"),
        ("decimal", "REAL"),
        ("float4", "REAL"),
        ("float8", "REAL"),
        ("real", "REAL"),
        ("jsonb", "TEXT"),
        ("json", "TEXT"),
        ("uuid", "TEXT"),
        ("bytea", "BLOB"),
        ("timestamp", "TEXT"),
        ("date", "TEXT"),
        ("varchar", "TEXT"),
        ("char", "TEXT"),
        ("text", "TEXT"),
        ("unsigned", ""),
        ("zerofill", ""),
        ("auto_increment", ""),
        ("cascade", ""),
    ];
    for (from, to) in replacements {
        let mut result = String::with_capacity(text.len());
        let mut rest = text.as_str();
        loop {
            let lower = rest.to_ascii_lowercase();
            if let Some(position) = lower.find(from) {
                let before = rest[..position]
                    .chars()
                    .next_back()
                    .map_or(false, |c| c.is_alphanumeric() || c == '_');
                let after = rest[position + from.len()..]
                    .chars()
                    .next()
                    .map_or(false, |c| c.is_alphanumeric() || c == '_');
                if before || after {
                    result.push_str(&rest[..position + from.len()]);
                    rest = &rest[position + from.len()..];
                } else {
                    result.push_str(&rest[..position]);
                    result.push_str(to);
                    rest = &rest[position + from.len()..];
                }
            } else {
                result.push_str(rest);
                break;
            }
        }
        text = result;
    }
    // Strip parenthesised length from generic TEXT(n) and trailing MySQL options.
    let mut cleaned = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '(' && cleaned.to_ascii_uppercase().ends_with("TEXT") {
            let mut depth = 1;
            index += 1;
            while index < chars.len() && depth > 0 {
                if chars[index] == '(' {
                    depth += 1;
                } else if chars[index] == ')' {
                    depth -= 1;
                }
                index += 1;
            }
            continue;
        }
        cleaned.push(chars[index]);
        index += 1;
    }
    let lower = cleaned.to_ascii_lowercase();
    if upper.starts_with("CREATE TABLE") {
        if let Some(end) = lower.rfind(')') {
            cleaned = cleaned[..=end].to_string();
        }
    }
    let cleaned = cleaned
        .replace("ENGINE=", "")
        .replace("DEFAULT CHARSET=", "")
        .replace("CONCURRENTLY", "");
    Some(cleaned)
}

fn copy_blocks(sql: &str) -> Vec<String> {
    let mut inserts = Vec::new();
    let mut lines = sql.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.to_ascii_uppercase().starts_with("COPY ") {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            let table = parts.get(1).unwrap_or(&"").replace("public.", "");
            let columns = trimmed
                .find('(')
                .and_then(|start| trimmed.find(')').map(|end| &trimmed[start + 1..end]))
                .map(|list| format!("({list})"))
                .unwrap_or_default();
            for row in lines.by_ref() {
                if row.trim() == "\\." {
                    break;
                }
                let values: Vec<String> = row
                    .split('\t')
                    .map(|field| {
                        if field == "\\N" {
                            "NULL".to_string()
                        } else if field.parse::<f64>().is_ok() {
                            field.to_string()
                        } else {
                            format!("'{}'", field.replace('\'', "''"))
                        }
                    })
                    .collect();
                inserts.push(format!(
                    "INSERT INTO {table}{columns} VALUES({})",
                    values.join(", ")
                ));
            }
        }
    }
    inserts
}

/// Restore a PostgreSQL or MySQL dump into a fresh RUSQL database.
pub fn import_dump(
    dialect: DumpDialect,
    source: impl AsRef<std::path::Path>,
    destination: impl AsRef<std::path::Path>,
) -> Result<Database> {
    let sql = std::fs::read_to_string(source.as_ref())
        .map_err(|error| crate::Error::new(format!("read dump: {error}")))?;
    let sql = strip_comments(&sql);
    let copies = copy_blocks(&sql);
    let mut statements = Vec::new();
    for statement in split_statements(&sql) {
        let upper = statement.trim_start().to_ascii_uppercase();
        if upper.starts_with("COPY ") {
            continue;
        }
        if let Some(normalized) = normalize_statement(&statement, dialect) {
            statements.push(normalized);
        }
    }
    if !copies.is_empty() {
        let insert_at = statements
            .iter()
            .position(|s| s.to_ascii_uppercase().starts_with("CREATE INDEX"))
            .unwrap_or(statements.len());
        for (offset, insert) in copies.into_iter().enumerate() {
            statements.insert(insert_at + offset, insert);
        }
    }
    let script = statements.join(";\n") + ";\n";
    let mut db = Database::create_new(destination.as_ref())?;
    db.restore_sql(script.as_bytes())?;
    Ok(db)
}
