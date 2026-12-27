#!/usr/bin/env python3
"""Optional AI-assisted schema migration assistant.

Maps a PostgreSQL/MySQL SQL dump to RUSQL DDL with a dry-run plan, verification
queries and human approval before applying. The assistant lives outside the
engine core so the zero-dependency Rust build is unaffected.

Usage:
    python3 -B tools/migration_assistant.py dump.sql --destination out.db --dry-run

Set OPENAI_API_KEY (or another compatible endpoint) to ask a model for
explanations; without a key the deterministic local mapping profile is used.
"""
import argparse
import json
import os
import re
import urllib.request
from pathlib import Path

TYPE_MAP = {
    "serial": "INTEGER",
    "bigserial": "INTEGER",
    "smallserial": "INTEGER",
    "int": "INTEGER",
    "integer": "INTEGER",
    "bigint": "INTEGER",
    "smallint": "INTEGER",
    "boolean": "INTEGER",
    "bool": "INTEGER",
    "real": "REAL",
    "double precision": "REAL",
    "numeric": "REAL",
    "decimal": "REAL",
    "json": "TEXT",
    "jsonb": "TEXT",
    "uuid": "TEXT",
    "timestamp": "TEXT",
    "timestamp without time zone": "TEXT",
    "timestamp with time zone": "TEXT",
    "date": "TEXT",
    "bytea": "BLOB",
    "text": "TEXT",
    "character varying": "TEXT",
    "varchar": "TEXT",
}

def normalize_statement(statement: str) -> str:
    text = statement.strip()
    text = re.sub(r"`([^`]+)`", r'"\1"', text)
    text = re.sub(r"::[a-zA-Z_ ]+", "", text)
    text = re.sub(r"\b(ENGINE|CHARSET|COLLATE|AUTO_INCREMENT)\s*=\s*[A-Za-z0-9_]+", "", text, flags=re.I)
    text = re.sub(r"\b(unsigned|zerofill)\b", "", text, flags=re.I)
    for source, target in sorted(TYPE_MAP.items(), key=lambda item: -len(item[0])):
        text = re.sub(rf"\b{re.escape(source)}\b", target, text, flags=re.I)
    text = re.sub(r"\bCASCADE\b", "", text)
    return re.sub(r"\s+", " ", text).strip()

def split_statements(sql: str):
    statements, current = [], []
    quote = None
    index = 0
    while index < len(sql):
        ch = sql[index]
        if quote:
            current.append(ch)
            if ch == quote and (index == 0 or sql[index - 1] != "\\"):
                quote = None
            index += 1
            continue
        if ch in ("'", '"'):
            quote = ch
            current.append(ch)
            index += 1
            continue
        if sql.startswith("--", index):
            end = sql.find("\n", index)
            index = len(sql) if end == -1 else end
            continue
        if sql.startswith("/*", index):
            end = sql.find("*/", index + 2)
            index = len(sql) if end == -1 else end + 2
            continue
        current.append(ch)
        if ch == ";":
            statements.append("".join(current[:-1]))
            current = []
        index += 1
    if "".join(current).strip():
        statements.append("".join(current))
    return statements

def build_plan(sql: str):
    create, inserts, skipped = [], [], []
    for raw in split_statements(sql):
        statement = raw.strip()
        if not statement:
            continue
        upper = statement.upper()
        if upper.startswith("CREATE TABLE"):
            normalized = normalize_statement(statement)
            create.append(normalized)
        elif upper.startswith("INSERT INTO"):
            inserts.append(normalize_statement(statement))
        elif upper.startswith("CREATE INDEX") or upper.startswith("CREATE UNIQUE INDEX"):
            create.append(normalize_statement(statement))
        else:
            skipped.append(statement.splitlines()[0][:120])
    return create, inserts, skipped

def model_explanation(plan):
    key = os.environ.get("OPENAI_API_KEY")
    if not key:
        return "local deterministic mapping profile (no API key configured)"
    prompt = (
        "Summarize risks and required manual edits for converting this schema to "
        "SQLite-like RUSQL DDL. Reply in two short sentences.\n\n"
        + "\n".join(plan["create"][:20])
    )
    body = json.dumps({
        "model": os.environ.get("RUSQL_AI_MODEL", "gpt-4o-mini"),
        "messages": [{"role": "user", "content": prompt}],
        "temperature": 0,
    }).encode()
    request = urllib.request.Request(
        "https://api.openai.com/v1/chat/completions",
        data=body,
        headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            payload = json.loads(response.read())
        return payload["choices"][0]["message"]["content"].strip()
    except Exception as error:  # model is optional; keep deterministic plan
        return f"model unavailable ({error}); local mapping profile used"

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("dump")
    parser.add_argument("--destination", required=True)
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--approve", action="store_true")
    parser.add_argument("--report", default="migration-plan.json")
    args = parser.parse_args()
    sql = Path(args.dump).read_text(errors="replace")
    create, inserts, skipped = build_plan(sql)
    plan = {
        "source": args.dump,
        "destination": args.destination,
        "create": create,
        "inserts": len(inserts),
        "skipped": skipped,
        "assistant": model_explanation({"create": create}),
        "verification": [
            "PRAGMA integrity_check",
            "SELECT COUNT(*) per table against source counts",
            "rusql DESTINATION --verify-storage",
        ],
    }
    Path(args.report).write_text(json.dumps(plan, indent=2) + "\n")
    print(json.dumps(plan, indent=2))
    if args.dry_run:
        return
    if not args.approve:
        raise SystemExit("Re-run with --approve to apply the migration plan")
    normalized = "\n".join(statement + ";" for statement in create + inserts)
    normalized_path = Path(args.destination + ".normalized.sql")
    normalized_path.write_text(normalized + "\n")
    print(f"normalized SQL written to {normalized_path}; import with:")
    print(f"  rusql --import {normalized_path} {args.destination}")

if __name__ == "__main__":
    main()
