"""Smoke test for the Python SDK against a built rusql binary."""
import os
import tempfile
from pathlib import Path

from rusql import connect


def main():
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "sdk.db"
        with connect(path, read_only=False) as db:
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
