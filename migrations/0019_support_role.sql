-- Support staff: may answer tickets and look clients up, nothing else of the administration.
ALTER TABLE users ADD COLUMN is_support INTEGER NOT NULL DEFAULT 0;
