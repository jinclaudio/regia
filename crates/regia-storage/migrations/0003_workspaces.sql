-- Legacy threads are grouped by their stored cwd, including paths that no longer exist.
CREATE TABLE workspaces (
    workspace_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE,
    created_ms INTEGER NOT NULL
);

ALTER TABLE threads ADD COLUMN workspace_id TEXT REFERENCES workspaces(workspace_id);
ALTER TABLE threads ADD COLUMN model TEXT;
ALTER TABLE threads ADD COLUMN effort TEXT;

INSERT INTO workspaces (workspace_id, name, path, created_ms)
SELECT MIN(thread_id), cwd, cwd, MIN(created_ms) FROM threads GROUP BY cwd;

UPDATE threads SET workspace_id = (SELECT workspace_id FROM workspaces WHERE path = threads.cwd);
CREATE INDEX threads_by_workspace ON threads(workspace_id);

-- Keep legacy callers that create threads by cwd associated with a workspace too.
CREATE TRIGGER threads_assign_workspace AFTER INSERT ON threads
WHEN NEW.workspace_id IS NULL
BEGIN
    INSERT OR IGNORE INTO workspaces (workspace_id, name, path, created_ms)
    VALUES (NEW.thread_id, NEW.cwd, NEW.cwd, NEW.created_ms);
    UPDATE threads SET workspace_id = (SELECT workspace_id FROM workspaces WHERE path = NEW.cwd)
    WHERE thread_id = NEW.thread_id;
END;
