-- Every entry in the credit ledger is an event, so outside bookkeeping sees credit move:
-- a positive amount is money the client now has with us, a negative one was spent or paid out.
CREATE TRIGGER event_credit_booked AFTER INSERT ON credits BEGIN
    INSERT INTO events (event, data) VALUES ('credit.booked',
        json_object('credit_id', NEW.id, 'client_id', NEW.user_id, 'amount_cents', NEW.amount_cents, 'invoice_id', NEW.invoice_id));
END;
