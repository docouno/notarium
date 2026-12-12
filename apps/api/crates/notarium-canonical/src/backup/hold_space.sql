SELECT space_id, history_incarnation, last_seq
FROM spaces
WHERE space_id = $1
