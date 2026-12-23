"""Compare the disk CLI with Python's SQLite on the shared SQL subset.

Run after cargo build --bin rusql. Only temporary databases are written.
"""
import argparse
import csv
import io
import itertools
import json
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


def pages():
    for direction, offset, predicate in itertools.product(
        ["ASC", "DESC"], [0, 1, 5], [
            "", "id > 35", "10 <= id", "id < 9", "16 >= id", "id=19",
            "id >= 15 AND id < 15", "id>5 AND id>20", "id<23 AND id<=23",
            "id BETWEEN 13 AND 18", "id BETWEEN 25 AND 8", "id>2 AND k=1",
            "id<=32 AND g='A'", "id>9223372036854775807", "id>=-100",
        ],
    ):
        clause = " WHERE " + predicate if predicate else ""
        for projection, key in [("id", "1"), ("id AS cursor,g,k", "cursor")]:
            yield (f"SELECT {projection} FROM t{clause} ORDER BY {key} {direction} "
                   f"LIMIT 6 OFFSET {offset}")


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


def binary_json(binary, path, sqlite, rng):
    if sqlite3.sqlite_version_info < (3, 45, 0):
        print("SQLite predates JSONB, skipping binary interchange")
        return
    # Exercise both sides as the producer. Different header widths, escaping
    # and spellings of the same number can all be valid encodings.
    values = [None, True, False, -2147483648, 2**63 - 1, -(2**63), 2**64 + 1,
              9.5e-128, -1.25, "\n\t\"\\", "a\x00b", "تهران 🌊", [], {},
              {"a.b": [1, True, {}, {"📦": "😊"}], "a'\"b": -1}]
    for size in (0, 1, 10, 11, 12, 13, 254, 255, 256, 257, 65535, 65536):
        values.append("z" * size)
    for _ in range(64):
        values.append([rng.choice(values[:15]), {"x": rng.choice(values[:15])},
                       rng.randrange(-(2**63), 2**63)])
    cases = []
    for i, value in enumerate(values):
        text = json.dumps(value, ensure_ascii=i % 2 == 0).replace("'", "''")
        cases.append((f"jsonb('{text}')", "", value))
    for expr, source in [
        ("jsonb_group_array(json_array(g,v))", " FROM t"),
        ("jsonb_group_object(id,jsonb_array(k,v))", " FROM t"),
        ("jsonb_set('{\"a\":[1,2]}','$.a[#]',jsonb_object('b',4))", ""),
        ("jsonb_extract(jsonb('[1,[true,null]]'),'$[1]')", ""),
    ]:
        expected = sqlite.execute(f"SELECT json({expr}){source}").fetchone()[0]
        cases.append((expr, source, json.loads(expected)))
    send, receive = [], []
    for expr, source, _ in cases:
        encoded = sqlite.execute(f"SELECT {expr}{source}").fetchone()[0]
        receive.append(f"SELECT json(x'{encoded.hex()}'),json_valid(x'{encoded.hex()}',8)")
        send.append(f"SELECT hex({expr}){source}")
    data = run(binary, path, ";\n".join(receive + send) + ";\n")
    assert len(data) == 2 * len(cases)
    for i, (_, _, expected) in enumerate(cases):
        actual, valid = data[i]
        if valid != "1" or json.loads(actual) != expected:
            raise AssertionError(f"SQLite to RUSQL JSONB case {i}: {actual[:120]!r}")
        blob = bytes.fromhex(data[len(cases) + i][0])
        actual, valid = sqlite.execute('SELECT json(?1),json_valid(?1,8)', (blob,)).fetchone()
        if valid != 1 or json.loads(actual) != expected:
            raise AssertionError(f"RUSQL to SQLite JSONB case {i}: {actual[:120]!r}")
    print(f"SQLite {sqlite3.sqlite_version}, {len(cases)} JSONB values matched in both directions")


