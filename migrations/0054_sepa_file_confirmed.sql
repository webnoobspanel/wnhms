-- When the admin confirmed that the bank paid a file out. Until then the overview offers the
-- confirmation, also when every invoice of the file was paid another way or cancelled meanwhile:
-- the bank collects those all the same, and only the confirmation reports them.
ALTER TABLE sepa_files ADD COLUMN confirmed_at TEXT;
-- Files from before: done where nothing is open and nothing was paid another way or cancelled.
UPDATE sepa_files SET confirmed_at = created_at
 WHERE NOT EXISTS (SELECT 1 FROM invoices v WHERE v.sepa_file_id = sepa_files.id
                   AND (v.status IN ('unpaid', 'cancelled') OR (v.status = 'paid' AND v.gateway != 'sepa')));
