-- Cancellations declared through the public cancellation form (German law, § 312k BGB: possible
-- without logging in). The team checks who sent it and ends the contract.
CREATE TABLE cancellations (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    email TEXT NOT NULL,
    contract TEXT NOT NULL,                -- what the sender wants to cancel, in their words
    extraordinary INTEGER NOT NULL,       -- 0 ordinary, 1 for cause
    reason TEXT NOT NULL,
    wanted TEXT NOT NULL,                 -- '' = at the earliest possible date, else an ISO date
    user_id INTEGER REFERENCES users(id), -- the client account with that email address, if any
    handled INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
