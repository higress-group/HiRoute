CREATE TABLE IF NOT EXISTS {schema}.gateway_publications (
    workspace_id text NOT NULL REFERENCES {schema}.workspace_revision_heads(workspace_id),
    publication_revision numeric(20,0) NOT NULL
        CHECK(publication_revision>0 AND publication_revision<=18446744073709551615),
    digest text NOT NULL,
    publication_bytes bytea NOT NULL,
    expected_active_revision numeric(20,0),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY(workspace_id,publication_revision),
    FOREIGN KEY(workspace_id,expected_active_revision)
        REFERENCES {schema}.gateway_publications(workspace_id,publication_revision)
);
CREATE TABLE IF NOT EXISTS {schema}.publication_heads (
    workspace_id text PRIMARY KEY REFERENCES {schema}.workspace_revision_heads(workspace_id),
    active_revision numeric(20,0),
    lkg_revision numeric(20,0),
    prepared_revision numeric(20,0),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    CHECK(lkg_revision IS NULL OR active_revision IS NOT NULL AND lkg_revision<active_revision),
    CHECK(prepared_revision IS NULL OR active_revision IS NULL OR prepared_revision>active_revision),
    FOREIGN KEY(workspace_id,active_revision)
        REFERENCES {schema}.gateway_publications(workspace_id,publication_revision),
    FOREIGN KEY(workspace_id,lkg_revision)
        REFERENCES {schema}.gateway_publications(workspace_id,publication_revision),
    FOREIGN KEY(workspace_id,prepared_revision)
        REFERENCES {schema}.gateway_publications(workspace_id,publication_revision)
);
