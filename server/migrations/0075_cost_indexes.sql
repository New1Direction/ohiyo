-- Restore push_deliveries(device_id, status) lost when 0074 recreated the table,
-- add a covering index for deduplication reference counts on files(path), and
-- index device_link_tokens(expires_at) for sweep GC.

CREATE INDEX IF NOT EXISTS idx_push_deliveries_device_status
    ON push_deliveries(device_id, status);

CREATE INDEX IF NOT EXISTS idx_files_path
    ON files(path);

CREATE INDEX IF NOT EXISTS idx_device_link_tokens_expires
    ON device_link_tokens(expires_at);
