CREATE TABLE clacks.directory_settings_payload (
    payload_id BIGINT PRIMARY KEY,
    account TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'directory_settings' CHECK (kind = 'directory_settings'),
    record_id TEXT NOT NULL DEFAULT 'directory_settings' CHECK (record_id = 'directory_settings'),
    encrypted_envelope TEXT NOT NULL,
    account_key_version BIGINT GENERATED ALWAYS AS (NULLIF(split_part(encrypted_envelope, '$', 5), '')::BIGINT) STORED NOT NULL,
    FOREIGN KEY (payload_id, account, kind, record_id)
        REFERENCES clacks.payload(payload_id, account, kind, record_id) ON DELETE CASCADE,
    FOREIGN KEY (account, account_key_version)
        REFERENCES clacks.account_encryption_keys(account_id, key_version)
);
CREATE INDEX directory_settings_payload_key ON clacks.directory_settings_payload(account, account_key_version);
