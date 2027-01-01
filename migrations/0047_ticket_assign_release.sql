-- A ticket cannot stay with someone who left the team or whose account was closed: it would look
-- looked after while nobody does. It goes back to nobody.
CREATE TRIGGER ticket_release_on_leave AFTER UPDATE OF is_admin, is_support, password_hash ON users
WHEN NEW.password_hash = '' OR NOT (NEW.is_admin OR NEW.is_support) BEGIN
    UPDATE tickets SET assigned_to = NULL WHERE assigned_to = NEW.id;
END;
