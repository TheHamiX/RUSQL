-- Run: rusql demo.db -f examples/demo.sql
CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    team TEXT,
    active BOOLEAN DEFAULT TRUE
);
BEGIN;
DELETE FROM users;
INSERT INTO users (id, name, team) VALUES
    (1, 'Ada', 'engine'), (2, 'Grace', 'engine'), (3, 'Linus', 'tools');
CREATE INDEX IF NOT EXISTS users_team ON users (team);
COMMIT;
SELECT name FROM users WHERE active AND team = 'engine' ORDER BY name;
SELECT team, COUNT(*) AS members FROM users GROUP BY team ORDER BY members DESC, team;
SELECT NOT NULL AS unknown, COALESCE(NULL, 'ready') AS status;
