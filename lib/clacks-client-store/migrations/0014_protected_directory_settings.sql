INSERT INTO local_state (key, value)
VALUES ('workspace_key_reference', lower(hex(randomblob(16))));

CREATE TABLE directory_settings_payload (
    payload_id INTEGER PRIMARY KEY,
    account TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'directory_settings' CHECK (kind = 'directory_settings'),
    record_id TEXT NOT NULL DEFAULT 'directory_settings' CHECK (record_id = 'directory_settings'),
    nonce BLOB NOT NULL CHECK (length(nonce) = 12),
    ciphertext BLOB NOT NULL CHECK (length(ciphertext) >= 16),
    FOREIGN KEY (payload_id, account, kind, record_id)
        REFERENCES payload (payload_id, account, kind, record_id) ON DELETE CASCADE
) STRICT;
