SELECT (SELECT count(*) FROM record_identity WHERE kind <> 'directory_settings') AS records,
       (SELECT count(*) FROM installed_checkpoint) AS checkpoints
