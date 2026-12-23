"""End-to-end checks for the persistent agent transport. Python stdlib only."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("RUSQL_BIN", ROOT / "target" / "debug" / "rusql"))


class Server:
    def __init__(self, db, *flags, protocol="--agent"):
        self.process = subprocess.Popen(
            [str(BIN), protocol, str(db), *flags],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
        )

    def send(self, payload):
        line = (
            payload
            if isinstance(payload, str)
            else json.dumps(payload, ensure_ascii=False)
        )
        self.process.stdin.write(line + "\n")
        self.process.stdin.flush()

    def call(self, request):
        self.send(request)
        line = self.process.stdout.readline()
        if not line:
            raise AssertionError("agent exited: " + self.process.stderr.read())
        return json.loads(line)

    def result(self, op, **kwargs):
        response = self.call({"id": 1, "op": op, **kwargs})
        assert response.get("id") == 1 and response["ok"], response
        return response["result"]

    def error(self, code, op, **kwargs):
        response = self.call({"id": "e", "op": op, **kwargs})
        assert not response["ok"] and response.get("id") == "e", response
        assert response["error"]["code"] == code, response
        return response["error"]

    def close(self):
        if self.process.poll() is not None:
            self.process.communicate(timeout=5)
            return
        out, err = self.process.communicate(timeout=5)
        assert self.process.returncode == 0 and not out and not err, (out, err)


class AgentTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.db = Path(self.tmp.name) / "tasks.db"
        self.sql("""
            CREATE TABLE teams(id INTEGER PRIMARY KEY, name TEXT UNIQUE);
            CREATE TABLE tasks(id INTEGER PRIMARY KEY, team INTEGER REFERENCES teams(id), body TEXT NOT NULL);
            CREATE INDEX by_team ON tasks(team);
            INSERT INTO teams VALUES (1,'backend'),(2,'ml');
            INSERT INTO tasks VALUES (1,1,'one'),(2,2,'سلام'),(3,2,'three');
            CREATE VIEW names AS SELECT name FROM teams;
        """)

    def sql(self, text):
        subprocess.run(
            [str(BIN), str(self.db), "--atomic", "-e", text],
            check=True,
            stdout=subprocess.DEVNULL,
            timeout=10,
        )

    def server(self, *args, **kwargs):
        server = Server(self.db, *args, **kwargs)
        self.addCleanup(server.close)
        return server

    def test_mcp_handshake_and_capabilities_follow_host_grants(self):
        a = self.server(protocol="--mcp")

        def rpc(method, params=None):
            return a.call(
                {"jsonrpc": "2.0", "id": 7, "method": method, "params": params or {}}
            )

        self.assertEqual(a.call("{")["error"]["code"], -32700)
        self.assertEqual(rpc("tools/list")["error"]["code"], -32600)
        init = rpc(
            "initialize",
            {
                "clientInfo": {"name": "tests", "version": "1"},
                "capabilities": {},
                "protocolVersion": "2025-11-25",
            },
        )
        self.assertEqual(init["result"]["protocolVersion"], "2025-11-25")
        a.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        self.assertEqual(rpc("ping")["result"], {})
        tools = rpc("tools/list")["result"]["tools"]
        self.assertEqual(
            [t["name"] for t in tools], ["rusql_schema", "rusql_query", "rusql_explain"]
        )
        for t in tools:
            self.assertTrue(t["annotations"]["readOnlyHint"])
            self.assertFalse(t["annotations"]["openWorldHint"])
            self.assertFalse(t["inputSchema"]["additionalProperties"])
            self.assertNotIn("preview_id", t["inputSchema"]["properties"])
            self.assertEqual(
                t["inputSchema"]["properties"]["commit_seq"]["type"], "string"
            )
        self.assertEqual(
            rpc("tools/call", {"name": "rusql_commit"})["error"]["code"], -32602
        )
        self.assertEqual(rpc("unknown")["error"]["code"], -32601)
        denied = rpc(
            "tools/call",
            {"name": "rusql_query", "arguments": {"sql": "DELETE FROM tasks"}},
        )["result"]
        self.assertTrue(denied["isError"])
        self.assertEqual(denied["structuredContent"]["error"]["code"], "not_allowed")
        query = rpc(
            "tools/call",
            {
                "name": "rusql_query",
                "arguments": {
                    "sql": "SELECT body FROM tasks WHERE id=?",
                    "params": [2],
                },
            },
        )
        self.assertEqual(query["id"], 7)
        result = query["result"]
        self.assertEqual(result["structuredContent"]["rows"], [["سلام"]])
        self.assertEqual(
            json.loads(result["content"][0]["text"]), result["structuredContent"]
        )

    def test_mcp_modern_request_metadata_and_write_flow(self):
        a = self.server("--allow-write", protocol="--mcp")

        def rpc(method, version="2026-07-28", **kwargs):
            meta = {
                "io.modelcontextprotocol/protocolVersion": version,
                "io.modelcontextprotocol/clientCapabilities": {},
            }
            return a.call(
                {
                    "jsonrpc": "2.0",
                    "id": "x",
                    "method": method,
                    "params": {"_meta": meta, **kwargs},
                }
            )

        self.assertEqual(
            rpc("tools/list", version="1900-01-01")["error"]["code"], -32022
        )
        d = rpc("server/discover")["result"]
        self.assertIn("2026-07-28", d["supportedVersions"])
        self.assertEqual(d["cacheScope"], "private")
        self.assertEqual(d["resultType"], "complete")
        tools = rpc("tools/list")["result"]["tools"]
        self.assertEqual(len(tools), 6)
        self.assertIn("rusql_commit", [x["name"] for x in tools])

        def call(op, **kwargs):
            value = rpc("tools/call", name="rusql_" + op, arguments=kwargs)["result"]
            self.assertEqual(value["resultType"], "complete")
            self.assertFalse(value["isError"], value)
            return value["structuredContent"]

        draft = call(
            "preview",
            statements=[
                {"sql": "DELETE FROM tasks WHERE id=?", "params": [3], "expect_rows": 1}
            ],
        )
        token = draft["preview_id"]
        self.assertEqual(
            call("query", sql="SELECT count(*) FROM tasks", preview_id=token)["rows"],
            [[2]],
        )
        receipt = call("commit", preview_id=token)
        self.assertEqual(receipt["affected"], 1)
        a.close()
        a = self.server("--preview-only", protocol="--mcp")
        names = [t["name"] for t in rpc("tools/list")["result"]["tools"]]
        self.assertIn("rusql_discard", names)
        self.assertNotIn("rusql_commit", names)
        self.assertEqual(call("query", sql="SELECT count(*) FROM tasks")["rows"], [[2]])
        a.close()
        a = self.server(
            "--preview-only",
            "--insert-only",
            "--table",
            "teams",
            "--write-table",
            "tasks",
            protocol="--mcp",
        )
        tools = rpc("tools/list")["result"]["tools"]
        preview = next(t for t in tools if t["name"] == "rusql_preview")
        self.assertIn("INSERT VALUES only", preview["description"])
        self.assertNotIn("UPDATE/DELETE", preview["description"])
        self.assertEqual(call("schema")["write_tables"], ["tasks"])
        for sql in ["INSERT INTO teams VALUES(3,'ml')", "DELETE FROM tasks WHERE id=1"]:
            result = rpc(
                "tools/call",
                name="rusql_preview",
                arguments={"statements": [{"sql": sql, "expect_rows": 1}]},
            )["result"]
            self.assertTrue(result["isError"])
            self.assertEqual(
                result["structuredContent"]["error"]["code"], "not_allowed"
            )

    def test_mcp_cancellation_does_not_poison_next_request(self):
        a = self.server("--max-steps", "1000000000", protocol="--mcp")
        meta = {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        }
        sql = "WITH RECURSIVE counter(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM counter WHERE n<950) SELECT sum(a.n * b.n) FROM counter a JOIN counter b ON 1=1"
        a.send(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "_meta": meta,
                    "name": "rusql_query",
                    "arguments": {"sql": sql},
                },
            }
        )
        a.send(
            {
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": 1},
            }
        )
        response = a.call(
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "_meta": meta,
                    "name": "rusql_query",
                    "arguments": {"sql": "SELECT 2"},
                },
            }
        )
        self.assertEqual(response["id"], 2, response)
        self.assertEqual(response["result"]["structuredContent"]["rows"], [[2]])

    def test_preview_review_commit_and_retry(self):
        a = self.server("--allow-write", "--table", "tasks", "--max-changes", "4")
        self.assertEqual(a.result("schema")["access"], "write")
        q = "SELECT id, body FROM tasks ORDER BY id"
        before = a.result("query", sql=q)
        a.error(
            "stale_snapshot",
            "preview",
            commit_seq="0",
            statements=[{"sql": "DELETE FROM tasks WHERE id=1", "expect_rows": 1}],
        )
        patch = [
            {
                "sql": "INSERT INTO tasks VALUES(?, ?, ?)",
                "many": [[4, 1, "next"], [5, 1, "draft"]],
            },
            {
                "sql": "UPDATE tasks SET body=:b WHERE id=:n",
                "params": {":b": "done", ":n": 2},
                "expect_rows": 1,
            },
            {"sql": "DELETE FROM tasks WHERE id=?", "params": [5], "expect_rows": 1},
        ]
        draft = a.result("preview", statements=patch, commit_seq=before["commit_seq"])
        self.assertEqual(draft["affected"], 4)
        token = draft["preview_id"]
        self.assertEqual(a.result("query", sql=q), before)
        reviewed = a.result("query", sql=q, preview_id=token)
        self.assertEqual(
            reviewed["rows"], [[1, "one"], [2, "done"], [3, "three"], [4, "next"]]
        )
        a.error("preview_pending", "preview", statements=patch)
        a.error("invalid_preview", "commit", preview_id="wrong")
        a.error("invalid_request", "commit", preview_id=token, statements=patch)
        receipt = a.result("commit", preview_id=token)
        self.assertEqual(int(receipt["commit_seq"]), int(before["commit_seq"]) + 1)
        self.assertEqual(receipt["affected"], 4)
        for op, args in (
            ("schema", {}),
            ("query", {"sql": q}),
            ("explain", {"sql": q}),
        ):
            a.error("stale_snapshot", op, commit_seq=before["commit_seq"], **args)
            current = a.result(op, commit_seq=receipt["commit_seq"], **args)
            self.assertEqual(current["commit_seq"], receipt["commit_seq"])
        a.error("invalid_preview", "commit", preview_id=token)
        a.error("invalid_preview", "query", preview_id=token, sql=q)
        a.close()
        b = self.server()
        self.assertEqual(b.result("query", sql=q)["rows"], reviewed["rows"])

    def test_discarded_previews_reuse_private_pages(self):
        a = self.server("--allow-write", "--table", "tasks", "--max-changes", "30")
        path = Path(str(self.db) + ".pages")
        before = a.result("query", sql="SELECT count(*) FROM tasks")
        sizes = [path.stat().st_size]
        for i in range(24):
            batch = [[n, 1, f"draft-{i}-{n}" + "x" * 4200] for n in range(10, 34)]
            p = a.result(
                "preview",
                statements=[{"sql": "INSERT INTO tasks VALUES(?,?,?)", "many": batch}],
            )
            token = p["preview_id"]
            self.assertEqual(
                a.result(
                    "query", sql="SELECT body FROM tasks WHERE id=10", preview_id=token
                )["rows"],
                [[batch[0][2]]],
            )
            a.result("discard", preview_id=token)
            sizes.append(path.stat().st_size)
        self.assertEqual(a.result("query", sql="SELECT count(*) FROM tasks"), before)
        a.close()
        self.assertLessEqual(sizes[-1] - sizes[0], 3 * (sizes[1] - sizes[0]), sizes)

    def test_count_guards_stop_before_mutation_and_large_scans(self):
        self.sql(
            "CREATE TABLE draft(id INTEGER PRIMARY KEY, note TEXT NOT NULL); INSERT INTO draft VALUES "
            + ",".join(f"({n},'original')" for n in range(800))
        )
        a = self.server(
            "--allow-write",
            "--table",
            "draft",
            "--max-steps",
            "80",
            "--max-changes",
            "5",
        )
        pages = Path(str(self.db) + ".pages")
        before = pages.stat().st_size
        for sql, params, expected in [
            ("UPDATE draft SET note=NULL WHERE id>=?", [0], 1),
            ("DELETE FROM draft WHERE note=:all", {":all": "original"}, 2),
            ("UPDATE draft SET note=NULL WHERE id=3", [], 2),
            ("DELETE FROM draft WHERE id<=?", [0], 0),
            ("UPDATE draft SET note=NULL WHERE id=3", [], 0),
        ]:
            a.error(
                "row_count_mismatch",
                "preview",
                statements=[{"sql": sql, "params": params, "expect_rows": expected}],
            )
            self.assertEqual(pages.stat().st_size, before)
        self.assertEqual(
            a.result("query", sql="SELECT note FROM draft WHERE id=3")["rows"],
            [["original"]],
        )
        a.error(
            "limit_exceeded",
            "preview",
            statements=[{"sql": "DELETE FROM draft WHERE id>=0", "expect_rows": 5}],
        )
        self.assertEqual(pages.stat().st_size, before)
        a.error(
            "limit_exceeded",
            "preview",
            statements=[
                {"sql": "DELETE FROM draft WHERE note='absent'", "expect_rows": 1}
            ],
        )
        self.assertEqual(pages.stat().st_size, before)
        a.close()
        b = self.server("--allow-write", "--table", "draft")
        p = b.result(
            "preview",
            statements=[
                {
                    "sql": "UPDATE draft SET note='original' WHERE id<2",
                    "expect_rows": 2,
                },
                {"sql": "DELETE FROM draft WHERE id<0", "expect_rows": 0},
            ],
        )
        self.assertEqual(p["affected"], 2)
        b.result("discard", preview_id=p["preview_id"])

    def test_known_counts_are_checked_before_writes(self):
        a = self.server("--allow-write", "--allow-schema", "--max-changes", "4")
        pages = Path(str(self.db) + ".pages")
        before = pages.stat().st_size
        # Both INSERTs would fail their constraints if actually evaluated.
        for step in [
            {"sql": "INSERT INTO tasks VALUES (4,1,'draft'),(1,1,NULL)"},
            {
                "sql": "INSERT INTO tasks VALUES (?,?,?)",
                "many": [[4, 1, "draft"], [1, 1, None]],
            },
            {"sql": "CREATE TABLE tasks(id INT)"},
            {"sql": "CREATE INDEX by_team ON tasks(team)"},
        ]:
            a.error(
                "row_count_mismatch", "preview", statements=[dict(step, expect_rows=1)]
            )
            self.assertEqual(pages.stat().st_size, before)
        p = a.result(
            "preview",
            statements=[
                {"sql": "CREATE TABLE extra(id INT)", "expect_rows": 0},
                {
                    "sql": "INSERT INTO extra VALUES (?), (?)",
                    "params": [1, 2],
                    "expect_rows": 2,
                },
                {
                    "sql": "INSERT INTO extra VALUES (?)",
                    "many": [[3], [4]],
                    "expect_rows": 2,
                },
            ],
        )
        self.assertEqual(p["affected"], 4)
        a.result("discard", preview_id=p["preview_id"])

    def test_guarded_failures_are_atomic(self):
        a = self.server("--allow-write", "--table", "tasks", "--max-changes", "2")
        q = "SELECT count(*) FROM tasks"
        before = a.result("query", sql=q)
        add = {"sql": "INSERT INTO tasks VALUES(4,1,'four')"}
        for sql in [
            "DROP TABLE tasks",
            "CREATE TABLE x(x INT)",
            "UPDATE tasks SET body='all'",
            "DELETE FROM tasks",
            "UPDATE teams SET name='hidden' WHERE id=1",
            "ATTACH 'other' AS files",
            "BEGIN",
            "COMMIT",
            "INSERT INTO tasks SELECT 5,id,name FROM teams",
            "PRAGMA foreign_keys=OFF",
            "UPDATE tasks SET body=(SELECT name FROM teams WHERE id=1) WHERE id=1",
            "INSERT OR REPLACE INTO tasks VALUES(1,1,'new')",
            "DELETE FROM tasks WHERE id=1 RETURNING body",
        ]:
            a.error(
                "not_allowed",
                "preview",
                statements=[add, {"sql": sql, "expect_rows": 1}],
            )
        a.error(
            "invalid_request",
            "preview",
            statements=[{"sql": "DELETE FROM tasks WHERE id=1"}],
        )
        a.error(
            "row_count_mismatch",
            "preview",
            statements=[
                add,
                {"sql": "DELETE FROM tasks WHERE id=500", "expect_rows": 1},
            ],
        )
        a.error(
            "limit_exceeded",
            "preview",
            statements=[add, {"sql": "DELETE FROM tasks WHERE id>0", "expect_rows": 1}],
        )
        a.error("sql_error", "preview", statements=[add, add])
        a.error(
            "sql_error",
            "preview",
            statements=[add, {"sql": "INSERT INTO tasks VALUES(5,999,'missing')"}],
        )
        self.assertEqual(a.result("query", sql=q), before)
        draft = a.result("preview", statements=[add])
        token = draft["preview_id"]
        self.assertTrue(a.result("discard", preview_id=token)["discarded"])
        a.error("invalid_preview", "commit", preview_id=token)
        draft = a.result("preview", statements=[add])
        self.assertNotEqual(token, draft["preview_id"])
        a.close()  # EOF also rolls back a live preview.
        self.assertEqual(self.server().result("query", sql=q), before)

    def test_host_can_stage_without_granting_commit(self):
        a = self.server("--preview-only")
        draft = a.result(
            "preview",
            statements=[
                {"sql": "DELETE FROM tasks WHERE id=?", "params": [1], "expect_rows": 1}
            ],
        )
        a.error("not_allowed", "commit", preview_id=draft["preview_id"])
        self.assertTrue(
            a.result("discard", preview_id=draft["preview_id"])["discarded"]
        )
        self.assertEqual(
            a.result("query", sql="SELECT count(*) FROM tasks")["rows"], [[3]]
        )

    def test_new_database_requires_explicit_host_opt_in(self):
        self.db = Path(self.tmp.name) / "new.db"
        for flags in [
            ["--allow-write"],
            ["--create"],
            ["--create", "--allow-write"],
            ["--allow-write", "--preview-only"],
            ["--create", "--allow-write", "--allow-schema", "--table", "t"],
        ]:
            p = subprocess.run(
                [str(BIN), "--agent", str(self.db), *flags],
                input=b"",
                check=False,
                capture_output=True,
                timeout=5,
            )
            self.assertNotEqual(p.returncode, 0)
            self.assertFalse(self.db.exists())
        flags = ["--create", "--allow-write", "--allow-schema"]
        a = self.server(*flags)
        draft = a.result(
            "preview",
            statements=[
                {
                    "sql": "CREATE TABLE notes(id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT NOT NULL)"
                },
                {"sql": "CREATE UNIQUE INDEX by_body ON notes(body)"},
                {
                    "sql": "INSERT INTO notes(body) VALUES(?)",
                    "many": [["first"], ["second"]],
                },
            ],
        )
        token = draft["preview_id"]
        self.assertEqual(a.result("schema")["tables"], [])
        self.assertEqual(
            a.result("schema", preview_id=token)["tables"][0]["name"], "notes"
        )
        self.assertEqual(
            a.result("query", preview_id=token, sql="SELECT * FROM notes ORDER BY id")[
                "rows"
            ],
            [[1, "first"], [2, "second"]],
        )
        a.result("commit", preview_id=token)
        a.close()
        again = subprocess.run(
            [str(BIN), "--agent", str(self.db), *flags],
            input=b"",
            check=False,
            capture_output=True,
            timeout=5,
        )
        self.assertNotEqual(again.returncode, 0)
        self.assertEqual(
            self.server().result("query", sql="SELECT count(*) FROM notes")["rows"],
            [[2]],
        )

    def test_no_implicit_trigger_or_cascade_changes(self):
        self.sql("""CREATE TABLE event_log(i INT);
                    CREATE TRIGGER audit AFTER INSERT ON tasks BEGIN INSERT INTO event_log VALUES(new.id); END;
                    CREATE TABLE subtask(id INT, task INT REFERENCES tasks(id) ON DELETE CASCADE);
                    INSERT INTO subtask VALUES(1,1)""")
        a = self.server("--allow-write")
        for sql in [
            "INSERT INTO tasks VALUES(6,1,'six')",
            "DELETE FROM tasks WHERE id=1",
        ]:
            a.error(
                "not_allowed", "preview", statements=[{"sql": sql, "expect_rows": 1}]
            )
        self.assertEqual(
            a.result("query", sql="SELECT count(*) FROM subtask")["rows"], [[1]]
        )
        self.assertEqual(
            a.result("query", sql="SELECT count(*) FROM event_log")["rows"], [[0]]
        )

    def test_explicit_write_tables_narrow_mutations_and_preserve_join_read_access(self):
        self.sql("CREATE TABLE internal(id INT); INSERT INTO internal VALUES (7)")
        a = self.server("--allow-write", "--table", "teams", "--write-table", "TaSkS")
        s = a.result("schema", names_only=True)
        self.assertEqual(s["tables"], ["tasks", "teams"])
        self.assertEqual(s["views"], [])
        self.assertEqual(s["write_tables"], ["tasks"])
        self.assertFalse(s["insert_only"])
        self.assertEqual(a.result("schema", table="teams")["write_tables"], [])
        self.assertEqual(
            a.result(
                "query",
                sql="SELECT teams.name FROM tasks JOIN teams ON tasks.team=teams.id WHERE tasks.id=1",
            )["rows"],
            [["backend"]],
        )
        a.error("sql_error", "query", sql="SELECT * FROM internal")
        allowed = {"sql": "UPDATE TASKS SET body='new' WHERE id=1", "expect_rows": 1}
        for sql in [
            "INSERT INTO teams VALUES(3, 'unapproved')",
            "UPDATE TEAMS SET name='new' WHERE id=1",
            "DELETE FROM teams WHERE id=2",
            "INSERT INTO internal VALUES(8)",
        ]:
            a.error(
                "not_allowed",
                "preview",
                statements=[allowed, {"sql": sql, "expect_rows": 1}],
            )
            self.assertEqual(
                a.result("query", sql="SELECT body FROM tasks WHERE id=1")["rows"],
                [["one"]],
            )
        p = a.result("preview", statements=[allowed])
        a.result("commit", preview_id=p["preview_id"])
        a.close()
        only = self.server(
            "--preview-only", "--write-table", "tasks", "--write-table", "TASKS"
        )
        s = only.result("schema", names_only=True)
        self.assertEqual(s["tables"], ["tasks"])
        self.assertEqual(s["write_tables"], ["tasks"])
        self.assertEqual(
            only.result("query", sql="SELECT body FROM tasks WHERE id=1")["rows"],
            [["new"]],
        )
        only.error("sql_error", "query", sql="SELECT name FROM teams")
        only.close()
        pair = self.server(
            "--preview-only", "--write-table", "tasks", "--write-table", "teams"
        )
        p = pair.result(
            "preview",
            statements=[
                {"sql": "INSERT INTO teams VALUES(3,'three')"},
                {"sql": "INSERT INTO tasks VALUES(4,3,'paired')"},
            ],
        )
        self.assertEqual(p["affected"], 2)
        pair.result("discard", preview_id=p["preview_id"])

    def test_insert_only_can_append_but_cannot_edit_or_delete(self):
        a = self.server("--allow-write", "--insert-only", "--write-table", "tasks")
        self.assertTrue(a.result("schema")["insert_only"])
        for sql in [
            "UPDATE tasks SET body='x' WHERE id=1",
            "DELETE FROM tasks WHERE id=1",
            "INSERT OR REPLACE INTO tasks VALUES (1, 1, 'new')",
            "CREATE TABLE t(n INT)",
        ]:
            a.error(
                "not_allowed", "preview", statements=[{"sql": sql, "expect_rows": 1}]
            )
        a.error(
            "invalid_request",
            "preview",
            insert_only=False,
            statements=[{"sql": "INSERT INTO tasks VALUES(4,1,'x')"}],
        )
        p = a.result(
            "preview",
            statements=[
                {
                    "sql": "INSERT INTO tasks VALUES(?,?,?)",
                    "many": [[4, 2, "four"], [5, 2, "five"]],
                }
            ],
        )
        a.result("commit", preview_id=p["preview_id"])
        a.close()
        self.assertEqual(
            self.server().result("query", sql="SELECT count(*) FROM tasks")["rows"],
            [[5]],
        )

    def test_existing_only_and_fixed_host_options(self):
        wrong = Path(self.tmp.name) / "typo.db"
        for args in [
            [str(wrong)],
            [str(self.db), "-e", "SELECT 1"],
            [str(self.db), "--max-rows", "0"],
            [str(self.db), "--table", "typo"],
            [str(self.db), "--write-table", "tasks"],
            [str(self.db), "--insert-only"],
            [str(self.db), "--allow-write", "--write-table", "typo"],
            [str(self.db), "--preview-only", "--insert-only", "--insert-only"],
            [
                str(self.db),
                "--preview-only",
                "--allow-schema",
                "--write-table",
                "tasks",
            ],
            [str(self.db), "--allow-write", "--allow-schema", "--insert-only"],
        ]:
            failure = subprocess.run(
                [str(BIN), "--agent", *args],
                input=b"",
                check=False,
                capture_output=True,
                timeout=5,
            )
            self.assertNotEqual(failure.returncode, 0)
            self.assertFalse(failure.stdout)
        self.assertFalse(list(wrong.parent.glob("typo*")))

    def test_discover_query_explain_and_types(self):
        a = self.server("--max-rows", "2")
        s = a.result("schema")
        self.assertEqual(s["access"], "read_only")
        self.assertEqual([t["name"] for t in s["tables"]], ["tasks", "teams"])
        self.assertEqual(s["views"], ["names"])
        t = a.result("schema", table="TASKS")["tables"][0]
        self.assertEqual(t["columns"][0]["type"], "INTEGER")
        self.assertTrue(t["columns"][0]["primary_key"])
        self.assertEqual(t["indexes"][0]["name"], "by_team")
        self.assertIn("teams", str(t["constraints"]))
        r = a.result("query", sql="SELECT body,id FROM tasks ORDER BY id")
        self.assertEqual(r["columns"], ["body", "id"])
        self.assertEqual(r["rows"], [["one", 1], ["سلام", 2]])
        self.assertTrue(r["truncated"])
        self.assertEqual(s["commit_seq"], r["commit_seq"])
        q = "WITH chosen AS (SELECT * FROM tasks WHERE team = :t) SELECT body FROM chosen ORDER BY id"
        r = a.result("query", sql=q, params={":t": 2})
        self.assertEqual(r["rows"], [["سلام"], ["three"]])
        self.assertFalse(r["truncated"])
        q = "SELECT body FROM tasks WHERE id = ?"
        self.assertTrue(a.result("explain", sql=q, params=[1])["rows"])
        self.assertEqual(a.result("query", sql=q, params=[2])["rows"], [["سلام"]])
        self.assertEqual(a.result("query", sql=q, params=[3])["rows"], [["three"]])
        values = [
            True,
            None,
            0,
            -0.125,
            "'\n; hello",
            {"blob": "00ff"},
            {"integer": "9223372036854775807"},
        ]
        r = a.result("query", sql="SELECT ?,?,?,?,?,?,?", params=values)
        self.assertEqual(r["rows"], [values])
        self.assertEqual(
            a.result("query", sql="SELECT 1 AS n, 2 AS n")["columns"], ["n", "n"]
        )

    def test_read_policy_and_recoverable_errors(self):
        a = self.server()
        for text in [
            "DELETE FROM tasks",
            "PRAGMA foreign_keys=OFF",
            "BEGIN",
            "CREATE TABLE b(x INT)",
            "WITH ids AS (SELECT id FROM tasks) UPDATE tasks SET body = 'new' WHERE id IN (SELECT id FROM ids)",
        ]:
            a.error("not_allowed", "query", sql=text)
            a.error("not_allowed", "explain", sql=text)
        a.error("sql_error", "query", sql="SELECT 1; SELECT 2")
        a.error("sql_error", "query", sql="SELECT ?")
        a.error("invalid_request", "query", sql="SELECT 1", path="different.db")
        a.error("invalid_request", "query", sql="SELECT ?", params=[{"blob": "f"}])
        a.error(
            "invalid_request",
            "query",
            sql="SELECT ?",
            params=[{"integer": "9223372036854775808"}],
        )
        a.error("not_allowed", "commit", preview_id="1")
        for line in [
            "{",
            '{"op":"query","op":"schema"}',
            '{op:"schema"}',
            "[" * 40 + "]" * 40,
        ]:
            self.assertFalse(a.call(line)["ok"])
        self.assertEqual(a.call("x" * 300000)["error"]["code"], "limit_exceeded")
        self.assertEqual(
            a.result("query", sql="SELECT count(*) FROM tasks")["rows"], [[3]]
        )

    def test_primary_key_pages_seek_past_previous_results_in_both_directions(self):
        self.sql(
            "INSERT INTO tasks VALUES "
            + ",".join(f"({n},1,'job-{n}')" for n in range(1203, 3, -1))
            + "; DELETE FROM tasks WHERE id=903;"
        )
        a = self.server("--table", "tasks", "--max-steps", "75", "--max-rows", "3")
        query = (
            "SELECT t.id AS cursor,t.body FROM tasks t WHERE t.id > ? ORDER BY cursor"
        )
        first = a.result("query", sql=query, params=[899])
        self.assertEqual(first["rows"], [[n, f"job-{n}"] for n in (900, 901, 902)])
        self.assertTrue(first["truncated"])
        second = a.result(
            "query",
            sql=query,
            params=[first["rows"][-1][0]],
            commit_seq=first["commit_seq"],
        )
        a.error("invalid_request", "query", sql=query, params=[900], commit_seq=1)
        a.error("stale_snapshot", "query", sql=query, params=[900], commit_seq="0")
        self.assertEqual(second["rows"], [[n, f"job-{n}"] for n in (904, 905, 906)])
        self.assertEqual(first["commit_seq"], second["commit_seq"])
        for condition in (
            "id>1 AND id>899",
            "id>899 AND id>1",
            "id BETWEEN 2 AND 1200 AND id>=900",
            "id>899 AND team=1",
        ):
            page = a.result(
                "query",
                sql=f"SELECT id FROM tasks WHERE {condition} ORDER BY id",
                max_rows=2,
            )
            self.assertEqual(page["rows"], [[900], [901]])
        reverse = a.result(
            "query",
            sql="SELECT id FROM tasks WHERE ? > id ORDER BY 1 DESC LIMIT ? OFFSET ?",
            params=[205, 3, 1],
        )
        self.assertEqual(reverse["rows"], [[203], [202], [201]])
        self.assertFalse(reverse["truncated"])
        self.assertEqual(
            a.result("query", sql="SELECT * FROM tasks ORDER BY id DESC", max_rows=1)[
                "rows"
            ],
            [[1203, 1, "job-1203"]],
        )
        self.assertEqual(
            a.result(
                "query",
                sql="SELECT id FROM tasks WHERE id BETWEEN 901 AND 903 ORDER BY id DESC",
            )["rows"],
            [[902], [901]],
        )
        self.assertEqual(
            a.result("query", sql="SELECT body FROM tasks WHERE id>=1203 ORDER BY id")[
                "rows"
            ],
            [["job-1203"]],
        )
        self.assertEqual(
            a.result(
                "query", sql="SELECT id FROM tasks WHERE id<10 AND id>=10 ORDER BY id"
            )["rows"],
            [],
        )
        self.assertIn(
            "INDEX",
            a.result("explain", sql="SELECT id FROM tasks ORDER BY id DESC LIMIT 3")[
                "rows"
            ][0][-1],
        )
        for sql in [
            "SELECT body AS id FROM tasks ORDER BY id LIMIT 2",
            "SELECT id FROM tasks ORDER BY id+1 DESC LIMIT 2",
            "SELECT DISTINCT team FROM tasks ORDER BY team LIMIT 1",
        ]:
            a.error("limit_exceeded", "query", sql=sql)

    def test_small_response_stops_a_simple_scan_but_not_aggregate_inputs(self):
        self.sql(
            "INSERT INTO tasks VALUES "
            + ",".join(f"({n},1,'job')" for n in range(4, 204))
        )
        a = self.server("--max-steps", "60")
        r = a.result("query", sql="SELECT id FROM tasks", max_rows=2)
        self.assertEqual(r["rows"], [[1], [2]])
        self.assertTrue(r["truncated"])
        r = a.result(
            "query",
            sql="SELECT id FROM tasks LIMIT ? OFFSET ?",
            params=[2, 2],
            max_rows=2,
        )
        self.assertEqual(r["rows"], [[3], [4]])
        self.assertFalse(r["truncated"])
        a.error("limit_exceeded", "query", sql="SELECT sum(id) FROM tasks", max_rows=1)
        b = self.server("--max-rows", "1")
        self.assertEqual(
            b.result("query", sql="SELECT sum(id) FROM tasks")["rows"], [[20706]]
        )
        self.assertEqual(
            b.result("query", sql="SELECT id FROM tasks ORDER BY id DESC")["rows"],
            [[203]],
        )
        self.assertEqual(
            b.result(
                "query", sql="WITH a AS (SELECT id FROM tasks) SELECT max(id) FROM a"
            )["rows"],
            [[203]],
        )
        self.assertEqual(
            b.result(
                "query",
                sql="SELECT count(*) FROM (SELECT id FROM tasks UNION ALL SELECT 0) AS both_rows",
            )["rows"],
            [[204]],
        )

    def test_scoped_catalog_and_resource_budgets(self):
        a = self.server("--table", "tasks", "--max-bytes", "1024")
        s = a.result("schema")
        self.assertEqual([t["name"] for t in s["tables"]], ["tasks"])
        self.assertEqual(s["views"], [])
        self.assertNotIn("teams", json.dumps(s))
        for text in [
            "SELECT * FROM main.teams",
            "SELECT name FROM names",
            "SELECT (SELECT count(*) FROM teams) FROM tasks",
            "SELECT * FROM tasks JOIN teams ON tasks.team=teams.id",
        ]:
            a.error("sql_error", "query", sql=text)
        self.assertEqual(
            a.result("query", sql="SELECT count(*) FROM tasks")["rows"], [[3]]
        )
        a.error("limit_exceeded", "query", sql="SELECT ?", params=["🌱" * 512])
        b = self.server("--max-steps", "2")
        b.error("limit_exceeded", "query", sql="SELECT sum(id) FROM tasks")


if __name__ == "__main__":
    unittest.main()