def json_tables(binary, path, sqlite, rng):
    if sqlite3.sqlite_version_info < (3, 38, 0):
        print("SQLite predates built-in JSON support, skipping table functions")
        return
    cases = [None, True, False, 0, -3, 3.25, "a,b", "تهران 🌊", [], {},
             {"a.b": [1, True, {}, {"b": 3}], "x y": -1},
             {"9": "a", "a1": None, "a_b": {}, "": [42]}]
    for _ in range(24):
        cases.append([rng.choice(cases[:12]), {"data": rng.choice(cases[:12])},
                      rng.randrange(-(2**48), 2**48)])
    statements = []
    functions = ["json_each", "json_tree"]
    if sqlite3.sqlite_version_info >= (3, 51, 0):
        functions.extend(["jsonb_each", "jsonb_tree"])
    for fn in functions:
        # Numeric ids depend on the traversal implementation. Compare them
        # only for equivalent JSONB input on versions using byte offsets.
        binary_input = sqlite3.sqlite_version_info >= (3, 45, 0)
        ids = ",id,parent" if binary_input else ",parent IS NULL"
        output = "CASE WHEN typeof(value)='blob' THEN json(value) ELSE value END"
        columns = f"key,typeof(value),{output},type,atom,fullkey,path{ids}"
        for value in cases:
            text = json.dumps(value, ensure_ascii=False, separators=(",", ":"))
            expr = "'" + text.replace("'", "''") + "'"
            if binary_input:
                raw = sqlite.execute("SELECT jsonb(?)", (text,)).fetchone()[0]
                expr = f"X'{raw.hex()}'"
            statements.append(f"SELECT {columns} FROM {fn}({expr})")
        for root in ("$.a", "$.a[0]", "$.missing"):
            statements.append(f"SELECT key,type,atom,fullkey,path FROM {fn}"
                              f"('{{\"a\":[0,true,{{\"b\":7}}]}}','{root}')")
    statements.extend([
        "SELECT t.id,j.key,j.value FROM t JOIN json_each(json_array(t.v,t.k)) j ORDER BY t.id,j.key",
        "SELECT t.id,j.value FROM t LEFT JOIN json_each(json_array(t.k)) j ON j.value>0 ORDER BY t.id",
        "SELECT a.key,b.value FROM json_each('[[2,3],[],[4]]') a,json_each(a.value) b ORDER BY a.key,b.key",
        "SELECT t.id,(SELECT sum(value) FROM json_each(json_array(t.k,t.v))) FROM t ORDER BY t.id",
        "SELECT p.fullkey,c.fullkey,c.atom FROM json_tree('[2,[3,4]]') p "
        "JOIN json_tree('[2,[3,4]]') c ON p.id=c.parent ORDER BY c.fullkey",
    ])
    verify(binary, path, sqlite, statements)


def foreign_keys(binary, folder):
    path = folder / "foreign.db"
    sqlite = sqlite3.connect(":memory:")
    setup = """
    PRAGMA foreign_keys=OFF;
    CREATE TABLE p(a TEXT COLLATE NOCASE, b INTEGER, PRIMARY KEY(a,b));
    CREATE TABLE q(id INTEGER PRIMARY KEY);
    CREATE TABLE child(id INTEGER PRIMARY KEY,x TEXT, y INTEGER,z INTEGER REFERENCES q(id),
        FOREIGN KEY(x,y) REFERENCES p ON UPDATE CASCADE ON DELETE CASCADE);
    INSERT INTO p VALUES ('Abc',12);
    INSERT INTO q VALUES(3);
    INSERT INTO child VALUES(1,'abc',12,3),(2,'ABC',NULL,NULL),(5,'missing',12,5),(99,'abc',13,NULL);
    """
    sqlite.executescript(setup)
    run(binary, path, setup)
    verify(binary, path, sqlite, [
        "PRAGMA foreign_key_list(child)", "PRAGMA foreign_key_check",
        "PRAGMA foreign_key_check('child')", "PRAGMA foreign_key_check(p)",
    ])
    sqlite.close()


