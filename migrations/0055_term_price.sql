-- The plan price the running term was paid at, and the due date it belongs to. A client who moves
-- to a cheaper plan gets no money back, so moving up again within that term is not billed again.
ALTER TABLE services ADD COLUMN term_price_cents INTEGER NOT NULL DEFAULT 0;
ALTER TABLE services ADD COLUMN term_price_due TEXT NOT NULL DEFAULT '';
