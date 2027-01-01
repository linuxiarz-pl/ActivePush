-- Two-factor login for panel administrators (RFC 6238). Empty secret = switched off.
ALTER TABLE admins ADD COLUMN totp_secret TEXT NOT NULL DEFAULT '';
ALTER TABLE admins ADD COLUMN totp_pending TEXT NOT NULL DEFAULT '';
-- last accepted time step; a code is never accepted twice
ALTER TABLE admins ADD COLUMN totp_last INTEGER NOT NULL DEFAULT 0;
