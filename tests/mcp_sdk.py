"""Optional MCP interoperability check using the official Python SDK.

Build the CLI first. Point RUSQL_BIN at a different build if needed.
All writes go to a fresh temporary database.
"""

import importlib.metadata
import os
import pathlib
import tempfile

import anyio
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client


async def main():
    print("SDK", importlib.metadata.version("mcp"))
    binary = pathlib.Path(os.environ.get("RUSQL_BIN", "target/debug/rusql")).resolve()
    with tempfile.TemporaryDirectory() as d:
        db = str(pathlib.Path(d) / "test.db")
        await anyio.run_process(
            [
                str(binary),
                db,
                "--atomic",
                "-e",
                "CREATE TABLE items(n INT PRIMARY KEY, label TEXT);INSERT INTO items VALUES(1,'a'),(2,'b')",
            ],
            check=True,
        )
        for flag in ["--preview-only", "--allow-write", "read"]:
            params = StdioServerParameters(
                command=str(binary),
                args=["--mcp", db] + ([flag] if flag != "read" else []),
            )
            async with stdio_client(params) as (r, w), ClientSession(r, w) as s:
                if hasattr(s, "discover"):
                    init = await s.discover()
                else:
                    init = await s.initialize()
                print(
                    "version",
                    getattr(
                        s, "protocol_version", getattr(init, "protocolVersion", "?")
                    ),
                )
                tools = (await s.list_tools()).tools
                print("tools", [t.name for t in tools])
                assert (
                    len(tools)
                    == {"--preview-only": 5, "--allow-write": 6, "read": 3}[flag]
                )
                if hasattr(s, "list_resources"):
                    resources = (await s.list_resources()).resources
                    assert any(str(getattr(r, "uri", "")) == "rusql://schema" for r in resources)
                    content = await s.read_resource("rusql://schema")
                    assert content.contents
                if hasattr(s, "list_prompts"):
                    prompts = (await s.list_prompts()).prompts
                    assert any(p.name == "review_changes" for p in prompts)

                async def call(op, **params):
                    result = await s.call_tool("rusql_" + op, params)
                    data = getattr(
                        result,
                        "structured_content",
                        getattr(result, "structuredContent", None),
                    )
                    assert data and "error" not in data, result
                    return data

                schema = await call("schema")
                rows = (
                    await call(
                        "query", sql="SELECT label FROM items WHERE n=?", params=[2]
                    )
                )["rows"]
                assert rows == [["b" if flag != "read" else "ready"]]
                if flag != "read":
                    p = await call(
                        "preview",
                        commit_seq=schema["commit_seq"],
                        statements=[
                            {
                                "sql": "UPDATE items SET label=? WHERE n=?",
                                "params": ["ready", 2],
                                "expect_rows": 1,
                            }
                        ],
                    )
                    assert (
                        await call(
                            "query",
                            sql="SELECT label FROM items WHERE n=2",
                            preview_id=p["preview_id"],
                        )
                    )["rows"] == [["ready"]]
                    if flag == "--allow-write":
                        print(
                            "receipt",
                            await call("commit", preview_id=p["preview_id"]),
                        )
                    else:
                        assert (await call("discard", preview_id=p["preview_id"]))[
                            "discarded"
                        ]
        print("PASS")


if __name__ == "__main__":
    anyio.run(main)
