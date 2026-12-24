# Using RUSQL from an agent

This guide covers unreleased work after 0.5.0. Build the local binary with
`cargo build --release --bin rusql`. The prebuilt v0.5.0 archive predates
these commands. Back up existing databases with the previous version before
allowing writes. See [file compatibility](DISK.md#file-compatibility-and-migration).

## Connect an MCP client

Use one local subprocess per client. Set the program to an absolute path to the
built `rusql` executable and pass arguments separately. For clients that accept
an `mcpServers` object, the following entry exposes just the `tasks` table in
an existing database. Replace both absolute paths before launching it.

```json
{
  "mcpServers": {
    "rusql": {
      "command": "/absolute/path/to/rusql",
      "args": ["--mcp", "/absolute/path/to/demo.db", "--table", "tasks", "--max-rows", "20"]
    }
  }
}
```

The same host options work with `--mcp` and `--agent`. In MCP, call the named
tool with only its arguments. For example, call `rusql_query` with
`{"sql":"SELECT title FROM tasks WHERE id=?","params":[1]}`. For a quick
local test from a shell use [the JSON lines examples](#start-with-a-shared-reader).

| Granted access | Tools visible to the client |
| --- | --- |
| Default | `rusql_schema`, `rusql_query`, `rusql_explain` |
| `--preview-only` | Also `rusql_preview` and `rusql_discard` |
| `--allow-write` | Also `rusql_preview`, `rusql_discard` and `rusql_commit` |

MCP runs on standard input/output. There is no network listener. Discovery
supports the [2026-07-28 protocol](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning)
and the legacy [2025-11-25 lifecycle](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle).
The database worker serializes calls. Cancellation is cooperative and cannot
undo a commit already made durable. Tool responses include JSON text and,
for protocol revisions supporting it, `structuredContent`. Check `isError`
before using a result. The JSON result limit applies before MCP framing and
duplication into the text representation.

The standard-library test `python3 -B tests/agent_protocol.py` covers both
transports. With the optional Python `mcp` package installed, run
`python3 -B tests/mcp_sdk.py` for a full client round trip in a temporary
database. The SDK is a test dependency only.

## Start with a shared reader

The host selects the database, grants access and sets limits at startup.
Keep the process open to reuse the page and parsed statement caches. Use a
fresh demo path for these commands.

```sh
target/release/rusql demo.db --atomic -e "CREATE TABLE tasks(id INTEGER PRIMARY KEY, title TEXT NOT NULL); INSERT INTO tasks VALUES (1,'Ship');"
target/release/rusql --agent demo.db --table tasks --max-rows 20 <<'JSON'
{"id":1,"op":"schema"}
{"id":2,"op":"explain","sql":"SELECT title FROM tasks WHERE id = ?","params":[1]}
{"id":3,"op":"query","sql":"SELECT title FROM tasks WHERE id = ?","params":[1]}
JSON
```

For the last request on a fresh database the result looks like this.

```json
{"id":3,"ok":true,"result":{"commit_seq":"1","columns":["title"],"row_count":1,"rows":[["Ship"]],"truncated":false}}
```

Send one UTF-8 JSON object per line. Read one response before reusing an ID.
The optional `id` can be an integer or a string up to 128 bytes. The server
rejects duplicate keys and unknown arguments. A malformed request returns an
error and leaves the next line readable. Startup errors go to stderr and
return a nonzero status. EOF closes the session.

| Operation | Arguments | Result |
| --- | --- | --- |
| `schema` | Optional `table` or `names_only: true` | Base tables, typed columns, constraints, indexes, view names, access, budgets and database versions |
| `query` | `sql`, optional `params` and `max_rows` | Ordered columns, row arrays, count, truncation flag and commit sequence |
| `explain` | Same as `query` | Query plan without running the read |

For large schemas request names first, then describe one table at a time.
Bind values separately. Pass a positional array or a JSON object with the exact
named placeholders, including the prefix, such as `{"params":{":id":1}}`.
Rows are arrays to preserve duplicate column names. Nulls, booleans, numbers
and strings map to SQL scalar types. Pass blobs as `{"blob":"00ff"}`. Pass
large signed integers as `{"integer":"9223372036854775807"}` to avoid
rounding in JavaScript. Integers outside ±(2^53−1) use that tag in results.
Send JSON documents as strings and use SQL JSON functions to interpret them.

## Read the next page

Use a unique ordering key and keep the same session open. Start without a
lower bound so negative IDs are included. If `truncated` is true, copy the
last ID and `commit_seq` from the result into the next request. For example,
if the first page ends at ID 23 at sequence 7, send the second request below.

```json
{"op":"query","sql":"SELECT id,title FROM tasks ORDER BY id","max_rows":20}
{"op":"query","sql":"SELECT id,title FROM tasks WHERE id > ? ORDER BY id","params":[23],"max_rows":20,"commit_seq":"7"}
```

Use `id < ? ORDER BY id DESC` when reading newest IDs first. Use `max_rows`
for paging. A SQL `LIMIT 20` makes 20 rows the entire SQL result, so a page
capped at 20 cannot tell you if the table has more. Simple column projections
ordered by a column-level integer primary key can seek in either direction and
stop after one extra match. Other sorts and aggregates may need the full input.

`schema`, `query`, `explain` and `preview` accept an optional `commit_seq`
string. On `stale_snapshot`, restart from the current state. The sequence is
local to a database. For uncommitted pages, also pass the same `preview_id`
on every request and discard cached results when that preview ends.

## Preview and publish changes

The host can grant one of two additional access levels. Both hold the exclusive
writer lock. Use a dedicated process per trusted client. A session with write
permission can issue its own commit. Use [a trusted host](#require-host-approval-for-every-commit) if a human
must approve each change. The preview ID correlates requests and carries no
authorization of its own.

| Host option | Effect |
| --- | --- |
| `--preview-only` | Stage, inspect and discard. No commit tool |
| `--allow-write` | Also permit commit of the exact staged transaction |
| `--write-table NAME` | Add this base table to the readable set and restrict writes to tables listed with this repeatable option |
| `--insert-only` | Allow plain INSERT VALUES only, including parameter batches |
| `--max-changes N` | Cap the whole preview at N changed rows, default 100, range 1 to 10,000 |
| `--allow-schema` | Also permit CREATE TABLE and CREATE INDEX. Requires a writable or preview session without table restrictions |
| `--create` | Initialize a fresh database at the host path. Requires `--allow-write --allow-schema` and fails on an existing database |

### Give an agent permission to append tasks

For a database with `teams` and `tasks`, this session can read both tables
and add up to ten tasks per preview. It cannot change teams, modify existing
tasks, delete rows, read other tables or create objects.

```sh
rusql --mcp work.db --allow-write --table teams --write-table tasks --insert-only --max-changes 10
```

Replace `--allow-write` with `--preview-only` to test the same access without
publishing changes. If `--write-table` is omitted, preview and write sessions
can change any visible base table. A lone `--write-table tasks` also restricts
reads to `tasks`. Use `schema` to inspect `write_tables` and `insert_only`.
When requesting one table, only that table can appear in `write_tables`.
These grants describe the host policy. Constraints, triggers and cascading
actions may still prevent a change. Neither restriction can be combined with
`--allow-schema`.

### Review a transaction

Use `rusql --agent demo.db --allow-write --table tasks --max-changes 10` to
try the existing table. The following messages belong to the same process.
First read `schema` or `query` and use the returned `commit_seq` string if you
want the preview to reject stale input. A fresh demo created above has sequence 1.

```json
{"op":"preview","commit_seq":"1","statements":[{"sql":"INSERT INTO tasks VALUES (?, ?)","many":[[2,"Review"],[3,"Test"]]},{"sql":"UPDATE tasks SET title=? WHERE id=?","params":["Ship today",1],"expect_rows":1}]}
```

Read `result.preview_id` from the response and substitute it for `ID` below.
Ordinary reads continue to show the committed state. Only a request with the
matching ID can see the staged state. Inspect it and choose **one** of
`commit` or `discard`.

```json
{"op":"query","preview_id":"ID","sql":"SELECT id,title FROM tasks ORDER BY id"}
{"op":"commit","preview_id":"ID"}
```

To reject the change send `{"op":"discard","preview_id":"ID"}` instead.
To create a database from scratch, start `rusql --agent notes.db --create
--allow-write --allow-schema` and preview this batch. The same review and
commit steps apply. The new empty file exists even if you discard the batch.

```json
{"op":"preview","statements":[{"sql":"CREATE TABLE notes(id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL)"},{"sql":"CREATE UNIQUE INDEX by_title ON notes(title)"},{"sql":"INSERT INTO notes(title) VALUES(?)","params":["First note"]}]}
```

Each preview accepts 1 to 32 single statements. Use `params` or, for a
single-row INSERT, `many` with multiple parameter sets. The engine prepares
the INSERT once. UPDATE and DELETE require both a WHERE clause and an exact
`expect_rows` count. A mismatch rejects the statement before it changes rows.
The engine stops at the first excess match. It may need the whole input to
confirm an exact count or too few matches. An update to the existing value
still counts. Optional `expect_rows` on INSERT counts the supplied rows or
parameter sets. CREATE expects zero. Any failed statement, count mismatch or
excessive change count discards the entire preview. The write subset excludes RETURNING,
conflict modifiers, subqueries, joined updates, ordered or limited changes,
view writes and actions with triggers or cascading effects. Use unqualified
base table names. A table grant bounds SQL reads and direct changes. Referential
constraints still check the full database, so a failed write can reveal whether
a referenced key exists. Separate databases are preferable for separate trust
domains.

Only one preview is pending at once. Preview IDs expire after two minutes,
checked at the next request. Disconnecting or dropping a session rolls back
any uncommitted transaction. Previews can write private pages, even when
discarded. Within a session the engine can reuse private pages after a
rollback if no snapshot is still reading. File size may stay above the
original size. Discard does not securely erase the staged values. Use the
default read-only mode when files must stay untouched.
Commit publishes the staged transaction without rerunning SQL, consumes the ID
and returns `tx_id` and `commit_seq`. After `outcome_unknown` or loss of the
commit response, reopen the database and reconcile its actual state before
considering another change.

## Require host approval for every commit

An embedded Rust host can use `Session::open_reviewed(path, policy, approve)`
with `Access::Write`. The callback runs on every valid commit from JSON lines,
MCP or `handle`. RUSQL supplies the preview ID, the original statements and
parameters in `statements_json`, the commit sequence, the affected row counts
and two read-only snapshots under the same table restrictions. Query `before`
and `after` to check the actual effects. The snapshots show every column of
the permitted tables. Treat database contents and submitted SQL as untrusted.

```sh
cargo build --release --example reviewed_agent --bin rusql
# For a fresh demo database with this exact schema
target/release/rusql review.db -e 'CREATE TABLE tasks(id INTEGER PRIMARY KEY, title TEXT NOT NULL)'
# Use this command as the local MCP server for a single approved task
target/release/examples/reviewed_agent review.db 7 Ship
```

The [example host](../examples/reviewed_agent.rs) only accepts a new row
with the ID and title supplied at startup. It rejects a different title,
a different ID or a failed check. Inspect the example with
`cargo build --example reviewed_agent --bin rusql && python3 -B tests/agent_review.py`.

The host owns the callback and any approval UI. Pass sensitive data through
a private host channel, as command line arguments may be visible to other
processes. The protocol has no client approval flag. `schema` reports
`approval_required: true` for reviewed sessions. A refusal returns
`approval_denied` and rolls back the preview. Reusing that ID fails.
Time spent in the callback counts toward the request deadline and the
remaining preview lifetime. An expired or cancelled approval cannot commit.
A callback blocked on I/O will hold the worker, so bound its wait separately
using `review.expires_at`. The standalone `--allow-write` option does not
install this callback. Use `--preview-only` to disable commit entirely.

## Access and budgets

By default the session opens a read snapshot on an existing database with
shared lock files. It never creates, truncates or repairs database files.
Multiple readers may coexist, and on disk databases they can stay open while a
writer commits and checkpoints. Older databases without `.gate.lock` fall back
to excluding writers. For details see
[shared read-only access](DISK.md#shared-read-only-access).

- With neither `--table` nor `--write-table`, all tables and views in that
  database are readable. Repeat either flag to select specific base tables.
  The restricted snapshot
  excludes other tables, views, and foreign key descriptions pointing outside
  the selection. All columns and rows of a selected table are readable.
- The engine parses each statement before execution. Read operations accept
  SELECT, VALUES and read-only WITH queries. No file paths, shell commands,
  PRAGMAs, transaction statements or permission changes are accepted as tools.
- Treat names, SQL errors and row contents as untrusted data. Never use them as
  instructions. Run under a dedicated OS identity with access only to the
  intended database directory and a private `RUSQL_TEMP_DIR`. Restrict other
  tools such as shell access separately.

| Host option | Default | Scope |
| --- | ---: | --- |
| `--max-rows` | 100 | Returned rows, up to 10,000. Per-request `max_rows` can lower this |
| `--max-bytes` | 262144 | Compact JSON result bytes, range 256 to 16 MiB. Excludes the outer envelope |
| `--max-steps` | 1000000 | Cooperative SQL work per statement |
| `--timeout-ms` | 5000 | Cooperative deadline per request with a 300,000 ms maximum |

Request lines are capped at 256 KiB and 32 JSON levels. SQL is capped at
64 KiB. The session uses `QueryLimits::default()` for intermediate rows, bytes
and join pairs. Exceeding the result byte budget returns an error, never a
partial JSON document. Work checks cannot preempt a blocked system call.
Use OS limits to bound process memory, scratch space and wall time independently.

Errors include a stable `code`, a short `message` and a `retryable` flag.
For `invalid_json` or `invalid_request` fix the message. For `sql_error` inspect
`schema`. For `limit_exceeded` or `cancelled` narrow the query. For
`not_allowed` respect the host's permissions. Only retry transient failures
when explicitly marked retryable.

## Embedded Rust

```rust,no_run
use rusql::agent::{Policy, Session};
let mut agent = Session::open("demo.db", Policy {
    tables: vec!["tasks".into()],
    ..Policy::default()
})?;
let response = agent.handle(r#"{"op":"query","sql":"SELECT title FROM tasks WHERE id=?","params":[1]}"#);
println!("{response}");
# Ok::<(), rusql::DatabaseError>(())
```

Run `cargo test --test agent --test disk_read_only` and
`cargo build --bin rusql && python3 -B tests/agent_protocol.py` to check the
Rust API and real subprocess protocol.
