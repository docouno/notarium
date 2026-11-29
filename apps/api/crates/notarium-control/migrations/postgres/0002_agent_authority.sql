ALTER TABLE v1_control.pats ADD COLUMN ability_write BIGINT NOT NULL DEFAULT 0
    CHECK (ability_write IN (0, 1) AND (ability_write = 0 OR scope = 'write'));
ALTER TABLE v1_control.oauth_grants ADD COLUMN ability_write BIGINT NOT NULL DEFAULT 0
    CHECK (ability_write IN (0, 1) AND (ability_write = 0 OR scope = 'write'));
ALTER TABLE v1_control.oauth_access_tokens ADD COLUMN ability_write BIGINT NOT NULL DEFAULT 0
    CHECK (ability_write IN (0, 1) AND (ability_write = 0 OR scope = 'write'));

ALTER TABLE v1_control.agent_schedules
    ALTER COLUMN next_slot_utc_ms DROP NOT NULL,
    ADD COLUMN approved_skills TEXT COLLATE "C" NOT NULL DEFAULT '[]'
        CHECK (octet_length(approved_skills)<=65536);
DO $$
DECLARE
    constraint_name TEXT;
BEGIN
    SELECT c.conname INTO constraint_name
    FROM pg_catalog.pg_constraint c
    WHERE c.conrelid = 'v1_control.agent_schedules'::regclass
      AND c.contype = 'c'
      AND pg_catalog.pg_get_constraintdef(c.oid) LIKE '%octet_length(title)%';
    IF constraint_name IS NOT NULL THEN
        EXECUTE format('ALTER TABLE v1_control.agent_schedules DROP CONSTRAINT %I', constraint_name);
    END IF;
END $$;
ALTER TABLE v1_control.agent_schedules
    ADD CHECK ((deleted_at IS NULL AND octet_length(title) BETWEEN 1 AND 512) OR (deleted_at IS NOT NULL AND octet_length(title) <= 512)),
    ADD CHECK (deleted_at IS NOT NULL OR coalesce(octet_length(owner_id),0) + coalesce(octet_length(space_id),0) + coalesce(octet_length(project_folder_id),0) + coalesce(octet_length(schedule_id),0) <= 2048);
UPDATE v1_control.agent_schedules
    SET title = '', init_prompt = ''
    WHERE deleted_at IS NOT NULL AND (title <> '' OR init_prompt <> '');
UPDATE v1_control.agent_schedules
    SET approved_role = '{"identity":{"kind":"system","name":"legacy-migration"},"scope":"System","revision":"rev_00000000000000000000000000000000"}',
        paused_reason = coalesce(paused_reason, 'role_changed')
    WHERE approved_role NOT LIKE '%"identity"%';
ALTER TABLE v1_control.provider_call_log
    ADD CHECK (coalesce(octet_length(run_id),0) + coalesce(octet_length(call_id),0) <= 2088);
ALTER TABLE v1_control.provider_attachments
    ADD CHECK (state <> 'approved' OR coalesce(octet_length(target_space),0) + coalesce(octet_length(id),0) <= 2048),
    ADD CHECK (state <> 'approved' OR target_kind <> 'project' OR coalesce(octet_length(target_space),0) + coalesce(octet_length(target_project),0) + coalesce(octet_length(id),0) <= 2048);
ALTER TABLE v1_control.agent_schedule_runs
    ALTER COLUMN reserved_next_slot DROP NOT NULL,
    ADD COLUMN approved_skills TEXT COLLATE "C" NOT NULL DEFAULT '[]'
        CHECK (octet_length(approved_skills)<=65536),
    ADD COLUMN keeper_log_id TEXT COLLATE "C",
    ADD COLUMN keeper_project_folder_id TEXT COLLATE "C",
    ADD CHECK (keeper_log_id IS NOT NULL OR keeper_project_folder_id IS NULL);

DROP TABLE IF EXISTS v1_control.ability_placement_trail;
DROP TABLE IF EXISTS v1_control.ability_preferences;
DROP TABLE IF EXISTS v1_control.ability_project_bindings;
DROP TABLE IF EXISTS v1_control.ability_availability;

CREATE TABLE v1_control.instance_space (
    singleton BIGINT NOT NULL PRIMARY KEY CHECK (singleton = 1),
    space_id TEXT COLLATE "C" NOT NULL UNIQUE REFERENCES v1_control.space_admission(space_id),
    CHECK (octet_length(space_id) <= 2048)
);

CREATE TABLE v1_control.ability_mutes (
    owner_id TEXT COLLATE "C" NOT NULL REFERENCES v1_control.users(user_id),
    ability_id TEXT COLLATE "C" NOT NULL,
    muted_at BIGINT NOT NULL,
    PRIMARY KEY (owner_id, ability_id),
    CHECK (coalesce(octet_length(owner_id), 0) + coalesce(octet_length(ability_id), 0) <= 2048)
);

