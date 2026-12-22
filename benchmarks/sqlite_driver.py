#!/usr/bin/env python3
"""SQLite side of the RUSQL benchmark suite.

The driver builds the same dataset, runs the same workloads in the same order
with the same deterministic slots and the same checksum arithmetic as
``examples/bench_suite.rs``, and prints one machine-readable line per workload.
Standard library only: CPython ships ``sqlite3``.

Output format, one record per line:

    @meta<TAB>key=value<TAB>...
    @workload<TAB>name=read_seq<TAB>samples=ns,ns,ns<TAB>checksum=...<TAB>...

Samples are raw nanosecond timings, so the Rust side computes percentiles from
exactly what the driver measured. A checksum mismatch against RUSQL means the
two engines did not perform the same logical work.
"""

import argparse
import os
import shutil
import sqlite3
import struct
import sys
import tempfile
import time

MASK = (1 << 64) - 1
PRIME = 0x9E3779B97F4A7C15
FNV_OFFSET = 0xCBF29CE484222325
FNV_PRIME = 0x00000100000001B3

SCHEMA = [
    "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, "
    "group_id INTEGER NOT NULL, score REAL NOT NULL)",
    "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, "
    "amount REAL NOT NULL, note TEXT NOT NULL)",
    "CREATE TABLE events (id INTEGER PRIMARY KEY, payload TEXT NOT NULL, "
    "at INTEGER NOT NULL)",
    "CREATE INDEX users_group_idx ON users (group_id)",
    "CREATE INDEX orders_user_idx ON orders (user_id)",
]

SQL_POINT = "SELECT name, score FROM users WHERE id = ?"
SQL_INDEX_SCAN = "SELECT count(*), min(score), max(score) FROM users WHERE group_id = ?"
SQL_JOIN = (
    "SELECT count(*), min(o.amount), max(o.amount) FROM orders o "
    "JOIN users u ON u.id = o.user_id WHERE u.group_id = ?"
)
SQL_AGGREGATE = (
    "SELECT group_id, count(*), min(score), max(score) FROM users "
    "GROUP BY group_id ORDER BY group_id"
)
SQL_SORT = "SELECT id, score FROM users ORDER BY score DESC, id"
SQL_WINDOW = (
    "SELECT group_id, id, ROW_NUMBER() OVER (PARTITION BY group_id "
    "ORDER BY score DESC, id) AS rn FROM users"
)
SQL_INSERT_EVENT = "INSERT INTO events (id, payload, at) VALUES (?, ?, ?)"
SQL_UPDATE_USER = "UPDATE users SET score = score + 0.5 WHERE id = ?"
SQL_DELETE_EVENT = "DELETE FROM events WHERE id = ?"
VERIFY_EVENTS = (
    "SELECT count(*), min(id), max(id), min(payload), max(payload) FROM events"
)
VERIFY_USERS = "SELECT count(*), min(score), max(score) FROM users"

SIDECARS = ["", ".lock", ".checkpoint", ".pages", ".pages.root", ".pages.lock"]


def fnv(data):
    """FNV-1a 64, byte for byte identical to the Rust helper."""
    digest = FNV_OFFSET
    for byte in data:
        digest ^= byte
        digest = (digest * FNV_PRIME) & MASK
    return digest


def mix(value):
    """One value's contribution, matching ``mix`` in the Rust driver."""
    if value is None:
        return PRIME
    if isinstance(value, bool):
        return 1 if value else 0
    if isinstance(value, int):
        return value & MASK
    if isinstance(value, float):
        return struct.unpack("<Q", struct.pack("<d", value))[0]
    if isinstance(value, str):
        return fnv(value.encode("utf-8"))
    return fnv(bytes(value))


def feed_row(acc, row):
    inner = 0
    for value in row:
        inner = ((inner * 31) & MASK) + mix(value)
        inner &= MASK
    return (acc + inner) & MASK


def payload_bytes(rows):
    return rows * (8 + 11 + 8 + 8) + rows * (8 + 8 + 8 + 12) + rows * (8 + 12 + 8)


def slot(index, step, strides, seed, modulus):
    from_index = (index * strides[0]) & MASK
    from_step = (step * strides[1]) & MASK
    return (from_index + from_step + seed) % modulus


def user_row(index):
    return (index, "user-%06d" % index, index % 64, index * 0.5)


def order_row(index, rows):
    user_id = 1 + slot(index, 0, (7919, 1), 0, rows)
    return (index, user_id, index * 0.25, "order-%06d" % index)


