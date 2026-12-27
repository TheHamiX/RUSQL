"""Smoke test for the Python SDK against a built rusql binary."""
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdk" / "python"))
os.environ.setdefault("RUSQL_BIN", str(ROOT / "target" / "debug" / "rusql"))

from rusql import connect


def main():
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "sdk.db"
        with connect(path, read_only=False, allow_schema=True, create=True) as db:
            result = db.preview(
                "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); "
                "INSERT INTO t VALUES(1, 'ada')"
            )
            assert result["preview_id"]
            db.commit()
        with connect(path) as db:
            cursor = db.execute("SELECT id, name FROM t WHERE id = ?", [1])
            assert cursor.fetchone() == (1, "ada")
            assert cursor.fetchall() == []
            assert db.schema()["tables"]
    print("python sdk smoke ok")


if __name__ == "__main__":
    main()
