//! Authenticate immutable policy versions, publication bytes, heads and grant proofs.
use super::*;
use sha2::{Digest, Sha256};

pub(super) fn policies(
    db: &Connection,
) -> Result<(String, u64, Vec<PlanHeadV1>), LocalStorageError> {
    let mut version_count = 0;
    let mut identities = Sha256::new();
    identities.update(b"hiroute.offline-policy-identities/v1\0");
    let mut query = db.prepare("SELECT workspace_id,plan_id,content_revision,content_digest,version_json FROM plan_versions ORDER BY workspace_id,plan_id,content_revision")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let version: PlanVersionV1 = decode(&row.get::<_, String>(4)?)?;
        version
            .validate()
            .map_err(|_| LocalStorageError::InvalidData)?;
        if version.reference.workspace_id.as_str() != row.get::<_, String>(0)?
            || version.reference.plan_id.as_str() != row.get::<_, String>(1)?
            || version.reference.content_revision != row.get::<_, u64>(2)?
            || version.reference.content_digest.as_str() != row.get::<_, String>(3)?
        {
            return Err(LocalStorageError::InvalidData);
        }
        let identity =
            CanonicalDigest::of(&version.reference).map_err(|_| LocalStorageError::InvalidData)?;
        identities.update(identity.as_str().as_bytes());
        version_count += 1;
    }
    let mut heads = Vec::new();
    let mut query = db.prepare("SELECT workspace_id,plan_id,head_revision,head_json FROM plan_heads ORDER BY workspace_id,plan_id")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let head: PlanHeadV1 = decode(&row.get::<_, String>(3)?)?;
        head.validate()
            .map_err(|_| LocalStorageError::InvalidData)?;
        if head.reference.workspace_id.as_str() != row.get::<_, String>(0)?
            || head.reference.plan_id.as_str() != row.get::<_, String>(1)?
            || head.head_revision != row.get::<_, u64>(2)?
        {
            return Err(LocalStorageError::InvalidData);
        }
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM plan_versions WHERE workspace_id=?1 AND plan_id=?2 AND content_revision=?3 AND content_digest=?4)",
            params![head.reference.workspace_id.as_str(), head.reference.plan_id.as_str(),
                head.reference.content_revision, head.reference.content_digest.as_str()],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(LocalStorageError::InvalidData);
        }
        heads.push(head);
    }
    reject_if(
        db,
        "SELECT EXISTS(SELECT 1 FROM plan_version_holds h LEFT JOIN plan_versions v USING(workspace_id,plan_id,content_revision) WHERE v.content_digest IS NULL OR h.content_digest!=v.content_digest)",
    )?;
    let identity_digest = format!("sha256:{:x}", identities.finalize());
    let digest = CanonicalDigest::of(&(
        "hiroute.offline-policy-summary/v1",
        identity_digest,
        version_count,
        &heads,
    ))
    .map_err(|_| LocalStorageError::InvalidData)?;
    Ok((digest.as_str().to_owned(), version_count, heads))
}

pub(super) fn publications(
    db: &Connection,
    secrets: &Connection,
    credentials: &mut BTreeSet<String>,
    external: &mut BTreeSet<ExternalCredentialReference>,
) -> Result<Publications, LocalStorageError> {
    let mut count = 0;
    let mut grants = BTreeSet::new();
    let mut query = db.prepare("SELECT workspace_id,publication_revision,digest,publication_bytes,state FROM gateway_publications ORDER BY workspace_id,publication_revision")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let bytes: Vec<u8> = row.get(3)?;
        let workspace = WorkspaceId::parse(row.get::<_, String>(0)?)
            .map_err(|_| LocalStorageError::InvalidData)?;
        let revision = GatewayPublicationRevision::new(row.get(1)?)
            .map_err(|_| LocalStorageError::InvalidData)?;
        let digest = CanonicalDigest::parse(row.get::<_, String>(2)?)
            .map_err(|_| LocalStorageError::InvalidData)?;
        let publication =
            PublicationRecordV1::decode_verified(&workspace, revision, &digest, &bytes)
                .map_err(|_| LocalStorageError::InvalidData)?;
        publication_proofs(db, &publication)?;
        for grant in &publication.grants {
            grants.insert((
                grant.grant_id.clone(),
                grant.generation,
                grant.bearer_token_sha256.as_str().to_owned(),
                CanonicalDigest::of(&grant.model_grant)
                    .map_err(|_| LocalStorageError::InvalidData)?
                    .as_str()
                    .to_owned(),
            ));
        }
        if row.get::<_, String>(4)? != "historical" {
            for alias in &publication.aliases {
                for candidate in &alias.candidates {
                    candidate_credentials(
                        db,
                        secrets,
                        publication.workspace_id.as_str(),
                        candidate,
                        credentials,
                        external,
                    )?;
                }
            }
            for plan in &publication.plans {
                classifier_credentials(
                    db,
                    secrets,
                    publication.workspace_id.as_str(),
                    &plan.body.materialized.request_owned,
                    credentials,
                )?;
            }
        }
        count += 1;
    }
    for sql in [
        "SELECT EXISTS(SELECT 1 FROM publication_heads h LEFT JOIN gateway_publications p ON p.workspace_id=h.workspace_id AND p.publication_revision=h.active_revision WHERE h.active_revision IS NOT NULL AND (p.state IS NULL OR p.state!='active'))",
        "SELECT EXISTS(SELECT 1 FROM publication_heads h LEFT JOIN gateway_publications p ON p.workspace_id=h.workspace_id AND p.publication_revision=h.lkg_revision WHERE h.lkg_revision IS NOT NULL AND (p.state IS NULL OR p.state!='lkg'))",
        "SELECT EXISTS(SELECT 1 FROM gateway_publications p LEFT JOIN publication_heads h USING(workspace_id) WHERE (p.state='active' AND p.publication_revision IS NOT h.active_revision) OR (p.state='lkg' AND p.publication_revision IS NOT h.lkg_revision))",
    ] {
        reject_if(db, sql)?;
    }
    let mut query = db.prepare("SELECT h.workspace_id,h.generation,h.active_revision,a.digest,h.lkg_revision,l.digest FROM publication_heads h LEFT JOIN gateway_publications a ON a.workspace_id=h.workspace_id AND a.publication_revision=h.active_revision LEFT JOIN gateway_publications l ON l.workspace_id=h.workspace_id AND l.publication_revision=h.lkg_revision ORDER BY h.workspace_id")?;
    let heads = query
        .query_map([], |row| {
            Ok(PublicationHeadEvidence {
                workspace_id: row.get(0)?,
                generation: row.get(1)?,
                active_revision: row.get(2)?,
                active_digest: row.get(3)?,
                lkg_revision: row.get(4)?,
                lkg_digest: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Publications {
        count,
        heads,
        grants,
    })
}

fn publication_proofs(
    db: &Connection,
    publication: &GatewayPublicationV1,
) -> Result<(), LocalStorageError> {
    let expected: BTreeSet<_> = publication
        .grants
        .iter()
        .map(|grant| {
            (
                grant.grant_id.clone(),
                grant.generation,
                grant.bearer_token_sha256.as_str().to_owned(),
            )
        })
        .collect();
    let mut query = db.prepare("SELECT grant_id,generation,material_sha256 FROM publication_grant_proofs WHERE workspace_id=?1 AND publication_revision=?2")?;
    let actual = query
        .query_map(
            params![
                publication.workspace_id.as_str(),
                publication.publication_revision.get()
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )?
        .collect::<Result<BTreeSet<_>, _>>()?;
    if actual != expected {
        return Err(LocalStorageError::InvalidData);
    }
    Ok(())
}
