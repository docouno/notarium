-- Page visited Space IDs, including Spaces whose jobs are currently ineligible.
-- Each successor seeks past every queued or running job in the previous Space.
WITH RECURSIVE walk(space_id, visited) AS (
    VALUES (CAST($1 AS TEXT), CAST(0 AS BIGINT))
    UNION ALL
    SELECT (
        SELECT min(next_space) FROM (
            SELECT (SELECT j.space_id FROM content_jobs j WHERE j.state='queued'
                AND j.job_kind=$3 AND j.space_id>w.space_id
                ORDER BY j.space_id,j.created_seq,j.job_id LIMIT 1) AS next_space
            UNION ALL
            SELECT (SELECT j.space_id FROM content_jobs j WHERE j.state='running'
                AND j.job_kind=$3 AND j.space_id>w.space_id
                ORDER BY j.space_id,j.claim_space_epoch,j.lease_until_ms,j.created_seq,j.job_id LIMIT 1)
        ) AS successors
    ), w.visited+1
    FROM walk w WHERE w.space_id IS NOT NULL AND w.visited<$2
)
SELECT w.space_id, CASE WHEN EXISTS (
        SELECT 1 FROM spaces s WHERE s.space_id=w.space_id AND s.lifecycle_state='active'
          AND (
            (SELECT j.job_id FROM content_jobs j WHERE j.job_kind=$3 AND j.space_id=w.space_id
                AND j.state='queued' ORDER BY j.created_seq,j.job_id LIMIT 1) IS NOT NULL
            OR (SELECT j.job_id FROM content_jobs j WHERE j.job_kind=$3 AND j.space_id=w.space_id
                AND j.state='running' AND j.claim_space_epoch IS NULL
                ORDER BY j.lease_until_ms,j.created_seq,j.job_id LIMIT 1) IS NOT NULL
            OR (SELECT j.job_id FROM content_jobs j WHERE j.job_kind=$3 AND j.space_id=w.space_id
                AND j.state='running' AND j.claim_space_epoch<s.active_epoch
                ORDER BY j.claim_space_epoch,j.lease_until_ms,j.created_seq,j.job_id LIMIT 1) IS NOT NULL
            OR (SELECT j.job_id FROM content_jobs j WHERE j.job_kind=$3 AND j.space_id=w.space_id
                AND j.state='running' AND j.claim_space_epoch>s.active_epoch
                ORDER BY j.claim_space_epoch,j.lease_until_ms,j.created_seq,j.job_id LIMIT 1) IS NOT NULL
            OR (SELECT j.job_id FROM content_jobs j WHERE j.job_kind=$3 AND j.space_id=w.space_id
                AND j.state='running' AND j.claim_space_epoch=s.active_epoch AND j.lease_until_ms<=$4
                ORDER BY j.lease_until_ms,j.created_seq,j.job_id LIMIT 1) IS NOT NULL
          )
    ) THEN
    (SELECT s.history_incarnation FROM spaces s WHERE s.space_id=w.space_id)
END
FROM walk w WHERE w.visited>0 AND w.space_id IS NOT NULL ORDER BY w.visited
