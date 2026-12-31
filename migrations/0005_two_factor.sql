-- Two-factor login with an authenticator app (TOTP, RFC 6238).
ALTER TABLE users ADD COLUMN totp_secret TEXT NOT NULL DEFAULT '';    -- base32; '' = off
ALTER TABLE users ADD COLUMN totp_pending TEXT NOT NULL DEFAULT '';   -- secret shown during setup, not yet confirmed
ALTER TABLE users ADD COLUMN totp_last_step INTEGER NOT NULL DEFAULT 0; -- a code works once
