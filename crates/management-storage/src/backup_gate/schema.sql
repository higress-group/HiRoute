            CREATE TABLE IF NOT EXISTS "{schema}".management_backup_gate (
                singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),
                freeze_id text, previous_connection_limit integer,
                CHECK((freeze_id IS NULL)=(previous_connection_limit IS NULL))
            );
            INSERT INTO "{schema}".management_backup_gate(singleton) VALUES(true) ON CONFLICT DO NOTHING;
            CREATE TABLE IF NOT EXISTS "{schema}".management_backup_participant (
                boot_id text PRIMARY KEY, backend_pid integer NOT NULL,
                joined_at timestamptz NOT NULL DEFAULT clock_timestamp(),
                drained boolean NOT NULL DEFAULT false, drained_at timestamptz,
                drained_freeze_id text,
                CHECK(drained=(drained_at IS NOT NULL))
            );
            CREATE INDEX IF NOT EXISTS management_backup_participant_pending
                ON "{schema}".management_backup_participant(boot_id) WHERE NOT drained;
            REVOKE ALL ON "{schema}".management_backup_gate FROM PUBLIC,"{runtime_role}";
            GRANT SELECT ON "{schema}".management_backup_gate TO "{runtime_role}";
            REVOKE ALL ON "{schema}".management_backup_participant FROM PUBLIC,"{runtime_role}";
            GRANT SELECT,INSERT,UPDATE ON "{schema}".management_backup_participant TO "{runtime_role}";
