'use strict';
const assert = require('node:assert');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { connect } = require('..');

async function main() {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'rusql-node-sdk-'));
  const dbPath = path.join(directory, 'sdk.db');
  try {
    const writer = connect(dbPath, { readOnly: false, allowSchema: true, create: true });
    const preview = await writer.preview(
      "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES(1, 'ada')"
    );
    assert.ok(preview.preview_id);
    await writer.commit();
    await writer.close();
    const reader = connect(dbPath);
    const result = await reader.query('SELECT id, name FROM t WHERE id = ?', [1]);
    assert.deepStrictEqual(result.rows, [[1, 'ada']]);
    await reader.close();
  } finally {
    fs.rmSync(directory, { recursive: true, force: true });
  }
  console.log('node sdk smoke ok');
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
