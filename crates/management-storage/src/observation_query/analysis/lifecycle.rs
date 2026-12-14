//! Ordinary bounded maintenance owns lease retirement; pagination never renews it.
use super::super::storage;
use super::scope;
use deadpool_postgres::Transaction;
use hiroute_domain::ObservationQueryError as Error;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LeaseCleanup {
    pub scopes: u64,
    pub prices: u64,
    pub minimum_live_numeric: Option<u64>,
}
/// The numeric owner uses this floor before retiring immutable E input versions.
pub(crate) async fn minimum_live_numeric(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    now: i64,
) -> Result<Option<u64>, Error> {
    let row=tx.query_one("SELECT MIN(e)::text FROM(SELECT numeric_revision AS e FROM observation_analysis_scope WHERE workspace=$1 AND control_epoch=$2 AND expires_ms>$3 AND numeric_revision IS NOT NULL UNION ALL SELECT (s.body::jsonb->'recovery'->'numeric'->>((source.ord-1)::integer))::numeric AS e FROM observation_analysis_scope s CROSS JOIN LATERAL jsonb_array_elements_text(s.body::jsonb->'recovery'->'epochs') WITH ORDINALITY source(epoch,ord) WHERE s.workspace=$1 AND s.expires_ms>$3 AND source.epoch=$2 AND jsonb_typeof(s.body::jsonb->'recovery'->'numeric')='array') retained",&[&workspace,&epoch,&now]).await.map_err(storage)?;
    row.try_get::<_, Option<String>>(0)
        .map_err(storage)?
        .map(|n| n.parse().map_err(|_| Error::Corrupt))
        .transpose()
}
pub(crate) async fn expire(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    now: i64,
) -> Result<LeaseCleanup, Error> {
    if now < 0 {
        return Err(Error::InvalidQuery);
    }
    scope::lock(tx, workspace, epoch).await?;
    let scopes=tx.execute("DELETE FROM observation_analysis_scope s USING (SELECT workspace,control_epoch,id FROM observation_analysis_scope WHERE workspace=$1 AND control_epoch=$2 AND expires_ms<=$3 ORDER BY expires_ms,id LIMIT 8 FOR UPDATE) expired WHERE s.workspace=expired.workspace AND s.control_epoch=expired.control_epoch AND s.id=expired.id",&[&workspace,&epoch,&now]).await.map_err(storage)?;
    let prices=tx.execute("DELETE FROM observation_analysis_price p USING (SELECT p.workspace,p.control_epoch,p.id FROM observation_analysis_price p WHERE p.workspace=$1 AND p.control_epoch=$2 AND p.expires_ms<=$3 AND NOT EXISTS(SELECT 1 FROM observation_analysis_scope s WHERE s.workspace=p.workspace AND s.control_epoch=p.control_epoch AND s.price_id=p.id AND s.expires_ms>$3) ORDER BY p.expires_ms,p.id LIMIT 8 FOR UPDATE) expired WHERE p.workspace=expired.workspace AND p.control_epoch=expired.control_epoch AND p.id=expired.id",&[&workspace,&epoch,&now]).await.map_err(storage)?;
    Ok(LeaseCleanup {
        scopes,
        prices,
        minimum_live_numeric: minimum_live_numeric(tx, workspace, epoch, now).await?,
    })
}
