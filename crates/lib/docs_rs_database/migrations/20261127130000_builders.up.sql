CREATE TABLE builders (
    name TEXT PRIMARY KEY,
    rustc_version TEXT NOT NULL,
    last_seen_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
