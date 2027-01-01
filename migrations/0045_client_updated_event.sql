-- What a client is called and where invoices go: a system that keeps its own copy (bookkeeping,
-- a newsletter tool) hears when to fetch it again. Closing an account is client.closed, not this.
CREATE TRIGGER event_client_updated AFTER UPDATE OF email, name, company, address, vat_id, country ON users
WHEN NEW.password_hash != '' AND (NEW.email != OLD.email OR NEW.name != OLD.name OR NEW.company != OLD.company
    OR NEW.address != OLD.address OR NEW.vat_id != OLD.vat_id OR NEW.country != OLD.country) BEGIN
    INSERT INTO events (event, data) VALUES ('client.updated', json_object('client_id', NEW.id));
END;
