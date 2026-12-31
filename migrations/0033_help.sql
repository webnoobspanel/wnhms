-- Help articles (how do I set up my mailbox?), public at /help and searchable.
CREATE TABLE help (
    id INTEGER PRIMARY KEY,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);
