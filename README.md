<div align="center">

# 🦀 ruSQL

### A hand-built relational SQL engine — written from scratch in Rust

*No dependencies. No `unsafe`. Just Rust and SQL — all the way down.*

[![Rust](https://img.shields.io/badge/rust-stable-orange.svg?logo=rust)](https://www.rust-lang.org/)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](https://www.gnu.org/licenses/gpl-3.0)
[![Dependencies](https://img.shields.io/badge/dependencies-0-brightgreen.svg)](#)
[![unsafe](https://img.shields.io/badge/unsafe-forbidden-red.svg)](#design-decisions)
[![Lines of Rust](https://img.shields.io/badge/lines_of_Rust-~4,200-blueviolet.svg)](#)
[![Sponsor](https://img.shields.io/badge/sponsor-TheHamiX-ff69b4.svg)](https://github.com/sponsors/TheHamiX)

**Lexer · Parser · AST · Catalog · Executor · Indexes · Transactions · Persistence**

</div>

---

## ✨ What is ruSQL?

ruSQL is a **small but complete SQL engine**: lexer, parser, AST, catalog, query executor, indexes, transactions, and file persistence — all in about **4,200 lines of Rust** with `#![forbid(unsafe_code)]`.

> The goal is **not** to replace SQLite.
> The goal is a **real, readable, understandable SQL engine** — one where you can follow the entire journey from *SQL text → result*.

| | |
|---|---|
| 🧩 **Zero dependencies** | Only `std`. No SQLite wrapper, no parser library. |
| 🔒 **Zero `unsafe`** | `#![forbid(unsafe_code)]` — enforced at compile time. |
| 📖 **Readable by design** | Five clean layers; every layer only sees the one below it. |
| ⚡ **Incremental DML** | `INSERT` / `UPDATE` / `DELETE` touch only changed rows and index entries. |

## 📑 Contents

- [Features](#-features)
- [Quick Start](#-quick-start)
- [Example](#-example)
- [Architecture](#-architecture)
- [Data Model & Indexes](#-data-model--indexes)
- [Persistence & Transactions](#-persistence--transactions)
- [Benchmark](#-benchmark)
- [Tests](#-tests)
- [Limitations](#-limitations)
- [Design Decisions](#-design-decisions)
- [Roadmap](#-roadmap)
- [License](#-license)

## 🚀 Features

### DDL

- `CREATE TABLE` with `INTEGER`, `REAL`, `TEXT`, `BOOLEAN` columns, `NOT NULL`, `UNIQUE`, single-column `PRIMARY KEY`, and `DEFAULT` (constant values only)
- `IF NOT EXISTS` for tables and indexes
- `DROP TABLE [IF EXISTS]`
- `CREATE [UNIQUE] INDEX` on one or more columns

### DML

- `INSERT INTO ... VALUES (...), (...)` — single-row and multi-row
- `UPDATE ... SET ... [WHERE ...]`
- `DELETE FROM ... [WHERE ...]`

> All three are **incremental**: instead of rebuilding the whole table and all indexes, only the changed rows and their index entries are updated.

### SELECT

- `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY [ASC|DESC]`, `LIMIT`, `OFFSET`, `DISTINCT`
- `INNER JOIN` and `LEFT JOIN` with `ON` (multiple joins in a row)
- `SELECT *` and `SELECT table.*`
- Table and column aliases
- Automatic index use for `column = value` (and only that shape — no ranges, no `OR`)

### Expressions & Functions

| Category | Functions / Operators |
|---|---|
| Operators | `+ - * / %`, `||` (concat), comparisons, `AND` / `OR` / `NOT`, `IS [NOT] NULL` |
| Predicates | `BETWEEN`, `IN (...)`, `LIKE` with `%` and `_` |
| Control | `CASE` (simple and searched), `CAST` |
| Aggregates | `COUNT`, `SUM`, `AVG`, `MIN`, `MAX` (with `DISTINCT` and `COUNT(*)`) |
| Numeric | `abs`, `floor`, `ceil`, `round`, `sqrt`, `power` / `pow` |
| String | `lower`, `upper`, `length`, `trim`, `ltrim`, `rtrim`, `substr` / `substring`, `replace`, `concat` |
| NULL | `coalesce`, `ifnull`, `nullif`, `typeof` |

Keywords and table/column names are case-insensitive (ASCII).

### Transactions & Persistence

- `BEGIN` / `COMMIT` / `ROLLBACK` based on snapshots
- Atomic saves: write temp file → `fsync` → `rename`

## ⚡ Quick Start

Requirement: just a reasonably recent Rust toolchain. No external crates are used.

```sh
cargo run --release -- mydb.rusql
```

The database file path (optional) is passed as the first argument to the binary; without it, the database runs in memory.

```sh
cargo test
```

## 💡 Example

```sql
CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER DEFAULT 0);
CREATE INDEX idx_users_name ON users (name);

INSERT INTO users VALUES (1, 'Sara', 30), (2, 'Ali', 25), (3, 'Mina', 30);

SELECT name, COUNT(*) FROM users WHERE age >= 25 GROUP BY name ORDER BY name LIMIT 10;

SELECT u.name, o.total
FROM users u
INNER JOIN orders o ON o.user_id = u.id
WHERE u.age > 20;

BEGIN;
UPDATE users SET age = 31 WHERE id = 1;
COMMIT;
```

## 🏛️ Architecture

Data flows through five independent layers:

```mermaid
flowchart LR
    A["SQL text"] --> B["lexer"]
    B --> C["parser"]
    C --> D["AST"]
    D --> E["exec / eval"]
    E --> F["catalog / value"]
    F --> G["db"]
    G --> H["result"]
    S["shell"] -.-> E
```

### 🗂️ File Map

```text
src/
  lexer.rs    -- tokenizes SQL text
  parser.rs   -- builds the AST from tokens
  ast.rs      -- AST node definitions
  catalog.rs  -- tables, columns, and indexes
  value.rs    -- the Value type and its ordering / hashing
  exec.rs     -- query execution (SELECT / DML / DDL)
  eval.rs     -- expression and function evaluation
  db.rs       -- database, transactions, and file persistence
  shell.rs    -- command-line interface
tests/
  sql.rs      -- integration tests
```

The library compiles with `#![forbid(unsafe_code)]` — there is no `unsafe` anywhere in the project.

## 🗃️ Data Model & Indexes

- Each table is a `Vec<Row>`, where `Row = Vec<Value>`.
- An index is a `BTreeMap<Vec<Value>, Vec<usize>>`: index key → row positions in the `Vec<Row>`.
- Indexes are **derived structures**: on file load they are rebuilt from the rows by `rebuild_indexes`, so they are never the source of truth.
- `PRIMARY KEY` and `UNIQUE` each create a single-column unique index; `NULL` is allowed in a unique index and may repeat (as in SQL).
- `Value` ordering is defined so that `Integer(1)` and `Real(1.0)` count as the same key in a `BTreeMap`; `Hash` follows the same rule.

### Incremental DML

The cost of `UPDATE` / `DELETE` with an equality condition on an indexed column is reduced to a single `BTreeMap` lookup via `lookup_index`.

## 💾 Persistence & Transactions

The file format is text-based and line-oriented (`TABLE`, `COL`, `IDX`, `ROW`, `ENDTABLE`, tab-separated, with the `MIKHAM-SQL 1` header), and values are serialized with `encode` / `decode`.

Saving is atomic:

1. ✍️ Write the whole database to `path.tmp`
2. 🔄 `sync_all()` on the file
3. 📝 `rename` onto the real file
4. 💽 `fsync` on the directory (when possible)

Transactions use snapshots: `BEGIN` takes a copy of the catalog, `ROLLBACK` restores it, and `COMMIT` writes the new state to disk.

## 📊 Benchmark

Scenario: 20,000 base rows (22,000 after single-row inserts), numbers measured on an ordinary machine in `--release` mode. Run-to-run variance is about ±15%.

Key takeaways from the numbers:

- 🚀 The index path is roughly **three orders of magnitude faster** than a full scan.
- 🐢 Single-row `DELETE` is expensive, because besides removing the row it has to shift the positions of all index entries — the best-known bottleneck right now.
- 💾 `INSERT` on a file is expensive because in autocommit mode the whole file is rewritten; bulk loads should run inside a transaction.

## ✅ Tests

9 integration tests in `tests/sql.rs`, including:

- `index_is_used_and_kept_consistent` — real index usage and consistency after changes
- `index_maps_follow_updates` — index entries correctly updated after `UPDATE`

Plus tests covering DDL/DML, uniqueness and `NOT NULL` constraints, joins, aggregates, sorting, and file persistence.

## 🚧 Limitations

These are deliberately not implemented — the project does not claim full SQL coverage:

- ❌ No subqueries, `UNION`, CTEs, window functions, `ALTER TABLE`, `VIEW`, or triggers
- ❌ No multi-column `GROUP BY` with `ROLLUP` / `CUBE`, no `FULL OUTER JOIN`
- ❌ Indexes are only used for `column = value`; ranges, `IN`, `OR`, and joins are full scans
- ❌ A single-column `PRIMARY KEY`; `DEFAULT` is constant-only
- ❌ No WAL, no MVCC, no concurrent multi-process writes; every transaction is a full snapshot
- ❌ Numbers use `f64`, so precision above 2^53 is not guaranteed; no `DECIMAL`
- ❌ No authentication, encryption, or access control
- ❌ Row position is used as the index identity, so `DELETE` needs position shifting (no stable row id)
- ❌ Saving rewrites the whole file; not suitable for large datasets

## 🧠 Design Decisions

- **No dependencies:** only `std`. No SQLite wrapper, no parser library.
- **No unsafe:** `#![forbid(unsafe_code)]`.
- **Explicit layering:** `lexer → parser → ast → catalog/value → exec/eval → db → shell`; each layer only looks at the layer below it.
- **Snapshots for transactions:** the simplest correct model for a single-writer engine.
- **Derived indexes:** an index is never the source of truth and is always rebuildable from the rows.
- **Incremental DML:** `append_rows`, `apply_updates`, and `remove_rows` instead of rebuilding the whole table — this alone took single-row `UPDATE` from ~20 ms to ~5 µs.
- **Correctness before mutation:** constraints are checked before any mutation, so an error never leaves a table half-changed.

## 🗺️ Roadmap

- [ ] Remove string allocation when building `Scope` (intern table/column names with `Rc<str>`) to speed up full scans
- [ ] Stable row ids so `DELETE` no longer needs index position shifting
- [ ] Index use for ranges and `IN`
- [ ] Avoid re-evaluating `WHERE` on the index path (residual filter)
- [ ] Incremental file writes (a journal) instead of full rewrites

## 🤝 Contributing & Support

> **ruSQL is actively being built — and you can help finish it.** 🚧

This project is still growing: stable row ids, index support for ranges and `IN`, and incremental file writes are all on the [roadmap](#-roadmap). If you like the idea of a small, readable SQL engine written from scratch in Rust, you can help:

- ⭐ Star the repo to show your support
- 🐛 Open an [issue](https://github.com/TheHamiX/RUSQL/issues) if you find a bug or have an idea
- 🔧 Send a pull request — new SQL features, tests, benchmarks, and docs are all welcome
- 💖 [Sponsor the project](https://github.com/sponsors/TheHamiX) to support its continued development

Every contribution — code, docs, or just feedback — helps ruSQL become complete.

## 📄 License

GNU General Public License v3.0 — see the `LICENSE` file.

---

<div align="center">

*Built with 🦀 in Rust — from zero, for learning, for real.*

</div>
