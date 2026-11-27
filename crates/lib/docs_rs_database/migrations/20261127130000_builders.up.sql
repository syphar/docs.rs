CREATE TABLE builders (
    name TEXT PRIMARY KEY,
    rustc_version TEXT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
