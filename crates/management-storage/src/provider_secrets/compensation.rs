use super::*;

impl PgProviderSecrets {
    pub(super) fn compensate(&self, effect: &OwnedEffectV1) -> PortResult<CompensationOutcome> {
        let (id, credential) = effect_identity(effect)?;
        let workspace = self.repository.workspace().to_string();
        let schema = self.repository.schema().to_owned();
        let effect = effect.clone();
        let key = self.key.clone();
        self.repository.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_| unavailable())?;
            let tx = client.transaction().await.map_err(database)?;
            tx.batch_execute("SET LOCAL synchronous_commit=on").await.map_err(database)?;
            material::lock_workspace(&tx, &schema, &workspace).await?;
            let journal = admitted(&tx, &schema, &workspace, &id, Phase::Observe).await?;
            let record = read_record(&tx, &schema, &journal, &credential)
                .await?
                .ok_or_else(missing)?;
            if record.effect()? != effect { return Ok(CompensationOutcome::OwnershipLost); }
            record.authenticate(&key)?;
            if record.compensated {
                compensated_reference(&tx, &schema, &record, &key).await?;
                return Ok(CompensationOutcome::AlreadyCompensated);
            }
            admitted(&tx, &schema, &workspace, &id, Phase::Compensate).await?;
            if !journal.step(OperationStepKind::ApplySecrets).effects.contains(&effect) { return Err(conflict()); }
            if record.activated {
                if !owned_after(&tx, &schema, &record).await? { return Ok(CompensationOutcome::OwnershipLost); }
                let value = read_material(&tx, &schema, &workspace, &record.reference, &key).await?;
                if key.fingerprint(&value)? != record.fingerprint { return Err(conflict()); }
                let restored = restored_reference(&record)?;
                if let Some(previous) = &record.previous {
                    let original_value =
                        material::read_previous(&tx, &schema, &workspace, previous, &key).await?;
                    let (nonce, ciphertext) = material::seal(
                        &workspace, &restored, &previous.fingerprint, &original_value, &key,
                    )?;
                    material::insert(
                        &tx, &schema, &workspace, &restored, &previous.fingerprint, &nonce, &ciphertext,
                    )
                    .await?;
                }
                material::revoke(&tx, &schema, &record).await?;
                material::replace_head(&tx, &schema, &record, &record.reference, &restored, record.previous.is_some()).await?;
                lifecycle::changed_material(&tx, &schema, &workspace, &key).await?;
            } else {
                // No serving authority changed. Authenticate the exact original
                // generation; following any newer head would hide ownership loss.
                material::before(&tx, &schema, &workspace, &record.reference, record.previous.as_ref(), &key).await?;
            }
            let changed = tx.execute(&format!("UPDATE \"{schema}\".provider_secret_effects SET compensated=true WHERE workspace_id=$1 AND operation_id=$2 AND credential_id=$3 AND NOT compensated"), &[&workspace,&id.as_str(),&credential]).await.map_err(database)?;
            if changed != 1 { return Err(conflict()); }
            tx.commit().await.map_err(database)?;
            Ok(CompensationOutcome::Compensated)
        })
    }

    pub(super) fn restored(
        &self,
        id: &OperationId,
        mutation: &SecretMutationV1,
    ) -> PortResult<Option<CredentialRefV1>> {
        self.workspace(mutation.credential())?;
        validate_mutation(mutation)?;
        let workspace = self.repository.workspace().to_string();
        let schema = self.repository.schema().to_owned();
        let id = id.clone();
        let mutation = mutation.clone();
        let key = self.key.clone();
        self.repository.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_| unavailable())?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(database)?;
            let journal = admitted(&tx, &schema, &workspace, &id, Phase::Observe).await?;
            let previous = authorize_mutation(&journal, &mutation, &workspace, Phase::Observe)?;
            let credential = mutation.credential().credential_id();
            let Some(record) = read_record(&tx, &schema, &journal, credential).await? else {
                let next = staged_reference(&mutation, &workspace)?;
                material::before(&tx, &schema, &workspace, &next, previous.as_ref(), &key).await?;
                return Ok(previous.map(|key| key.credential));
            };
            if record.mutation != mutation || !record.compensated {
                return Err(conflict());
            }
            record.authenticate(&key)?;
            compensated_reference(&tx, &schema, &record, &key).await
        })
    }
}

async fn compensated_reference(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    record: &Record,
    key: &SnapshotProtectionKey,
) -> PortResult<Option<CredentialRefV1>> {
    if !record.activated {
        material::before(
            db,
            schema,
            &record.workspace,
            &record.reference,
            record.previous.as_ref(),
            key,
        )
        .await?;
        return Ok(record.previous.as_ref().map(|key| key.credential.clone()));
    }
    let restored = restored_reference(record)?;
    let active = record.previous.is_some();
    let head = read_head(
        db,
        schema,
        &record.workspace,
        record.reference.credential_id(),
    )
    .await?
    .ok_or_else(conflict)?;
    if head.active != active
        || head.reference != restored
        || head.generation != restored.generation()
        || head.owner != record.operation.as_str()
    {
        return Err(conflict());
    }
    let revoked: bool = db.query_one(&format!("SELECT revoked FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='provider' AND material_id=$2 AND generation=$3::text::numeric AND reference_json=$4 AND fingerprint=$5"), &[&record.workspace,&record.reference.credential_id(),&record.reference.generation().to_string(),&encode(&record.reference)?,&record.fingerprint.as_str()]).await.map_err(database)?.try_get(0).map_err(database)?;
    if !revoked {
        return Err(conflict());
    }
    if let Some(previous) = &record.previous {
        let value = read_material(db, schema, &record.workspace, &restored, key).await?;
        if key.fingerprint(&value)? != previous.fingerprint {
            return Err(conflict());
        }
        Ok(Some(restored))
    } else {
        Ok(None)
    }
}
