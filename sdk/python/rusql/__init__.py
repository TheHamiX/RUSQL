"""Thin DB-API-like Python binding over the rusql --agent JSON-lines protocol.

No third-party dependencies. The rusql binary must be on PATH or configured
with the RUSQL_BIN environment variable.
"""
from __future__ import annotations

import json
import os
import subprocess
from pathlib import Path


class Error(Exception):
    def __init__(self, code: str, message: str):
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message


class Cursor:
    def __init__(self, conn: "Connection", result: dict):
        self._conn = conn
        self._rows = list(result.get("rows", []))
        self.description = [(name, None, None, None, None, None, None)
                            for name in result.get("columns", [])]
        self.rowcount = result.get("row_count", 0)
        self.truncated = bool(result.get("truncated", False))
        self._index = 0

    def execute(self, sql: str, params=None):
        self._rows = []
        self._index = 0
        result = self._conn.call("query", sql=sql, params=params or [])
        self.__init__(self._conn, result)
        return self

    def fetchone(self):
        if self._index >= len(self._rows):
            return None
        row = tuple(_normalize(v) for v in self._rows[self._index])
        self._index += 1
        return row

    def fetchall(self):
        out = []
        while True:
            row = self.fetchone()
            if row is None:
                return out
            out.append(row)

    def close(self):
        pass


def _normalize(value):
    if isinstance(value, dict):
        if set(value) == {"blob"}:
            return bytes.fromhex(value["blob"])
        if set(value) == {"integer"}:
            return int(value["integer"])
    return value


class Connection:
    def __init__(
        self,
        path,
        *,
        read_only: bool = True,
        rusql_bin: str | None = None,
        allow_schema: bool = False,
        create: bool = False,
    ):
        self.path = str(Path(path))
        binary = rusql_bin or os.environ.get("RUSQL_BIN", "rusql")
        args = [binary, "--agent", self.path]
        if not read_only:
            args.append("--allow-write")
            if allow_schema:
                args.append("--allow-schema")
            if create:
                args.append("--create")
        self._proc = subprocess.Popen(
            args,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )
        self._next_id = 0
        self._preview_id = None

    def call(self, op: str, **fields):
        self._next_id += 1
        request = {"id": self._next_id, "op": op, **fields}
        if not self._proc.stdin or not self._proc.stdout:
            raise Error("closed", "connection is closed")
        self._proc.stdin.write(json.dumps(request, separators=(",", ":")) + "\n")
        self._proc.stdin.flush()
        line = self._proc.stdout.readline()
        if not line:
            raise Error("closed", "rusql agent closed the connection")
        reply = json.loads(line)
        if not reply.get("ok"):
            error = reply.get("error", {})
            raise Error(error.get("code", "error"), error.get("message", "unknown"))
        return reply.get("result", {})

    def cursor(self):
        return Cursor(self, {})

    def execute(self, sql: str, params=None):
        """Run one read query and return its Cursor."""
        return self.cursor().execute(sql, params)

    def schema(self):
        return self.call("schema")

    def explain(self, sql: str, params=None):
        return self.call("explain", sql=sql, params=params or [])

    def preview(self, sql: str, params=None):
        statements = []
        for part in _split_statements(sql):
            statement = {"sql": part}
            if params:
                statement["params"] = params
            statements.append(statement)
        result = self.call("preview", statements=statements)
        self._preview_id = result.get("preview_id")
        return result

    def commit(self):
        if not self._preview_id:
            raise Error("no_preview", "call preview() before commit()")
        result = self.call("commit", preview_id=self._preview_id)
        self._preview_id = None
        return result

    def discard(self):
        if self._preview_id:
            result = self.call("discard", preview_id=self._preview_id)
            self._preview_id = None
            return result
        return {"discarded": False}

    def close(self):
        if self._proc.poll() is None:
            try:
                self._proc.stdin.close()
            except Exception:
                pass
            self._proc.wait(timeout=10)
        self._proc = None

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        if self._preview_id:
            try:
                self.discard()
            except Exception:
                pass
        self.close()


def _split_statements(sql):
    parts = []
    current = []
    quote = None
    for ch in sql:
        current.append(ch)
        if quote:
            if ch == quote:
                quote = None
        elif ch in ("'", '"'):
            quote = ch
        elif ch == ";":
            part = "".join(current).strip()
            if part.endswith(";"):
                part = part[:-1].strip()
            if part:
                parts.append(part)
            current = []
    part = "".join(current).strip()
    if part:
        parts.append(part)
    return parts


def connect(path, **kwargs):
    return Connection(path, **kwargs)