DROP INDEX v1_control.schedule_due;
CREATE INDEX schedule_due ON v1_control.agent_schedules(next_slot_utc_ms,schedule_id)
    WHERE deleted_at IS NULL AND paused_reason IS NULL AND next_slot_utc_ms IS NOT NULL;
DROP INDEX v1_control.schedule_deleted;
CREATE INDEX schedule_deleted ON v1_control.agent_schedules(deleted_at,schedule_id)
    WHERE deleted_at IS NOT NULL;
CREATE INDEX schedule_owner_live ON v1_control.agent_schedules(owner_id,space_id,schedule_id)
    WHERE deleted_at IS NULL;
CREATE INDEX schedule_owner_project_live ON v1_control.agent_schedules(owner_id,space_id,project_folder_id,schedule_id)
    WHERE deleted_at IS NULL;
DROP INDEX v1_control.schedule_run_retention;
CREATE INDEX schedule_run_retention ON v1_control.agent_schedule_runs(finished_at,run_id)
    WHERE status IN ('succeeded','failed','unknown') AND finished_at IS NOT NULL;
CREATE INDEX schedule_expired_run ON v1_control.agent_schedule_runs(expires_at,run_id)
    WHERE status IN ('claimed','running');

CREATE TABLE v1_control.agent_sessions (
    session_id TEXT COLLATE "C" NOT NULL PRIMARY KEY,
    owner_id TEXT COLLATE "C" NOT NULL REFERENCES v1_control.users(user_id),
    name TEXT COLLATE "C",
    project_id TEXT COLLATE "C",
    active_role_id TEXT COLLATE "C",
    updated_at BIGINT NOT NULL,
    CHECK (coalesce(octet_length(session_id), 0) <= 2048),
    CHECK (coalesce(octet_length(owner_id), 0) + coalesce(octet_length(name), 0) <= 2048)
);
CREATE UNIQUE INDEX session_owner_name ON v1_control.agent_sessions(owner_id, name) WHERE name IS NOT NULL;

INSERT INTO v1_control.agent_sessions(session_id, owner_id, name, project_id, active_role_id, updated_at)
SELECT
    episode_id,
    owner_id,
    CASE
        WHEN name IS NOT NULL AND ROW_NUMBER() OVER (
            PARTITION BY owner_id, name
            ORDER BY CASE WHEN lifecycle = 'closed' THEN 1 ELSE 0 END, last_seen_at DESC, episode_id DESC
        ) = 1 THEN name
        ELSE NULL
    END,
    CASE
        WHEN project_space IS NOT NULL AND project_folder IS NOT NULL
            THEN '{"space_id":"' || project_space || '","folder_id":"' || project_folder || '"}'
        ELSE NULL
    END,
    CASE
        WHEN active_role LIKE '%"identity"%' THEN active_role
        ELSE NULL
    END,
    last_seen_at
FROM v1_control.agent_episodes;

DROP TABLE IF EXISTS v1_control.mcp_delta_session_cursors;
DROP TABLE IF EXISTS v1_control.mcp_delta_owner_cursors;

DO $$
DECLARE
    fk_name TEXT;
BEGIN
    SELECT c.conname INTO fk_name
    FROM pg_catalog.pg_constraint c
    WHERE c.conrelid = 'v1_control.agent_calls'::regclass
      AND c.contype = 'f'
      AND c.confrelid = 'v1_control.agent_episodes'::regclass;
    IF fk_name IS NOT NULL THEN
        EXECUTE format('ALTER TABLE v1_control.agent_calls DROP CONSTRAINT %I', fk_name);
    END IF;
END $$;
ALTER TABLE v1_control.agent_calls
    ADD FOREIGN KEY (episode_id) REFERENCES v1_control.agent_sessions(session_id);
DROP TABLE v1_control.agent_episodes;

CREATE INDEX attachment_target_approved_id ON v1_control.provider_attachments(target_space,id)
    WHERE state = 'approved';
CREATE INDEX attachment_target_project_approved_id ON v1_control.provider_attachments(target_space,target_project,id)
    WHERE state = 'approved' AND target_kind = 'project';
CREATE INDEX call_run ON v1_control.provider_call_log(run_id,call_id);
CREATE INDEX favorite_note_order ON v1_control.favorites(owner_id,rank,space_id,entity_id)
    WHERE entity_kind = 'note';
CREATE INDEX context_order_lookup ON v1_control.context_order(target_kind,target_id,entry_kind,entry_ref,rank);
