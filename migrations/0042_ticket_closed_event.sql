-- The event webhook learns when a ticket is closed (by either side, or by itself after a long
-- silence) and when a closed one is written into again. "open" and "answered" change with every
-- message, which `ticket.message` already tells.
CREATE TRIGGER event_ticket_closed AFTER UPDATE OF status ON tickets WHEN NEW.status = 'closed' AND OLD.status != 'closed' BEGIN
    INSERT INTO events (event, data) VALUES ('ticket.closed', json_object('ticket_id', NEW.id, 'client_id', NEW.user_id));
END;
CREATE TRIGGER event_ticket_reopened AFTER UPDATE OF status ON tickets WHEN OLD.status = 'closed' AND NEW.status != 'closed' BEGIN
    INSERT INTO events (event, data) VALUES ('ticket.reopened', json_object('ticket_id', NEW.id, 'client_id', NEW.user_id));
END;
