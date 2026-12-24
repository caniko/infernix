CREATE TABLE IF NOT EXISTS infernix_workload_workers (
    id TEXT NOT NULL,
    boot_id TEXT NOT NULL,
    capabilities TEXT[] NOT NULL DEFAULT '{}',
    concurrency INTEGER NOT NULL CHECK (concurrency > 0),
    drained BOOLEAN NOT NULL DEFAULT FALSE,
    claimed_jobs BIGINT NOT NULL DEFAULT 0 CHECK (claimed_jobs >= 0),
    last_heartbeat TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (id, boot_id)
);
