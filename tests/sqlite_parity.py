"""Compare the disk CLI with Python's SQLite on the shared SQL subset.

Run after cargo build --bin rusql. Only temporary databases are written.
"""
import argparse
import csv
import io
import itertools
import math
import pathlib
import random
import sqlite3
import subprocess
import tempfile


NULL = "__RUSQL_NULL__"


def run(binary, path, sql):
    result = subprocess.run(
        [binary, path, "-csv", "-noheader", "-nullvalue", NULL,
         "-cmd", ".footer off", "-f", "-"],
        text=True, encoding="utf-8", input=sql, capture_output=True, check=False,
    )
    if result.returncode:
        raise AssertionError(result.stderr or result.stdout)
    return list(csv.reader(io.StringIO(result.stdout)))


def windows():
    functions = ["percent_rank()", "cume_dist()", "ntile(7)", "ntile(100)",
                 "lag(v, 2, id+31)", "lead(v,-1,77)", "lag(id,0)", "lead(id)"]
    for order in ["k", "k DESC", "k, id", "g COLLATE NOCASE, k"]:
        for partition in ["", "PARTITION BY g COLLATE NOCASE "]:
            spec = f"({partition}ORDER BY {order})"
            args = ", ".join(f"{f} OVER {spec}" for f in functions)
            yield f"SELECT id, {args} FROM t ORDER BY id"
    for unit, bounds, exclude, direction in itertools.product(
        ["ROWS", "RANGE", "GROUPS"],
        ["UNBOUNDED PRECEDING AND CURRENT ROW", "1 PRECEDING AND 2 FOLLOWING",
         "CURRENT ROW AND 1 FOLLOWING", "1 FOLLOWING AND 3 FOLLOWING",
         "2 PRECEDING AND 1 PRECEDING", "CURRENT ROW AND UNBOUNDED FOLLOWING"],
        ["NO OTHERS", "GROUP", "CURRENT ROW", "TIES"], ["ASC", "DESC"],
    ):
        spec = (f"(PARTITION BY g COLLATE NOCASE ORDER BY k {direction} "
                f"{unit} BETWEEN {bounds} EXCLUDE {exclude})")
        args = ", ".join(f"{f} OVER {spec}" for f in [
            "first_value(v)", "last_value(id)", "nth_value(v,2)",
            "nth_value(id,1+id%3)", "count(*)", "sum(v)", "max(v)",
        ])
        yield f"SELECT id, {args} FROM t ORDER BY id"


def aggregates():
    for grouping in ["", " GROUP BY g ORDER BY g", " GROUP BY k ORDER BY k"]:
        yield ("SELECT group_concat(g), group_concat(DISTINCT g COLLATE NOCASE), "
               "group_concat(v,id), total(v), count(DISTINCT g COLLATE NOCASE), "
               "min(g COLLATE NOCASE), max(g COLLATE NOCASE), json_group_array(v), "
               "json_group_array(DISTINCT k), json_group_object(id,json_array(k,v)), "
               "json_group_array(g) FILTER (WHERE v IS NOT NULL) FROM t" + grouping)
    for frame in ["ROWS 2 PRECEDING", "RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING",
                  "GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW EXCLUDE TIES"]:
        calls = ["group_concat(g,'|')", "total(v)", "json_group_array(v)",
                 "json_group_object(id,k)", "json_group_array(k) FILTER (WHERE v>0)"]
        spec = f"(PARTITION BY g ORDER BY k {frame})"
        args = ', '.join(f"{call} OVER {spec}" for call in calls)
        yield f"SELECT id,{args} FROM t ORDER BY id"


def same(expected, value):
    if expected is None:
        return value == NULL
    if isinstance(expected, float):
        return value != NULL and math.isclose(expected, float(value), rel_tol=1e-13)
    return str(expected) == value


def verify(binary, path, sqlite, statements):
    statements = list(statements)
    actual = run(binary, path, ";\n".join(statements) + ";\n")
    cursor = 0
    for sql in statements:
        for i, expected in enumerate(sqlite.execute(sql)):
            row = actual[cursor] if cursor < len(actual) else []
            if len(row) != len(expected) or not all(map(same, expected, row)):
                raise AssertionError(
                    f"{sql}\nrow={i} SQLite={expected!r} RUSQL={row!r}"
                )
            cursor += 1
    if cursor != len(actual):
        raise AssertionError(f"expected {cursor} rows, got {len(actual)}")
    print(f"SQLite {sqlite3.sqlite_version}, {len(statements)} queries, {cursor} rows matched")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", nargs="?", default="target/debug/rusql")
    parser.add_argument("--seed", type=int, default=20261222)
    args = parser.parse_args()
    rng = random.Random(args.seed)
    values = []
    for i in range(1, 42):
        group = rng.choice(["A", "a", "b", "B", "c"])
        k = rng.choice(["NULL", -10, -1, 0, 1, 1, 3, 4, 11])
        v = rng.choice(["NULL", -7, 0, i, 16])
        values.append(f"({i},'{group}',{k},{v})")
    setup = ("CREATE TABLE t(id INTEGER PRIMARY KEY,g TEXT,k INTEGER,v INTEGER);\n"
             "INSERT INTO t VALUES " + ",".join(values) + ";\n")
    sqlite = sqlite3.connect(":memory:")
    sqlite.executescript(setup)
    print(f"seed={args.seed}")
    with tempfile.TemporaryDirectory() as temp:
        path = pathlib.Path(temp) / "disk.db"
        run(args.binary, path, setup)
        verify(args.binary, path, sqlite, windows())
        verify(args.binary, path, sqlite, aggregates())
    sqlite.close()


if __name__ == "__main__":
    main()
