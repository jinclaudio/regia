CREATE TABLE create_reservations (
    command_id TEXT PRIMARY KEY NOT NULL REFERENCES commands(command_id) ON DELETE CASCADE,
    thread_id TEXT NOT NULL UNIQUE
);
