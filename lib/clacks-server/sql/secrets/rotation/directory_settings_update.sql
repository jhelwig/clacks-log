UPDATE clacks.directory_settings_payload SET encrypted_envelope = $3
WHERE account = $1 AND payload_id = $2
