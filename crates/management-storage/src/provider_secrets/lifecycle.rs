use super::*;

impl PgProviderSecrets {
    pub(super) fn stage(
        &self,
        id: &OperationId,
        mutation: &SecretMutationV1,
        input: Option<&ProtectedSecret>,
    ) -> PortResult<OwnedEffectV1> {
        self.workspace(mutation.credential())?;
        validate_mutation(mutation)?;
        if mutation.kind() == SecretMutationKind::Rebind && input.is_some() {
            return Err(invalid());
        }
        let input = input
            .map(|value| ProtectedSecret::new(value.expose().to_vec()).map_err(|_| invalid()))
            .transpose()?;
        if let Some(value) = &input
            && mutation.fingerprint() != Some(&self.key.fingerprint(value)?)
        {
            return Err(conflict());
        }
        let workspace = self.repository.workspace().to_string();
        let schema = self.repository.schema().to_owned();
        let id = id.clone();
        let mutation = mutation.clone();
        let key = self.key.clone();
        self.repository.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_| unavailable())?;
            let tx = client.transaction().await.map_err(database)?;
            tx.batch_execute("SET LOCAL synchronous_commit=on").await.map_err(database)?;
            let journal = admitted(&tx, &schema, &workspace, &id, Phase::Apply).await?;
            let previous = authorize_mutation(&journal, &mutation, &workspace, Phase::Apply)?;
            if let Some(existing) = read_record(&tx, &schema, &journal, mutation.credential().credential_id()).await? {
                if existing.mutation != mutation || existing.compensated { return Err(conflict()); }
                authenticate_current(&tx, &schema, &existing, &key).await?;
                let effect = existing.effect()?;
                tx.commit().await.map_err(database)?;
                return Ok(effect);
            }
            let reference = staged_reference(&mutation, &workspace)?;
            let before = material::before_mutation(&tx, &schema, &workspace, &reference, previous.as_ref(), mutation.kind(), &key).await?;
            let value = match mutation.kind() {
                SecretMutationKind::Upsert => input.ok_or_else(invalid)?,
                SecretMutationKind::Rebind => before.ok_or_else(missing)?,
                _ => return Err(invalid()),
            };
            let fingerprint = key.fingerprint(&value)?;
            if mutation.fingerprint() != Some(&fingerprint) { return Err(conflict()); }
            let (nonce, ciphertext) = material::seal(&workspace, &reference, &fingerprint, &value, &key)?;
            let record = Record {
                workspace: workspace.clone(),
                operation: id,
                mutation,
                previous,
                reference,
                fingerprint,
                nonce,
                ciphertext,
                activated: false,
                compensated: false,
            };
            tx.execute(&format!("INSERT INTO \"{schema}\".provider_secret_effects(workspace_id,operation_id,credential_id,mutation_json,reference_json,fingerprint,nonce,ciphertext) VALUES($1,$2,$3,$4,$5,$6,$7,$8)"), &[&workspace,&record.operation.as_str(),&record.reference.credential_id(),&encode(&record.mutation)?,&encode(&record.reference)?,&record.fingerprint.as_str(),&record.nonce,&record.ciphertext]).await.map_err(database)?;
            let effect = record.effect()?;
            tx.commit().await.map_err(database)?;
            Ok(effect)
        })
    }

    pub(super) fn observe(
        &self,
        id: &OperationId,
        mutation: &SecretMutationV1,
    ) -> PortResult<EffectReconciliation> {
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
            authorize_mutation(&journal, &mutation, &workspace, Phase::Observe)?;
            let Some(record) = read_record(
                &tx,
                &schema,
                &journal,
                mutation.credential().credential_id(),
            )
            .await?
            else {
                return Ok(EffectReconciliation::Missing);
            };
            record.authenticate(&key)?;
            let effect = record.effect()?;
            if record.mutation != mutation {
                return Ok(EffectReconciliation::OwnershipLost(effect));
            }
            if record.compensated {
                return Ok(EffectReconciliation::Missing);
            }
            if let Err(error) = authenticate_current(&tx, &schema, &record, &key).await {
                if error.code == PortErrorCode::Conflict {
                    return Ok(EffectReconciliation::OwnershipLost(effect));
                }
                return Err(error);
            }
            Ok(if record.activated {
                EffectReconciliation::Applied(effect)
            } else {
                EffectReconciliation::Staged(effect)
            })
        })
    }

    pub(super) fn activate(&self, effect: &OwnedEffectV1) -> PortResult<OwnedEffectV1> {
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
            if record.effect()? != effect
                || record.compensated
                || !journal.step(OperationStepKind::ApplySecrets).effects.contains(&effect)
            {
                return Err(conflict());
            }
            authenticate_current(&tx, &schema, &record, &key).await?;
            if record.activated {
                tx.commit().await.map_err(database)?;
                return Ok(effect);
            }
            admitted(&tx, &schema, &workspace, &id, Phase::Activate).await?;
            if record.mutation.kind() == SecretMutationKind::Rebind {
                authorize_mutation(&journal, &record.mutation, &workspace, Phase::Activate)?;
            }
            // Previous material remains available to snapshots that pinned it.
            material::insert(&tx, &schema, &workspace, &record.reference, &record.fingerprint, &record.nonce, &record.ciphertext).await?;
            if let Some(previous) = &record.previous {
                material::replace_head(&tx, &schema, &record, &previous.credential, &record.reference, true).await?;
            } else {
                tx.execute(&format!("INSERT INTO \"{schema}\".provider_secret_heads(workspace_id,credential_id,generation,reference_json,active,owner_operation_id) VALUES($1,$2,$3::text::numeric,$4,true,$5)"), &[&workspace,&credential,&record.reference.generation().to_string(),&encode(&record.reference)?,&id.as_str()]).await.map_err(database)?;
            }
            let changed = tx.execute(&format!("UPDATE \"{schema}\".provider_secret_effects SET activated=true WHERE workspace_id=$1 AND operation_id=$2 AND credential_id=$3 AND NOT activated AND NOT compensated"), &[&workspace,&id.as_str(),&credential]).await.map_err(database)?;
            if changed != 1 { return Err(conflict()); }
            changed_material(&tx, &schema, &workspace, &key).await?;
            tx.commit().await.map_err(database)?;
            Ok(effect)
        })
    }
}

async fn authenticate_current(
    db: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    record: &Record,
    key: &SnapshotProtectionKey,
) -> PortResult<()> {
    record.authenticate(key)?;
    if record.activated {
        if !owned_after(db, schema, record).await? {
            return Err(conflict());
        }
        let value = read_material(db, schema, &record.workspace, &record.reference, key).await?;
        if key.fingerprint(&value)? != record.fingerprint {
            return Err(conflict());
        }
    } else {
        material::before_mutation(
            db,
            schema,
            &record.workspace,
            &record.reference,
            record.previous.as_ref(),
            record.mutation.kind(),
            key,
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn changed_material(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    key: &SnapshotProtectionKey,
) -> PortResult<()> {
    let count = tx.execute(&format!("UPDATE \"{schema}\".gateway_sync_workspaces SET material_revision=material_revision+1 WHERE workspace_id=$1 AND protection_key_id=$2"), &[&workspace,&key.identity().as_str()]).await.map_err(database)?;
    if count != 1 {
        return Err(conflict());
    }
    Ok(())
}
