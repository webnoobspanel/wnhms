-- Events for the outgoing webhook (see docs/plugins.md). Triggers write them, so no code path
-- can forget one, and an event exists exactly when its change was committed.
CREATE TABLE events (
    id INTEGER PRIMARY KEY,
    event TEXT NOT NULL,
    data TEXT NOT NULL,                   -- JSON: ids and the new status; details come from the API
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    tries INTEGER NOT NULL DEFAULT 0,
    next_try TEXT NOT NULL DEFAULT (datetime('now')),
    sent_at TEXT
);

CREATE TRIGGER event_client_created AFTER INSERT ON users BEGIN
    INSERT INTO events (event, data) VALUES ('client.created', json_object('client_id', NEW.id));
END;
CREATE TRIGGER event_invoice_created AFTER INSERT ON invoices BEGIN
    INSERT INTO events (event, data) VALUES ('invoice.created',
        json_object('invoice_id', NEW.id, 'client_id', NEW.user_id, 'status', NEW.status, 'cancels', NEW.cancels));
END;
CREATE TRIGGER event_invoice_status AFTER UPDATE OF status ON invoices WHEN NEW.status != OLD.status BEGIN
    INSERT INTO events (event, data) VALUES ('invoice.' || NEW.status,
        json_object('invoice_id', NEW.id, 'client_id', NEW.user_id, 'status', NEW.status));
END;
CREATE TRIGGER event_service_created AFTER INSERT ON services BEGIN
    INSERT INTO events (event, data) VALUES ('service.created',
        json_object('service_id', NEW.id, 'client_id', NEW.user_id, 'product_id', NEW.product_id, 'status', NEW.status));
END;
CREATE TRIGGER event_service_status AFTER UPDATE OF status ON services WHEN NEW.status != OLD.status BEGIN
    INSERT INTO events (event, data) VALUES ('service.' || NEW.status,
        json_object('service_id', NEW.id, 'client_id', NEW.user_id, 'product_id', NEW.product_id, 'status', NEW.status));
END;
CREATE TRIGGER event_ticket_created AFTER INSERT ON tickets BEGIN
    INSERT INTO events (event, data) VALUES ('ticket.created', json_object('ticket_id', NEW.id, 'client_id', NEW.user_id));
END;
CREATE TRIGGER event_ticket_message AFTER INSERT ON ticket_messages BEGIN
    INSERT INTO events (event, data) VALUES ('ticket.message', json_object('ticket_id', NEW.ticket_id, 'author_id', NEW.user_id));
END;
CREATE TRIGGER event_cancellation AFTER INSERT ON cancellations BEGIN
    INSERT INTO events (event, data) VALUES ('cancellation.received', json_object('cancellation_id', NEW.id, 'client_id', NEW.user_id));
END;
