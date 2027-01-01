-- The day the billing run suspended a service: its data is not deleted within days of that,
-- however old the unpaid invoice is. Empty: suspended by hand or before this column existed.
ALTER TABLE services ADD COLUMN suspended_on TEXT NOT NULL DEFAULT '';
