WITH RECURSIVE subtree(folder_id) AS (
    -- Seed the walk if UserDoc must be checked, or another class exists.
    -- Match the partial index order so empty Spaces use an index probe.
    SELECT $2::text WHERE NOT $3 OR (
        SELECT true FROM note_heads
        WHERE space_id = $1 AND lifecycle_state <> 'purged' AND doc_class <> 'user-doc'
        ORDER BY parent_folder_id, doc_class LIMIT 1
    )
    UNION ALL
    SELECT child.folder_id FROM subtree AS parent
    CROSS JOIN LATERAL (
        SELECT folder_id FROM folder_heads
        WHERE space_id = $1 AND parent_folder_id = parent.folder_id
          AND lifecycle_state IN ('active', 'trashed')
        OFFSET 0
    ) AS child
)
SELECT DISTINCT n.doc_class
FROM subtree AS s CROSS JOIN LATERAL (
    SELECT doc_class FROM note_heads
    WHERE space_id = $1 AND parent_folder_id = s.folder_id
      AND lifecycle_state <> 'purged' AND doc_class <> 'user-doc'
    OFFSET 0
) AS n
UNION ALL
SELECT 'user-doc' WHERE NOT $3 AND EXISTS (
    SELECT 1 FROM subtree AS s CROSS JOIN LATERAL (
        SELECT 1 FROM note_heads
        WHERE space_id = $1 AND parent_folder_id = s.folder_id
          AND lifecycle_state IN ('active', 'trashed') AND doc_class = 'user-doc'
        LIMIT 1
    ) AS n
)
