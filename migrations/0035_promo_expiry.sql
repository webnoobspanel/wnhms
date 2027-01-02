-- The last day a promo code is taken; '' = no end.
ALTER TABLE promo_codes ADD COLUMN valid_until TEXT NOT NULL DEFAULT '';