def event_row(index):
    return (index, "event-%06d" % index, index)


def proc_write_bytes():
    try:
        with open("/proc/self/io", "r", encoding="ascii") as handle:
            for line in handle:
                if line.startswith("write_bytes:"):
                    return int(line.split()[1])
    except OSError:
        return None
    return None


def peak_rss_kb():
    try:
        with open("/proc/self/status", "r", encoding="ascii") as handle:
            for line in handle:
                if line.startswith("VmHWM:"):
                    return int(line.split()[1])
    except OSError:
        return None
    return None


def dir_bytes(path):
    total = 0
    try:
        entries = os.listdir(path)
    except OSError:
        return 0
    for entry in entries:
        full = os.path.join(path, entry)
        try:
            meta = os.stat(full)
        except OSError:
            continue
        total += meta.st_size if os.path.isfile(full) else dir_bytes(full)
    return total


def remove_family(path):
    for suffix in SIDECARS:
        try:
            os.remove(path + suffix)
        except OSError:
            pass


class Bench:
    """One SQLite database directory plus the counters its workloads report."""

    def __init__(self, root, profile):
        self.root = root
        self.rows = profile["rows"]
        self.samples = profile["samples"]
        self.warmup = profile["warmup"]
        self.batch = profile["batch"]
        self.seed = profile["seed"]

    def path(self, name="bench.db"):
        return os.path.join(self.root, name)

    def connect(self, name="bench.db", wal_autocheckpoint=None):
        conn = sqlite3.connect(self.path(name), isolation_level=None)
        conn.execute("PRAGMA journal_mode=WAL")
        conn.execute("PRAGMA synchronous=FULL")
        conn.execute("PRAGMA page_size=4096")
        conn.execute("PRAGMA cache_size=-256")
        if wal_autocheckpoint is not None:
            conn.execute("PRAGMA wal_autocheckpoint=%d" % wal_autocheckpoint)
        return conn

    def seed(self):
        conn = self.connect()
        for statement in SCHEMA:
            conn.execute(statement)
        conn.execute("BEGIN")
        conn.executemany(
            "INSERT INTO users VALUES (?, ?, ?, ?)",
            (user_row(index) for index in range(1, self.rows + 1)),
        )
        conn.executemany(
            "INSERT INTO orders VALUES (?, ?, ?, ?)",
            (order_row(index, self.rows) for index in range(1, self.rows + 1)),
        )
        conn.executemany(
            "INSERT INTO events VALUES (?, ?, ?)",
            (event_row(index) for index in range(1, self.rows + 1)),
        )
        conn.execute("COMMIT")
        conn.close()

    def run(self, name, unit, prepare=None):
        """Run warmup + samples units and return the workload record."""
        total = self.warmup + self.samples
        samples = []
        checksum = 0
        logical = 0
        before = proc_write_bytes()
        for index in range(total):
            if prepare is not None:
                prepare(index)
            if index < self.warmup:
                unit(index)
                continue
            start = time.perf_counter_ns()
            value = unit(index)
            samples.append(time.perf_counter_ns() - start)
            checksum = (checksum + value[0]) & MASK
            logical += value[1]
        after = proc_write_bytes()
        written = 0 if before is None or after is None else max(0, after - before)
        return {
            "name": name,
            "samples": samples,
            "checksum": checksum,
            "write_bytes": written,
            "logical_bytes": logical,
            "disk_bytes": dir_bytes(self.root),
        }


def insert_event(conn, event_id):
    payload = "event-%06d" % event_id
    conn.execute(SQL_INSERT_EVENT, (event_id, payload, event_id))
    return (1, 8 + len(payload) + 8)


def verify(conn, sql):
    acc = 0
    for row in conn.execute(sql):
        acc = feed_row(acc, row)
    return acc


