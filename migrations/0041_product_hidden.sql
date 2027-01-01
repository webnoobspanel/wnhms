-- Not listed in the shop, but orderable through /order/{id}: for offers made to single clients.
ALTER TABLE products ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0;
