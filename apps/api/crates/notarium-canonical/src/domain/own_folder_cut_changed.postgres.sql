WITH RECURSIVE own(folder_id, depth) AS MATERIALIZED (
    SELECT CAST($3 AS TEXT), 0
    UNION ALL
    SELECT f.folder_id, o.depth + 1
    FROM own o
    CROSS JOIN LATERAL (
        SELECT f.folder_id
        FROM folder_heads f
        WHERE f.space_id=$1 AND f.parent_folder_id=o.folder_id
          AND f.lifecycle_state IN ('active', 'trashed')
          AND f.is_project=0
          AND NOT ($4 AND f.parent_folder_id=$3 AND f.slug_fold=$5)
        ORDER BY f.lifecycle_state, f.folder_id COLLATE "C"
        OFFSET 0
    ) f
    WHERE o.depth < 257
      AND (EXISTS (
          SELECT 1 FROM folder_heads p
          WHERE p.space_id = $1 AND p.parent_folder_id = o.folder_id
            AND p.lifecycle_state = 'active'
          ORDER BY p.folder_id COLLATE "C" LIMIT 1 OFFSET 0
      ) OR EXISTS (
          SELECT 1 FROM folder_heads p
          WHERE p.space_id = $1 AND p.parent_folder_id = o.folder_id
            AND p.lifecycle_state = 'trashed'
          ORDER BY p.folder_id COLLATE "C" LIMIT 1 OFFSET 0
      ))
),
direct AS MATERIALIZED (
    SELECT 1 FROM own o
    CROSS JOIN LATERAL (
        SELECT 1
        FROM folder_heads f
        WHERE f.space_id=$1 AND f.folder_id=o.folder_id
          AND (o.depth >= 257 OR f.updated_seq>$2)
        OFFSET 0
    ) hit
    UNION ALL
    SELECT 1 FROM own o
    CROSS JOIN LATERAL (
        SELECT 1
        FROM folder_aliases a
        JOIN folder_heads f
          ON f.space_id=$1 AND f.folder_id=a.target_folder_id
        WHERE a.space_id=$1 AND a.old_parent_folder_id=o.folder_id
          AND a.created_seq>$2
          AND NOT ($4 AND a.old_parent_folder_id=$3 AND a.old_slug_fold=$5)
          AND f.is_project=0
        OFFSET 0
    ) hit
    LIMIT 1
),
touched(folder_id, mark_seq, alias_seq) AS (
    SELECT f.folder_id, f.project_marked_seq, CAST(NULL AS BIGINT)
    FROM own o
    CROSS JOIN LATERAL (
        SELECT f.folder_id, f.project_marked_seq
        FROM folder_heads f
        WHERE f.space_id=$1 AND f.parent_folder_id=o.folder_id
          AND f.updated_seq>$2 AND f.is_project=1
          AND f.project_marked_seq>$2 AND f.project_marked_seq>f.created_seq
        OFFSET 0
    ) f
    UNION ALL
    SELECT a.target_folder_id, a.project_marked_seq, a.created_seq
    FROM own o
    CROSS JOIN LATERAL (
        SELECT a.target_folder_id, f.project_marked_seq, a.created_seq
        FROM folder_aliases a
        JOIN folder_heads f
          ON f.space_id=$1 AND f.folder_id=a.target_folder_id
        WHERE a.space_id=$1 AND a.old_parent_folder_id=o.folder_id
          AND a.created_seq>$2 AND f.is_project=1
          AND f.project_marked_seq>$2 AND f.project_marked_seq>f.created_seq
          AND NOT ($4 AND a.old_parent_folder_id=$3 AND a.old_slug_fold=$5)
        OFFSET 0
    ) a
)
SELECT CAST(NULL AS TEXT) AS folder_id,
       CAST(NULL AS BIGINT) AS mark_seq,
       CAST(NULL AS BIGINT) AS min_alias_seq
FROM direct
UNION ALL
SELECT t.folder_id, MIN(t.mark_seq) AS mark_seq, MIN(t.alias_seq) AS min_alias_seq
FROM touched t
WHERE NOT EXISTS (SELECT 1 FROM direct)
GROUP BY t.folder_id
