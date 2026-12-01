WITH consumed AS (
    DELETE FROM clacks.directory_material WHERE account_id = $1
)
DELETE FROM clacks.directory_configuration WHERE account_id = $1
