-- A token for programs that only look (monitoring, statistics): it may not change anything.
ALTER TABLE api_tokens ADD COLUMN read_only INTEGER NOT NULL DEFAULT 0;
