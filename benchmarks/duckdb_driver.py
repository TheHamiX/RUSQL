#!/usr/bin/env python3
"""Optional DuckDB comparison driver for the RUSQL benchmark schema.

Requires the third-party `duckdb` Python package; the RUSQL core and CI do not
depend on it. Run from the repository root:

    python3 -B benchmarks/duckdb_driver.py --rows 10000 --profile docs/benchmarks/duckdb.md
"""
import argparse
import json
import random
import statistics
import time
from pathlib import Path

def schema(conn):
    conn.execute(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, "
        "group_id INTEGER NOT NULL, score REAL NOT NULL)"
    )
    conn.execute(
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, "
        "amount REAL NOT NULL, note TEXT NOT NULL)"
    )
    conn.execute("CREATE INDEX users_group_idx ON users (group_id, score)")
    conn.execute("CREATE INDEX orders_user_idx ON orders (user_id)")

def seed(conn, rows, seed_value=20261223):
    rng = random.Random(seed_value)
    users = [(i, f"user-{i}", i % 100, rng.random()) for i in range(1, rows + 1)]
    orders = [(i, (i % rows) + 1, rng.random() * 100, f"note-{i}") for i in range(1, rows + 1)]
    conn.executemany("INSERT INTO users VALUES (?, ?, ?, ?)", users)
    conn.executemany("INSERT INTO orders VALUES (?, ?, ?, ?)", orders)

WORKLOADS = {
    "read_seq": "SELECT id, name FROM users WHERE id = ?",
    "read_random": "SELECT id, name FROM users ORDER BY hash(id) LIMIT 1",
    "index_scan": "SELECT id, score FROM users WHERE group_id = ? ORDER BY score DESC LIMIT 10",
    "join": "SELECT u.name, o.amount FROM orders o JOIN users u ON u.id = o.user_id LIMIT 50",
    "aggregate": "SELECT group_id, COUNT(*), AVG(score) FROM users GROUP BY group_id",
    "wal_commit": "UPDATE users SET score = score + 0.001 WHERE id = 1",
}

def measure(conn, sql, rows, iterations=50):
    samples = []
    param = [1] if "?" in sql else []
    for i in range(iterations):
        args = [((i * 7919) % rows) + 1] if param else []
        started = time.perf_counter()
        conn.execute(sql, args).fetchall()
        samples.append((time.perf_counter() - started) * 1000.0)
    samples.sort()
    return {
        "p50_ms": round(statistics.median(samples), 4),
        "p95_ms": round(samples[int(len(samples) * 0.95) - 1], 4),
        "p99_ms": round(samples[int(len(samples) * 0.99) - 1], 4),
    }

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--rows", type=int, default=10000)
    parser.add_argument("--profile", default="docs/benchmarks/duckdb-comparison.md")
    args = parser.parse_args()
    try:
        import duckdb
    except ImportError as error:
        raise SystemExit("DuckDB is optional: pip install duckdb") from error
    conn = duckdb.connect(":memory:")
    schema(conn)
    seed(conn, args.rows)
    results = {}
    for name, sql in WORKLOADS.items():
        conn.execute("BEGIN") if name == "wal_commit" else None
        results[name] = measure(conn, sql, args.rows)
        if name == "wal_commit":
            conn.execute("COMMIT")
    report = {
        "engine": "duckdb",
        "rows": args.rows,
        "seed": 20261223,
        "workloads": results,
        "date": time.strftime("%Y-%m-%d"),
    }
    target = Path(args.profile)
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(
        f"# DuckDB comparison ({report['date']})\n\n"
        f"Seeded single-host run with rows={args.rows}. Compare against the dated "
        "RUSQL reports under docs/benchmarks/ on the same machine and note that "
        "these are different engines with different concurrency and durability "
        "models; no speedup is guaranteed.\n\n```json\n"
        + json.dumps(report, indent=2)
        + "\n```\n"
    )
    print(json.dumps(report, indent=2))

if __name__ == "__main__":
    main()