def bench_reads(bench):
    conn = bench.connect()
    results = []
    rows = bench.rows
    batch = bench.batch
    seed = bench.seed

    def read_seq(index):
        acc = 0
        for step in range(batch):
            position = slot(index, step, (batch, 1), seed, rows)
            row = conn.execute(SQL_POINT, (position + 1,)).fetchone()
            acc = feed_row(acc, row)
        return (acc, 0)

    def read_random(index):
        acc = 0
        for step in range(batch):
            position = slot(index, step, (7919, 104729), seed, rows)
            row = conn.execute(SQL_POINT, (position + 1,)).fetchone()
            acc = feed_row(acc, row)
        return (acc, 0)

    def index_scan(index):
        acc = 0
        for step in range(batch):
            group = slot(index, step, (31, 1), seed, 64)
            for row in conn.execute(SQL_INDEX_SCAN, (group,)):
                acc = feed_row(acc, row)
        return (acc, 0)

    def query(sql, binds_group):
        def unit(index):
            acc = 0
            group = slot(index, 0, (31, 1), 0, 64)
            cursor = conn.execute(sql, (group,)) if binds_group else conn.execute(sql)
            for row in cursor:
                acc = feed_row(acc, row)
            return (acc, 0)

        return unit

    results.append(bench.run("read_seq", read_seq))
    results.append(bench.run("read_random", read_random))
    results.append(bench.run("index_scan", index_scan))
    results.append(bench.run("join", query(SQL_JOIN, True)))
    results.append(bench.run("aggregate", query(SQL_AGGREGATE, False)))
    results.append(bench.run("sort", query(SQL_SORT, False)))
    results.append(bench.run("window", query(SQL_WINDOW, False)))
    conn.close()
    return results


def bench_insert(bench):
    conn = bench.connect()
    base = bench.rows
    batch = bench.batch

    def unit(index):
        acc = 0
        logical = 0
        conn.execute("BEGIN")
        for step in range(batch):
            event_id = base + index * batch + step + 1
            rows, size = insert_event(conn, event_id)
            acc += rows
            logical += size
        conn.execute("COMMIT")
        return (acc, logical)

    result = bench.run("insert", unit)
    conn.close()
    return verify_database(bench, result, VERIFY_EVENTS)


def verify_database(bench, result, sql):
    conn = bench.connect()
    result["checksum"] = verify(conn, sql)
    conn.close()
    return result


def bench_update(bench):
    conn = bench.connect()
    rows = bench.rows
    batch = bench.batch
    seed = bench.seed

    def unit(index):
        acc = 0
        conn.execute("BEGIN")
        for step in range(batch):
            position = slot(index, step, (6151, 769), seed, rows)
            before = conn.total_changes
            conn.execute(SQL_UPDATE_USER, (position + 1,))
            acc += conn.total_changes - before
        conn.execute("COMMIT")
        return (acc, 16 * batch)

    result = bench.run("update", unit)
    conn.close()
    return verify_database(bench, result, VERIFY_USERS)


def bench_delete(bench):
    conn = bench.connect()
    rows = bench.rows
    batch = bench.batch
    seed = bench.seed

    def unit(index):
        acc = 0
        conn.execute("BEGIN")
        for step in range(batch):
            position = slot(index, step, (batch, 1), seed, rows)
            before = conn.total_changes
            conn.execute(SQL_DELETE_EVENT, (position + 1,))
            acc += conn.total_changes - before
        conn.execute("COMMIT")
        return (acc, 8 * batch)

    result = bench.run("delete", unit)
    conn.close()
    return verify_database(bench, result, VERIFY_EVENTS)


def bench_wal_commit(bench):
    conn = bench.connect()
    base = bench.rows
    batch = bench.batch

    def unit(index):
        acc = 0
        logical = 0
        for step in range(batch):
            event_id = base + index * batch + step + 1
            rows, size = insert_event(conn, event_id)
            acc += rows
            logical += size
        return (acc, logical)

    result = bench.run("wal_commit", unit)
    conn.close()
    return verify_database(bench, result, VERIFY_EVENTS)


def bench_checkpoint(bench):
    conn = bench.connect()
    base = bench.rows
    batch = bench.batch
    total = bench.warmup + bench.samples
    samples = []
    logical = 0
    before = proc_write_bytes()
    for index in range(total):
        for step in range(batch):
            event_id = base + index * batch + step + 1
            insert_event(conn, event_id)
        if index < bench.warmup:
            conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            continue
        start = time.perf_counter_ns()
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        samples.append(time.perf_counter_ns() - start)
        logical += payload_bytes(bench.rows)
    after = proc_write_bytes()
    written = 0 if before is None or after is None else max(0, after - before)
    checksum = verify(conn, VERIFY_EVENTS)
    conn.close()
    return {
        "name": "checkpoint",
        "samples": samples,
        "checksum": checksum,
        "write_bytes": written,
        "logical_bytes": logical,
        "disk_bytes": dir_bytes(bench.root),
    }


