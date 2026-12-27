'use strict';
const { spawn } = require('node:child_process');
const readline = require('node:readline');

class RusqlError extends Error {
  constructor(code, message) {
    super(`${code}: ${message}`);
    this.code = code;
  }
}

class Connection {
  constructor(path, options = {}) {
    const binary = options.rusqlBin || process.env.RUSQL_BIN || 'rusql';
    const args = ['--agent', String(path)];
    if (!options.readOnly) {
      args.push('--allow-write');
      if (options.allowSchema) args.push('--allow-schema');
      if (options.create) args.push('--create');
    }
    this.child = spawn(binary, args, { stdio: ['pipe', 'pipe', 'pipe'] });
    this.lines = readline.createInterface({ input: this.child.stdout });
    this.pending = [];
    this.nextId = 1;
    this.previewId = null;
    this.lines.on('line', (line) => {
      const waiter = this.pending.shift();
      if (!waiter) return;
      try {
        waiter.resolve(JSON.parse(line));
      } catch (error) {
        waiter.reject(error);
      }
    });
    this.child.on('exit', () => {
      while (this.pending.length) {
        this.pending.shift().reject(new Error('rusql agent closed'));
      }
    });
  }

  call(op, fields = {}) {
    const id = this.nextId++;
    const request = JSON.stringify({ id, op, ...fields });
    return new Promise((resolve, reject) => {
      this.pending.push({ resolve, reject });
      this.child.stdin.write(request + '\n');
    }).then((reply) => {
      if (!reply.ok) {
        const error = reply.error || {};
        throw new RusqlError(error.code || 'error', error.message || 'unknown');
      }
      return reply.result;
    });
  }

  async query(sql, params = []) {
    return this.call('query', { sql, params });
  }

  async schema() {
    return this.call('schema', {});
  }

  async explain(sql, params = []) {
    return this.call('explain', { sql, params });
  }

  async preview(sql, params = []) {
    const statements = splitStatements(sql).map((part) => {
      const statement = { sql: part };
      if (params && params.length) statement.params = params;
      return statement;
    });
    const result = await this.call('preview', { statements });
    this.previewId = result.preview_id;
    return result;
  }

  async commit() {
    if (!this.previewId) throw new RusqlError('no_preview', 'call preview() first');
    const result = await this.call('commit', { preview_id: this.previewId });
    this.previewId = null;
    return result;
  }

  async discard() {
    if (!this.previewId) return { discarded: false };
    const result = await this.call('discard', { preview_id: this.previewId });
    this.previewId = null;
    return result;
  }

  async close() {
    if (this.previewId) {
      try { await this.discard(); } catch (_) { /* ignore */ }
    }
    this.child.stdin.end();
    this.lines.close();
  }
}

function splitStatements(sql) {
  const parts = [];
  let current = '';
  let quote = null;
  for (const ch of sql) {
    current += ch;
    if (quote) {
      if (ch === quote) quote = null;
    } else if (ch === '\'' || ch === '"') {
      quote = ch;
    } else if (ch === ';') {
      const part = current.replace(/;\s*$/, '').trim();
      if (part) parts.push(part);
      current = '';
    }
  }
  if (current.trim()) parts.push(current.trim());
  return parts;
}

function connect(path, options = {}) {
  return new Connection(path, options);
}

module.exports = { connect, Connection, RusqlError };
