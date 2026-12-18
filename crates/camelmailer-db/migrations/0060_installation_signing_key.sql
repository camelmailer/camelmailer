-- The installation signing key that `camelmailer initialize` generates when
-- no key file is configured (camelmailer.signing_key_path), so setups
-- without a config file, such as the default Docker Compose stack, still
-- have an installation secret. The web server loads it at start and uses it
-- only for the track-domain HTTP proof (GET /track/verify/{token}); webhook
-- signing and the installation DKIM fallback keep using the key file. A
-- configured key file always wins.
--
-- At most one row: the primary key is a column that can only be true, so a
-- second insert (two initialize runs at once) conflicts and does nothing.
-- The key is never replaced. private_key_pem is a secret (RSA-2048, PKCS#8
-- PEM); it is part of every database backup.

CREATE TABLE installation_signing_key (
    singleton BOOLEAN PRIMARY KEY DEFAULT true CHECK (singleton),
    private_key_pem TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
