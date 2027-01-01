//! Pinned Application price vectors, deduplicated by their existing semantic identity.
use super::super::{decode, encode, storage};
use super::scope::{self, Scope};
use deadpool_postgres::Transaction;
use hiroute_domain::{ObservationQueryError as Error, *};

pub(crate) async fn load(
    tx: &Transaction<'_>,
    scope: &Scope,
) -> Result<Option<AnalysisPricesV1>, Error> {
    let Some(id) = &scope.p else { return Ok(None) };
    let row=tx.query_opt("SELECT body,digest,bytes FROM observation_analysis_price WHERE workspace=$1 AND control_epoch=$2 AND id=$3 AND expires_ms>=$4",&[&scope.workspace,&scope.epoch,&id,&scope.expires_ms]).await.map_err(storage)?.ok_or(Error::StalePreview)?;
    let body: String = row.try_get(0).map_err(storage)?;
    if i64::try_from(body.len()).map_err(storage)? != row.try_get::<_, i64>(2).map_err(storage)? {
        return Err(Error::Corrupt);
    }
    let prices: AnalysisPricesV1 = decode(&body)?;
    let hash = semantic_digest(&prices)?;
    if hash != row.try_get::<_, String>(1).map_err(storage)?
        || scope::digest(&(&scope.workspace, &scope.epoch, &hash))? != *id
    {
        return Err(Error::Corrupt);
    }
    validate(scope, &prices).map_err(|_| Error::Corrupt)?;
    Ok(Some(prices))
}
fn validate(scope: &Scope, prices: &AnalysisPricesV1) -> Result<(), Error> {
    if prices.prices.len() > 4096 || prices.evaluated_at_ms < 0 {
        return Err(Error::InvalidQuery);
    }
    for p in &prices.prices {
        if p.quote.exact_target.workspace_id.as_str() != scope.workspace
            || p.quote.valuation_kind != PriceValuationKindV1::ApiEquivalent
            || p.quote.verify_digest().is_err()
            || p.quote.exact_target.validate().is_err()
            || hiroute_observation::valuation::value_attempt(
                &p.quote,
                &hiroute_observation::valuation::UsageBucketsV2::default(),
            )
            .is_err()
        {
            return Err(Error::InvalidQuery);
        }
    }
    Ok(())
}
fn semantic_digest(prices: &AnalysisPricesV1) -> Result<String, Error> {
    let mut semantic = serde_json::to_value(prices).map_err(|_| Error::InvalidQuery)?;
    if let Some(object) = semantic.as_object_mut() {
        object.remove("evaluated_at_ms");
    }
    if let Some(vector) = semantic.get_mut("prices").and_then(|v| v.as_array_mut()) {
        for p in vector.iter_mut() {
            if let Some(quote) = p.get_mut("quote").and_then(|v| v.as_object_mut()) {
                quote.remove("quote_digest");
                quote.remove("attempt_execution_at");
            }
        }
        vector.sort_by_key(|p| {
            p.get("binding_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned()
        });
    }
    scope::digest(&semantic)
}
pub(crate) async fn capture(
    tx: &Transaction<'_>,
    scope: &mut Scope,
    prices: &AnalysisPricesV1,
) -> Result<(), Error> {
    // An existing P is authoritative even if the caller can now obtain newer prices.
    if scope.p.is_some() {
        load(tx, scope).await?;
        return Ok(());
    }
    validate(scope, prices)?;
    scope::lock(tx, &scope.workspace, &scope.epoch).await?;
    let hash = semantic_digest(prices)?;
    if let Some(row)=tx.query_opt("SELECT id FROM observation_analysis_price WHERE workspace=$1 AND control_epoch=$2 AND digest=$3",&[&scope.workspace,&scope.epoch,&hash]).await.map_err(storage)?{
        let id:String=row.try_get(0).map_err(storage)?;
        tx.execute("UPDATE observation_analysis_price SET expires_ms=greatest(expires_ms,$4) WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&scope.workspace,&scope.epoch,&id,&scope.expires_ms]).await.map_err(storage)?;scope.p=Some(id);return Ok(())
    }
    // Quota reclamation never removes a P still needed by any live scope.
    tx.execute("DELETE FROM observation_analysis_price p WHERE p.workspace=$1 AND p.control_epoch=$2 AND p.expires_ms<=$3 AND NOT EXISTS(SELECT 1 FROM observation_analysis_scope s WHERE s.workspace=p.workspace AND s.control_epoch=p.control_epoch AND s.price_id=p.id AND s.expires_ms>$3)",&[&scope.workspace,&scope.epoch,&scope.created_ms]).await.map_err(storage)?;
    let row=tx.query_one("SELECT COUNT(*),COALESCE(SUM(bytes),0)::text FROM observation_analysis_price WHERE workspace=$1 AND control_epoch=$2",&[&scope.workspace,&scope.epoch]).await.map_err(storage)?;
    let count: i64 = row.try_get(0).map_err(storage)?;
    let bytes: u64 = row
        .try_get::<_, String>(1)
        .map_err(storage)?
        .parse()
        .map_err(|_| Error::Corrupt)?;
    let body = encode(prices)?;
    if count >= 64 || bytes.saturating_add(body.len() as u64) > 16 * 1024 * 1024 {
        return Err(Error::ReaderBusy);
    }
    let id = scope::digest(&(&scope.workspace, &scope.epoch, &hash))?;
    tx.execute("INSERT INTO observation_analysis_price(workspace,control_epoch,id,digest,body,evaluated_ms,expires_ms,bytes) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",&[&scope.workspace,&scope.epoch,&id,&hash,&body,&prices.evaluated_at_ms,&scope.expires_ms,&i64::try_from(body.len()).map_err(|_|Error::InvalidQuery)?]).await.map_err(storage)?;
    scope.p = Some(id);
    Ok(())
}
