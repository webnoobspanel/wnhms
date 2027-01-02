-- How many more of a product can be ordered; -1 = no limit.
ALTER TABLE products ADD COLUMN stock INTEGER NOT NULL DEFAULT -1;
