WITH RECURSIVE subtree(folder_id, depth) AS MATERIALIZED (
    -- Seed the walk if UserDoc must be checked, or another class exists.
    -- Match the partial index order so empty Spaces use an index probe.
    SELECT $2::text, 0 WHERE NOT $3 OR (
        SELECT true FROM note_heads
        WHERE space_id = $1 AND lifecycle_state <> 'purged' AND doc_class <> 'user-doc'
        ORDER BY parent_folder_id, doc_class LIMIT 1
    )
    UNION ALL
    SELECT child.folder_id, parent.depth + 1 FROM subtree AS parent
    CROSS JOIN LATERAL (
        SELECT folder_id FROM folder_heads
        WHERE space_id = $1 AND parent_folder_id = parent.folder_id
          AND lifecycle_state IN ('active', 'trashed')
        ORDER BY lifecycle_state, folder_id COLLATE "C"
        OFFSET 0
    ) AS child
    WHERE parent.depth < 257
      AND (EXISTS (
          SELECT 1 FROM folder_heads p
          WHERE p.space_id = $1 AND p.parent_folder_id = parent.folder_id
            AND p.lifecycle_state = 'active'
          ORDER BY p.folder_id COLLATE "C" LIMIT 1 OFFSET 0
      ) OR EXISTS (
          SELECT 1 FROM folder_heads p
          WHERE p.space_id = $1 AND p.parent_folder_id = parent.folder_id
            AND p.lifecycle_state = 'trashed'
          ORDER BY p.folder_id COLLATE "C" LIMIT 1 OFFSET 0
      ))
)
SELECT 'encrypted-note' WHERE EXISTS (
    SELECT 1 FROM subtree AS s CROSS JOIN LATERAL (
        SELECT 1 FROM note_heads
        WHERE space_id = $1 AND parent_folder_id = s.folder_id
          AND doc_class = 'encrypted-note' AND doc_class <> 'user-doc'
          AND lifecycle_state <> 'purged'
        LIMIT 1
    ) AS n
)
UNION ALL
SELECT 'agent-memory' WHERE EXISTS (
    SELECT 1 FROM subtree AS s CROSS JOIN LATERAL (
        SELECT 1 FROM note_heads
        WHERE space_id = $1 AND parent_folder_id = s.folder_id
          AND doc_class = 'agent-memory' AND doc_class <> 'user-doc'
          AND lifecycle_state <> 'purged'
        LIMIT 1
    ) AS n
)
UNION ALL
SELECT 'skill' WHERE EXISTS (
    SELECT 1 FROM subtree AS s CROSS JOIN LATERAL (
        SELECT 1 FROM note_heads
        WHERE space_id = $1 AND parent_folder_id = s.folder_id
          AND doc_class = 'skill' AND doc_class <> 'user-doc'
          AND lifecycle_state <> 'purged'
        LIMIT 1
    ) AS n
)
UNION ALL
SELECT 'profile' WHERE EXISTS (
    SELECT 1 FROM subtree AS s CROSS JOIN LATERAL (
        SELECT 1 FROM note_heads
        WHERE space_id = $1 AND parent_folder_id = s.folder_id
          AND doc_class = 'profile' AND doc_class <> 'user-doc'
          AND lifecycle_state <> 'purged'
        LIMIT 1
    ) AS n
)
UNION ALL
SELECT 'user-doc' WHERE NOT $3 AND EXISTS (
    SELECT 1 FROM subtree AS s CROSS JOIN LATERAL (
        SELECT 1 FROM note_heads
        WHERE space_id = $1 AND parent_folder_id = s.folder_id
          AND lifecycle_state IN ('active', 'trashed') AND doc_class = 'user-doc'
        LIMIT 1
    ) AS n
)
UNION ALL
SELECT NULL WHERE EXISTS (SELECT 1 FROM subtree WHERE depth >= 257)
