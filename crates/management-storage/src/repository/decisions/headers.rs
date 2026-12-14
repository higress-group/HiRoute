//! Safe current-generation projection; header bytes remain in the protected material port.
use super::*;
impl PgControlRepository {
    pub fn saved_decision_header_generation(&self, id: &str) -> PortResult<Option<u64>> {
        let schema = self.schema().to_owned();
        let workspace = self.workspace().to_string();
        let id = id.to_owned();
        self.run(move|pool|async move{
            let client=pool.get().await.map_err(|_|unavailable("decision.pg.acquire"))?;
            let row=client.query_opt(&format!("SELECT generation::text,reference_json,valid_until_ms,revoked FROM \"{schema}\".gateway_protected_materials WHERE workspace_id=$1 AND kind='provider' AND material_id=$2 ORDER BY generation DESC LIMIT 1"),&[&workspace,&id]).await.map_err(database)?;
            let Some(row)=row else{return Ok(None)};
            let generation=field::<String>(&row,0)?.parse::<u64>().map_err(|_|corrupt("decision.pg.header_generation"))?;
            let reference:CredentialRefV1=decode(&field::<String>(&row,1)?)?;
            if reference.credential_id()!=id || reference.generation()!=generation || reference.owner_scope()!=workspace || reference.subject()!="hirouted" || reference.purpose()!="http-header" || !reference.allowed_destinations().is_empty(){return Err(corrupt("decision.pg.header_scope"));}
            let expiry=field::<Option<i64>>(&row,2)?.map(unsigned).transpose()?;
            let now=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|_|unavailable("decision.pg.clock"))?.as_millis();
            if field::<bool>(&row,3)? || expiry.is_some_and(|until|u128::from(until)<=now){return Ok(None)}
            Ok(Some(generation))
        })
    }
}
