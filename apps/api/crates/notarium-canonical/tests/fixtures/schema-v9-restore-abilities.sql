ALTER TABLE note_heads ADD COLUMN ability_id TEXT;
CREATE TABLE IF NOT EXISTS ability_packages (
    space_id TEXT NOT NULL,
    ability_id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('role', 'skill')),
    slug_fold TEXT NOT NULL,
    entrypoint_note_id TEXT NOT NULL,
    manifest_rev_id TEXT NOT NULL,
    resource_manifest_json TEXT NOT NULL,
    lifecycle_state TEXT NOT NULL CHECK (lifecycle_state IN ('active', 'trashed', 'purged')),
    created_seq BIGINT NOT NULL CHECK (created_seq >= 1),
    updated_seq BIGINT NOT NULL CHECK (updated_seq >= 1),
    PRIMARY KEY (space_id, ability_id),
    FOREIGN KEY (space_id, entrypoint_note_id) REFERENCES note_heads (space_id, note_id)
);