def bench_recovery(bench, copies):
    conn = bench.connect(wal_autocheckpoint=0)
    base = bench.rows
    batch = bench.batch
    source = bench.path()
    total = bench.warmup + bench.samples
    samples = []
    copied = 0
    last = None
    before = proc_write_bytes()
    for index in range(total):
        for step in range(batch):
            event_id = base + index * batch + step + 1
            insert_event(conn, event_id)
        copy = os.path.join(copies, "copy-%d" % index)
        os.makedirs(copy, exist_ok=True)
        for suffix in ("", "-wal"):
            source_file = source + suffix
            if os.path.exists(source_file):
                shutil.copyfile(source_file, os.path.join(copy, "bench.db" + suffix))
        if index == 0:
            copied = dir_bytes(copy)
        if index >= 2:
            shutil.rmtree(os.path.join(copies, "copy-%d" % (index - 2)), ignore_errors=True)
        if index < bench.warmup:
            reopened = sqlite3.connect(os.path.join(copy, "bench.db"), isolation_level=None)
            verify(reopened, VERIFY_EVENTS)
            reopened.close()
            continue
        start = time.perf_counter_ns()
        reopened = sqlite3.connect(os.path.join(copy, "bench.db"), isolation_level=None)
        checksum = verify(reopened, VERIFY_EVENTS)
        samples.append(time.perf_counter_ns() - start)
        reopened.close()
        last = (index, checksum)
    if last is not None:
        shutil.rmtree(os.path.join(copies, "copy-%d" % last[0]), ignore_errors=True)
    conn.close()
    checksum = 0 if last is None else last[1]
    after = proc_write_bytes()
    written = 0 if before is None or after is None else max(0, after - before)
    return {
        "name": "recovery",
        "samples": samples,
        "checksum": checksum,
        "write_bytes": written,
        "logical_bytes": payload_bytes(bench.rows) * bench.samples,
        "disk_bytes": copied,
    }


def vacuum_into(conn, destination):
    # VACUUM INTO takes an expression, and quoting it keeps the statement
    # portable across SQLite releases that reject a bound parameter there.
    conn.execute("VACUUM INTO '%s'" % destination.replace("'", "''"))


def bench_vacuum(bench):
    conn = bench.connect()
    sample_dir = bench.root
    samples = []
    logical = 0
    before = proc_write_bytes()
    for index in range(bench.warmup + bench.samples):
        if index > 0:
            remove_family(os.path.join(sample_dir, "vacuum-%d.db" % (index - 1)))
        destination = os.path.join(sample_dir, "vacuum-%d.db" % index)
        if index < bench.warmup:
            vacuum_into(conn, destination)
            continue
        start = time.perf_counter_ns()
        vacuum_into(conn, destination)
        samples.append(time.perf_counter_ns() - start)
        logical += payload_bytes(bench.rows)
    after = proc_write_bytes()
    written = 0 if before is None or after is None else max(0, after - before)
    copy = sqlite3.connect(
        os.path.join(sample_dir, "vacuum-%d.db" % (bench.warmup + bench.samples - 1)),
        isolation_level=None,
    )
    checksum = verify(copy, VERIFY_EVENTS)
    copy.close()
    conn.close()
    return {
        "name": "vacuum",
        "samples": samples,
        "checksum": checksum,
        "write_bytes": written,
        "logical_bytes": logical,
        "disk_bytes": dir_bytes(bench.root),
    }


def dump_database(conn, destination):
    with open(destination, "w", encoding="utf-8") as handle:
        for line in conn.iterdump():
            handle.write(line)
            handle.write("\n")


def bench_export(bench):
    conn = bench.connect()
    samples = []
    logical = 0
    before = proc_write_bytes()
    for index in range(bench.warmup + bench.samples):
        if index > 0:
            try:
                os.remove(os.path.join(bench.root, "export-%d.snapshot" % (index - 1)))
            except OSError:
                pass
        destination = os.path.join(bench.root, "export-%d.snapshot" % index)
        if index < bench.warmup:
            dump_database(conn, destination)
            continue
        start = time.perf_counter_ns()
        dump_database(conn, destination)
        samples.append(time.perf_counter_ns() - start)
        logical += payload_bytes(bench.rows)
    after = proc_write_bytes()
    written = 0 if before is None or after is None else max(0, after - before)
    checksum = verify(conn, VERIFY_EVENTS)
    conn.close()
    return {
        "name": "export",
        "samples": samples,
        "checksum": checksum,
        "write_bytes": written,
        "logical_bytes": logical,
        "disk_bytes": dir_bytes(bench.root),
    }


