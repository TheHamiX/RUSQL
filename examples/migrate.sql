-- Run against a new/in-memory database: rusql -f examples/migrate.sql
CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
INSERT INTO people VALUES (1, 'Ada'), (2, 'Grace');
BEGIN;
ALTER TABLE people ADD COLUMN active BOOLEAN NOT NULL DEFAULT TRUE;
ALTER TABLE people ADD COLUMN email TEXT;
CREATE UNIQUE INDEX people_email ON people (email);
ALTER TABLE people RENAME COLUMN name TO full_name;
ALTER TABLE people RENAME TO users;
COMMIT;
UPDATE users SET email = 'ada@example.test' WHERE id = 1;
SELECT id, full_name, active FROM users ORDER BY id;
BEGIN;
DROP INDEX people_email ON users;
ALTER TABLE users DROP COLUMN email;
ROLLBACK;
SELECT full_name FROM users WHERE email = 'ada@example.test';
