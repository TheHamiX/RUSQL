CREATE TABLE users (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  team TEXT
);
BEGIN;
INSERT INTO users VALUES
  (1, 'Ada', 'engine'),
  (2, 'Grace', 'engine'),
  (3, 'Linus', 'tools');
COMMIT;
SELECT name FROM users WHERE team = 'engine' ORDER BY name;
SELECT team, COUNT(*) AS members FROM users GROUP BY team
ORDER BY members DESC, team;