def bench_import(bench):
    source = os.path.join(bench.root, "import-source.snapshot")
    seed_conn = bench.connect()
    dump_database(seed_conn, source)
    seed_conn.close()
    samples = []
    logical = 0
    before = proc_write_bytes()
    for index in range(bench.warmup + bench.samples):
        if index > 0:
            remove_family(os.path.join(bench.root, "import-%d.db" % (index - 1)))
        destination = os.path.join(bench.root, "import-%d.db" % index)
        if index < bench.warmup:
            load_dump(source, destination)
            continue
        start = time.perf_counter_ns()
        load_dump(source, destination)
        samples.append(time.perf_counter_ns() - start)
        logical += payload_bytes(bench.rows)
    after = proc_write_bytes()
    written = 0 if before is None or after is None else max(0, after - before)
    copy = sqlite3.connect(
        os.path.join(bench.root, "import-%d.db" % (bench.warmup + bench.samples - 1)),
        isolation_level=None,
    )
    checksum = verify(copy, VERIFY_EVENTS)
    copy.close()
    return {
        "name": "import",
        "samples": samples,
        "checksum": checksum,
        "write_bytes": written,
        "logical_bytes": logical,
        "disk_bytes": dir_bytes(bench.root),
    }


def load_dump(source, destination):
    with open(source, "r", encoding="utf-8") as handle:
        dump = handle.read()
    conn = sqlite3.connect(destination, isolation_level=None)
    conn.executescript(dump)
    conn.close()


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rows", type=int, required=True)
    parser.add_argument("--samples", type=int, required=True)
    parser.add_argument("--warmup", type=int, required=True)
    parser.add_argument("--batch", type=int, required=True)
    parser.add_argument("--seed", type=int, required=True)
    parser.add_argument("--keep", action="store_true", help="keep the scratch directory")
    return parser.parse_args()


def emit_meta(meta):
    fields = ["@meta"] + ["%s=%s" % (key, value) for key, value in meta.items()]
    sys.stdout.write("\t".join(fields) + "\n")


def emit_workload(result):
    samples = ",".join(str(value) for value in result["samples"])
    fields = [
        "@workload",
        "name=%s" % result["name"],
        "samples=%s" % samples,
        "checksum=%d" % result["checksum"],
        "write_bytes=%d" % result["write_bytes"],
        "logical_bytes=%d" % result["logical_bytes"],
        "disk_bytes=%d" % result["disk_bytes"],
    ]
    sys.stdout.write("\t".join(fields) + "\n")


def main():
    args = parse_args()
    profile = {
        "rows": args.rows,
        "samples": args.samples,
        "warmup": args.warmup,
        "batch": args.batch,
        "seed": args.seed,
    }
    root = tempfile.mkdtemp(prefix="rusql-sqlite-bench-")
    meta = {
        "engine": "sqlite",
        "version": sqlite3.sqlite_version,
        "rows": args.rows,
        "samples": args.samples,
        "warmup": args.warmup,
        "batch": args.batch,
        "seed": args.seed,
    }
    rss = peak_rss_kb()
    if rss is not None:
        meta["peak_rss_kb"] = rss
    emit_meta(meta)
    try:
        reads = os.path.join(root, "reads")
        os.makedirs(reads, exist_ok=True)
        bench = Bench(reads, profile)
        bench.seed()
        for result in bench_reads(bench):
            emit_workload(result)
        for name, workload in (
            ("insert", bench_insert),
            ("update", bench_update),
            ("delete", bench_delete),
            ("wal_commit", bench_wal_commit),
            ("checkpoint", bench_checkpoint),
            ("vacuum", bench_vacuum),
            ("export", bench_export),
            ("import", bench_import),
        ):
            directory = os.path.join(root, name)
            os.makedirs(directory, exist_ok=True)
            bench = Bench(directory, profile)
            bench.seed()
            emit_workload(workload(bench))
        copies = os.path.join(root, "copies")
        recovery_dir = os.path.join(root, "recovery")
        os.makedirs(copies, exist_ok=True)
        os.makedirs(recovery_dir, exist_ok=True)
        bench = Bench(recovery_dir, profile)
        bench.seed()
        emit_workload(bench_recovery(bench, copies))
    finally:
        if args.keep:
            sys.stderr.write("scratch directory kept at %s\n" % root)
        else:
            shutil.rmtree(root, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
