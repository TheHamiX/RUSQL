CREATE TABLE projects (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE tasks (
    project INTEGER,
    number INTEGER,
    title TEXT NOT NULL,
    PRIMARY KEY (project, number),
    CHECK (number > 0),
    FOREIGN KEY (project) REFERENCES projects(id) ON UPDATE CASCADE ON DELETE CASCADE
);
INSERT INTO projects VALUES (1, 'RUSQL');
INSERT INTO tasks VALUES (1, 1, 'Verify recovery'), (1, 2, 'Review queries');
WITH counts AS (SELECT project, COUNT(*) AS n FROM tasks GROUP BY project)
SELECT name, (SELECT n FROM counts WHERE project=projects.id) AS tasks FROM projects;
UPDATE projects SET id=10 WHERE id=1;
SELECT project, title FROM tasks ORDER BY number;
SELECT title AS item FROM tasks UNION ALL SELECT 'Finished example' ORDER BY item;
