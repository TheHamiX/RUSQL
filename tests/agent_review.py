"""Exercise the trusted MCP host example with an actual subprocess."""

import json
import os
import subprocess
import tempfile
from pathlib import Path

BIN = Path(
    os.environ.get(
        "RUSQL_BIN", Path(__file__).resolve().parents[1] / "target/debug/rusql"
    )
)
EXAMPLE = BIN.parent / "examples" / ("reviewed_agent" + BIN.suffix)


def run(db):
    subprocess.run(
        [
            BIN,
            db,
            "-e",
            "CREATE TABLE tasks(id INTEGER PRIMARY KEY, title TEXT NOT NULL)",
        ],
        check=True,
        timeout=5,
    )
    with subprocess.Popen(
        [EXAMPLE, db, "7", "Ship"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    ) as server:

        def call(op, **args):
            req = {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {},
                    },
                    "name": "rusql_" + op,
                    "arguments": args,
                },
            }
            server.stdin.write(json.dumps(req) + "\n")
            server.stdin.flush()
            return json.loads(server.stdout.readline())["result"]["structuredContent"]

        assert call("schema")["approval_required"]
        for values in [[6, "Ship"], [7, "Wrong"], [7, "Ship"]]:
            staged = call(
                "preview",
                statements=[
                    {"sql": "INSERT INTO tasks VALUES (?,?)", "params": values}
                ],
            )
            result = call("commit", preview_id=staged["preview_id"])
            if values == [7, "Ship"]:
                assert result["affected"] == 1, result
            else:
                assert result["error"]["code"] == "approval_denied", result
                assert call("query", sql="SELECT * FROM tasks")["rows"] == []
        server.stdin.close()
        assert server.wait(timeout=5) == 0
    request = '{"op":"query","sql":"SELECT * FROM tasks"}\n'
    response = subprocess.check_output(
        [BIN, "--agent", db], input=request, text=True, timeout=5
    )
    assert json.loads(response)["result"]["rows"] == [[7, "Ship"]]
    print("Host rejected two proposals and committed only the approved row.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        run(Path(directory) / "demo.db")
