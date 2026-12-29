use super::*;
use hiroute_control_protocol::snapshots::KeySpendingBudgetV1;
use hiroute_domain::*;

impl PgGatewaySnapshots {
    /// Exact source scope keeps unrelated configured sources and price history
    /// out of the live publication's materialization work.
    pub fn price_bindings_for_sources(
        &self,
        source_ids: &[String],
    ) -> PortResult<Vec<(ComputeSourceV1, SourceBindingV1)>> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let ids = source_ids.to_vec();
        self.repository.run(move|pool|async move{
            let client=pool.get().await.map_err(acquire_error)?;
            let rows=client.query(&format!("SELECT s.source_json,s.source_digest,b.binding_json,b.binding_digest,s.source_id,b.binding_id FROM \"{schema}\".compute_sources s JOIN \"{schema}\".source_bindings b USING(workspace_id,source_id) WHERE s.workspace_id=$1 AND s.source_id=ANY($2::text[]) ORDER BY b.binding_id"),&[&workspace,&ids]).await.map_err(database)?;
            rows.iter().map(|row|{
                let source:ComputeSourceV1=decode(&field::<String>(row,0)?)?;let binding:SourceBindingV1=decode(&field::<String>(row,2)?)?;
                source.validate_shape().map_err(|_|corrupt("snapshot.source.shape"))?;binding.validate_shape().map_err(|_|corrupt("snapshot.binding.shape"))?;
                if source.source_id!=field::<String>(row,4)? || binding.binding_id!=field::<String>(row,5)? || source.source_id!=binding.source_id || source.identity_digest!=binding.source_identity_digest || CanonicalDigest::of(&source).map_err(|_|corrupt("snapshot.source.digest"))?.as_str()!=field::<String>(row,1)? || CanonicalDigest::of(&binding).map_err(|_|corrupt("snapshot.binding.digest"))?.as_str()!=field::<String>(row,3)?{return Err(corrupt("snapshot.binding.scope"));}Ok((source,binding))
            }).collect()
        })
    }

    pub fn price_overrides_for_sources(
        &self,
        source_ids: &[String],
    ) -> PortResult<Vec<SourcePriceOverrideV1>> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().clone();
        let ids = source_ids.to_vec();
        self.repository.run(move|pool|async move{
            let client=pool.get().await.map_err(acquire_error)?;
            let rows=client.query(&format!("SELECT override_json,override_digest,revision,source_id FROM \"{schema}\".source_price_overrides WHERE workspace_id=$1 AND source_id=ANY($2::text[]) ORDER BY target_digest"),&[&workspace.as_str(),&ids]).await.map_err(database)?;
            rows.iter().map(|row|{
                let value:SourcePriceOverrideV1=decode(&field::<String>(row,0)?)?;value.validate().map_err(|_|corrupt("snapshot.price.shape"))?;
                if value.target.workspace_id!=workspace || value.target.source_id!=field::<String>(row,3)? || value.revision!=unsigned(field(row,2)?)? || CanonicalDigest::of(&value).map_err(|_|corrupt("snapshot.price.digest"))?.as_str()!=field::<String>(row,1)?{return Err(corrupt("snapshot.price.scope"));}Ok(value)
            }).collect()
        })
    }

    pub fn native_route(
        &self,
        source_id: &str,
        lineage: &CanonicalDigest,
    ) -> PortResult<Option<NativeSourceNetworkRecordV1>> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let source = source_id.to_owned();
        let lineage = lineage.clone();
        self.repository.run(move|pool|async move{
            let client=pool.get().await.map_err(acquire_error)?;
            let row=client.query_opt(&format!("SELECT record_json,record_digest,network_revision::text FROM \"{schema}\".gateway_native_routes WHERE workspace_id=$1 AND source_id=$2 AND lineage_digest=$3 ORDER BY network_revision DESC LIMIT 1"),&[&workspace,&source,&lineage.as_str()]).await.map_err(database)?;
            row.map(|row|{let record:NativeSourceNetworkRecordV1=decode(&field::<String>(&row,0)?)?;record.validate().map_err(|_|corrupt("snapshot.network.shape"))?;if record.source_id!=source || record.lineage_digest!=lineage || record.network_revision!=number(field(&row,2)?)? || CanonicalDigest::of(&record).map_err(|_|corrupt("snapshot.network.digest"))?.as_str()!=field::<String>(&row,1)?{return Err(corrupt("snapshot.network.scope"));}Ok(record)}).transpose()
        })
    }

    /// Metadata from the actual T29 provisioning owner, not an execution balance.
    /// Gateway reserve still fails closed if that ledger has not been provisioned.
    pub fn record_budget_period(&self, period: &KeySpendingBudgetV1) -> PortResult<()> {
        period
            .definition
            .validate()
            .map_err(|_| invalid("snapshot.budget.definition"))?;
        if period.budget_epoch == 0 || period.period_id.is_empty() || period.expires_at_unix_ms == 0
        {
            return Err(invalid("snapshot.budget.period"));
        }
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let key = self.protection.clone();
        let period = period.clone();
        self.repository.run(move|pool|async move{
            let mut client=pool.get().await.map_err(acquire_error)?;let tx=client.transaction().await.map_err(database)?;
            super::super::records::lock_workspace(&tx,&schema,&workspace).await?;
            let state=state::read(&tx,&schema,&workspace,&key).await?.ok_or_else(||unavailable("snapshot.workspace.uninitialized"))?;
            let row=tx.query_opt(&format!("SELECT definition_json,definition_digest FROM \"{schema}\".key_budget_definitions WHERE workspace_id=$1 AND budget_id=$2"),&[&workspace,&period.definition.budget_id]).await.map_err(database)?.ok_or_else(||invalid("snapshot.budget.missing"))?;
            let definition:KeyBudgetDefinitionV1=decode(&field::<String>(&row,0)?)?;let definition_digest=CanonicalDigest::of(&definition).map_err(|_|corrupt("snapshot.budget.digest"))?;
            if definition!=period.definition || definition_digest.as_str()!=field::<String>(&row,1)?{return Err(conflict("snapshot.budget.definition_changed"));}
            let previous=tx.query_opt(&format!("SELECT budget_epoch::text,period_id,expires_at_ms,definition_digest FROM \"{schema}\".gateway_budget_periods WHERE workspace_id=$1 AND control_epoch=$2 AND budget_id=$3 ORDER BY budget_epoch DESC LIMIT 1"),&[&workspace,&state.epoch,&definition.budget_id]).await.map_err(database)?;
            if let Some(previous)=previous{
                let epoch=number(field(&previous,0)?)?;
                if epoch==period.budget_epoch && field::<String>(&previous,1)?==period.period_id && unsigned(field(&previous,2)?)?==period.expires_at_unix_ms && field::<String>(&previous,3)?==definition_digest.as_str(){tx.commit().await.map_err(database)?;return Ok(());}
                if epoch>=period.budget_epoch{return Err(conflict("snapshot.budget.epoch"));}
            }
            tx.execute(&format!("INSERT INTO \"{schema}\".gateway_budget_periods(workspace_id,control_epoch,budget_id,definition_digest,budget_epoch,period_id,expires_at_ms) VALUES($1,$2,$3,$4,$5::text::numeric,$6,$7)"),&[&workspace,&state.epoch,&definition.budget_id,&definition_digest.as_str(),&period.budget_epoch.to_string(),&period.period_id,&revision(period.expires_at_unix_ms)?]).await.map_err(database)?;
            tx.execute(&format!("UPDATE \"{schema}\".gateway_sync_workspaces SET material_revision=material_revision+1 WHERE workspace_id=$1"),&[&workspace]).await.map_err(database)?;tx.commit().await.map_err(database)
        })
    }

    pub fn budget_period(
        &self,
        definition: &KeyBudgetDefinitionV1,
    ) -> PortResult<Option<KeySpendingBudgetV1>> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().to_string();
        let key = self.protection.clone();
        let definition = definition.clone();
        self.repository.run(move|pool|async move{
            let mut client=pool.get().await.map_err(acquire_error)?;let tx=client.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(database)?;
            let state=state::read(&tx,&schema,&workspace,&key).await?.ok_or_else(||unavailable("snapshot.workspace.uninitialized"))?;
            let row=tx.query_opt(&format!("SELECT definition_digest,budget_epoch::text,period_id,expires_at_ms FROM \"{schema}\".gateway_budget_periods WHERE workspace_id=$1 AND control_epoch=$2 AND budget_id=$3 ORDER BY budget_epoch DESC LIMIT 1"),&[&workspace,&state.epoch,&definition.budget_id]).await.map_err(database)?;
            let result=row.map(|row|{if CanonicalDigest::of(&definition).map_err(|_|invalid("snapshot.budget.digest"))?.as_str()!=field::<String>(&row,0)?{return Err(unavailable("snapshot.budget.reprovision_required"));}Ok(KeySpendingBudgetV1{definition,budget_epoch:number(field(&row,1)?)?,period_id:field(&row,2)?,expires_at_unix_ms:unsigned(field(&row,3)?)?})}).transpose()?;
            tx.commit().await.map_err(database)?;Ok(result)
        })
    }
}
