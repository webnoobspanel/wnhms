-- More for the event webhook: a client asks for a service to end (or takes that back), a
-- service moves to another plan, and an account is closed, which a connected system has to
-- follow to delete what it keeps about that person.
CREATE TRIGGER event_service_cancel_request AFTER UPDATE OF cancel_at_period_end ON services WHEN NEW.cancel_at_period_end != OLD.cancel_at_period_end BEGIN
    INSERT INTO events (event, data) VALUES (CASE WHEN NEW.cancel_at_period_end THEN 'service.cancel_requested' ELSE 'service.cancel_withdrawn' END,
        json_object('service_id', NEW.id, 'client_id', NEW.user_id, 'product_id', NEW.product_id, 'status', NEW.status));
END;
CREATE TRIGGER event_service_plan AFTER UPDATE OF product_id ON services WHEN NEW.product_id != OLD.product_id BEGIN
    INSERT INTO events (event, data) VALUES ('service.plan_changed',
        json_object('service_id', NEW.id, 'client_id', NEW.user_id, 'product_id', NEW.product_id, 'status', NEW.status));
END;
-- A closed account is one without a password (see auth::close_account).
CREATE TRIGGER event_client_closed AFTER UPDATE OF password_hash ON users WHEN NEW.password_hash = '' AND OLD.password_hash != '' BEGIN
    INSERT INTO events (event, data) VALUES ('client.closed', json_object('client_id', NEW.id));
END;