def import_sqlite(binary, folder):
    # With 512-byte pages many rows are on interior pages and many payloads
    # cross the index b-tree's much smaller overflow threshold.
    for page, encoding in [(512, 'UTF-8'), (1024, 'UTF-16be'), (4096, 'UTF-16le'), (65536, 'UTF-8')]:
        source = folder / f"source-{page}.sqlite"
        dest = folder / f"copy-{page}.db"
        sqlite = sqlite3.connect(source)
        strict = ", STRICT" if sqlite3.sqlite_version_info >= (3, 37) else ""
        sqlite.executescript(f"""
            PRAGMA page_size={page}; PRAGMA encoding='{encoding}'; PRAGMA user_version=-7000;
            CREATE TABLE items(payload BLOB, part INTEGER, note TEXT, code TEXT COLLATE NOCASE,
                               CONSTRAINT key_pair PRIMARY KEY(code DESC, part ASC)) WITHOUT ROWID{strict};
            CREATE TABLE singles(note TEXT, k INTEGER PRIMARY KEY DESC) WITHOUT ROWID;
            CREATE TABLE empty(k TEXT PRIMARY KEY) WITHOUT ROWID;
            CREATE TABLE normal(k INTEGER PRIMARY KEY, v TEXT);
            INSERT INTO normal VALUES(-101, 'rowid');
            INSERT INTO singles VALUES('low', -9223372036854775808),('high',9223372036854775807), ('zero', 0);
        """)
        rows = [(bytes([i % 256]) * (3100 if i % 31 == 0 else i % 153), i % 19,
                 'تهران 🌊' + str(i), f'Code{i // 19:03d}') for i in range(521)]
        sqlite.executemany('INSERT INTO items VALUES(?,?,?,?)', rows)
        sqlite.executescript("""
            ALTER TABLE items ADD COLUMN extra TEXT DEFAULT 'old';
            UPDATE items SET extra = 'new' WHERE part = 1;
            CREATE INDEX secondary ON items(part DESC, note ASC);
            CREATE VIEW selected AS SELECT part, code FROM items WHERE part=3;
        """)
        sqlite.close()
        original = source.read_bytes()
        result = subprocess.run([binary, str(dest), '--import', str(source)],
                                text=True, capture_output=True, check=False)
        if result.returncode:
            raise AssertionError(result.stderr or result.stdout)
        assert source.read_bytes() == original
        sqlite = sqlite3.connect(f'{source.as_uri()}?mode=ro', uri=True)
        verify(binary, dest, sqlite, [
            'PRAGMA user_version', 'SELECT * FROM normal', 'SELECT * FROM singles ORDER BY k',
            'SELECT hex(payload),part,note,code,extra FROM items ORDER BY code,part',
            "SELECT note FROM items WHERE code='code010' AND part=2",
            'SELECT count(*) FROM empty', 'SELECT * FROM selected ORDER BY code',
            'PRAGMA integrity_check',
        ])
        sqlite.close()

    # A database containing only a version header has no text encoding yet.
    source = folder / 'version.sqlite'
    dest = folder / 'version.db'
    sqlite = sqlite3.connect(source)
    sqlite.execute('PRAGMA user_version=2147483647')
    sqlite.close()
    result = subprocess.run([binary, str(dest), '--import', str(source)],
                            text=True, capture_output=True, check=False)
    if result.returncode:
        raise AssertionError(result.stderr or result.stdout)
    assert run(binary, dest, 'PRAGMA user_version;') == [['2147483647']]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", nargs="?", default="target/debug/rusql")
    parser.add_argument("--seed", type=int, default=20261222)
    args = parser.parse_args()
    csv.field_size_limit(1024 * 1024)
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
        verify(args.binary, path, sqlite, pages())
        verify(args.binary, path, sqlite, windows())
        verify(args.binary, path, sqlite, aggregates())
        binary_json(args.binary, path, sqlite, rng)
        json_tables(args.binary, path, sqlite, rng)
        import_sqlite(args.binary, pathlib.Path(temp))
        foreign_keys(args.binary, pathlib.Path(temp))
    sqlite.close()


if __name__ == "__main__":
    main()
