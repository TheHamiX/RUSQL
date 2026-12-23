"""End-to-end checks for the persistent agent transport. Python stdlib only."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("RUSQL_BIN", ROOT / "target" / "debug" / "rusql"))


class Server:
    def __init__(self, db, *flags, protocol="--agent"):
        self.process = subprocess.Popen(
            [str(BIN), protocol, str(db), *flags], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, encoding="utf-8",
        )

    def send(self, payload):
        line = payload if isinstance(payload, str) else json.dumps(payload, ensure_ascii=False)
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
        subprocess.run([str(BIN), str(self.db), "--atomic", "-e", text], check=True,
                       stdout=subprocess.DEVNULL, timeout=10)

    def server(self, *args, **kwargs):
        server = Server(self.db, *args, **kwargs)
        self.addCleanup(server.close)
        return server

    def test_existing_only_and_fixed_host_options(self):
        wrong = Path(self.tmp.name) / "typo.db"
        for args in [[str(wrong)], [str(self.db), "-e", "SELECT 1"],
                     [str(self.db), "--max-rows", "0"], [str(self.db), "--table", "typo"]]:
            failure = subprocess.run([str(BIN), "--agent", *args], input=b"", capture_output=True, timeout=5)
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
        values = [True, None, 0, -0.125, "'\n; hello", {"blob": "00ff"}, {"integer": "9223372036854775807"}]
        r = a.result("query", sql="SELECT ?,?,?,?,?,?,?", params=values)
        self.assertEqual(r["rows"], [values])
        self.assertEqual(a.result("query", sql="SELECT 1 AS n, 2 AS n")["columns"], ["n", "n"])

    def test_read_policy_and_recoverable_errors(self):
        a = self.server()
        for text in ["DELETE FROM tasks", "PRAGMA foreign_keys=OFF", "BEGIN", "CREATE TABLE b(x INT)",
                     "WITH ids AS (SELECT id FROM tasks) UPDATE tasks SET body = 'new' WHERE id IN (SELECT id FROM ids)"]:
            a.error("not_allowed", "query", sql=text)
            a.error("not_allowed", "explain", sql=text)
        a.error("sql_error", "query", sql="SELECT 1; SELECT 2")
        a.error("sql_error", "query", sql="SELECT ?")
        a.error("invalid_request", "query", sql="SELECT 1", path="different.db")
        a.error("invalid_request", "query", sql="SELECT ?", params=[{"blob": "f"}])
        a.error("invalid_request", "query", sql="SELECT ?", params=[{"integer": "9223372036854775808"}])
        a.error("not_allowed", "commit", preview_id="1")
        for line in ['{', '{"op":"query","op":"schema"}', '{op:"schema"}', '[' * 40 + ']' * 40]:
            self.assertFalse(a.call(line)["ok"])
        self.assertEqual(a.call("x"*300000)["error"]["code"],"limit_exceeded")
        self.assertEqual(a.result("query", sql="SELECT count(*) FROM tasks")["rows"], [[3]])

    def test_small_response_stops_a_simple_scan_but_not_aggregate_inputs(self):
        self.sql("INSERT INTO tasks VALUES " + ",".join(f"({n},1,'job')" for n in range(4,204)))
        a = self.server("--max-steps", "60")
        r = a.result("query", sql="SELECT id FROM tasks", max_rows=2)
        self.assertEqual(r["rows"], [[1], [2]])
        self.assertTrue(r["truncated"])
        r = a.result("query", sql="SELECT id FROM tasks LIMIT ? OFFSET ?", params=[2, 2], max_rows=2)
        self.assertEqual(r["rows"], [[3], [4]])
        self.assertFalse(r["truncated"])
        a.error("limit_exceeded", "query", sql="SELECT sum(id) FROM tasks", max_rows=1)
        b = self.server("--max-rows", "1")
        self.assertEqual(b.result("query", sql="SELECT sum(id) FROM tasks")["rows"], [[20706]])
        self.assertEqual(b.result("query", sql="SELECT id FROM tasks ORDER BY id DESC")["rows"], [[203]])
        self.assertEqual(b.result("query", sql="WITH a AS (SELECT id FROM tasks) SELECT max(id) FROM a")["rows"], [[203]])
        self.assertEqual(b.result("query", sql="SELECT count(*) FROM (SELECT id FROM tasks UNION ALL SELECT 0) AS both_rows")["rows"], [[204]])

    def test_scoped_catalog_and_resource_budgets(self):
        a = self.server("--table", "tasks", "--max-bytes", "1024")
        s = a.result("schema")
        self.assertEqual([t["name"] for t in s["tables"]], ["tasks"])
        self.assertEqual(s["views"], [])
        self.assertNotIn("teams", json.dumps(s))
        for text in ["SELECT * FROM main.teams", "SELECT name FROM names",
                     "SELECT (SELECT count(*) FROM teams) FROM tasks", "SELECT * FROM tasks JOIN teams ON tasks.team=teams.id"]:
            a.error("sql_error", "query", sql=text)
        self.assertEqual(a.result("query", sql="SELECT count(*) FROM tasks")["rows"], [[3]])
        a.error("limit_exceeded", "query", sql="SELECT ?", params=["🌱"*512])
        b = self.server("--max-steps", "2")
        b.error("limit_exceeded", "query", sql="SELECT sum(id) FROM tasks")


if __name__ == "__main__":
    unittest.main()
