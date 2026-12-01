SELECT payload_id, encrypted_envelope
FROM clacks.directory_settings_payload
WHERE account = $1 AND account_key_version = $2
ORDER BY payload_id LIMIT $3
