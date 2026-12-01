SELECT encrypted_envelope
FROM clacks.directory_settings_payload
WHERE payload_id = $1 AND account = $2
