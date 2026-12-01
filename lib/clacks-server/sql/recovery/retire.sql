DELETE FROM clacks.retained_accepted
WHERE account = $1 AND kind = $2 AND record_id = $3 AND envelope_id = ANY($4::bigint[])
