//! Shared list population, deletion fences and cursor observation for restored epochs.
use super::*;

pub(crate) struct ListScope {
    pub epochs: Vec<String>,
    pub visible: Vec<i64>,
    workspace: WorkspaceId,
    current: String,
    bound: bool,
}

/// Trusted query fragments only; callers supply every runtime value as a parameter.
pub(crate) struct ListParameters<'a> {
    pub epochs: &'a str,
    pub from: &'a str,
    pub to: &'a str,
    pub watermark: &'a str,
}

pub(crate) struct ListPopulation {
    pub prefix: String,
    pub requests: &'static str,
    pub scope: String,
    pub content_deleted: &'static str,
}

impl ListScope {
    pub fn recovered(&self) -> bool {
        self.epochs.len() > 1
    }

    pub fn visibility(&self) -> Result<i64, Error> {
        self.visible.last().copied().ok_or(Error::Corrupt)
    }

    pub async fn capture<C: GenericClient + Sync>(
        db: &C,
        bound: Option<&WorkspaceId>,
        reader: &ObservationReaderContext,
        current: &str,
    ) -> Result<Self, Error> {
        Self::capture_workspace(db, bound, reader.workspace(), current).await
    }

    /// The V1 application has already admitted this workspace; no synthetic
    /// reader identity or capability is introduced to resolve its storage scope.
    pub async fn capture_workspace<C: GenericClient + Sync>(
        db: &C,
        bound: Option<&WorkspaceId>,
        workspace: &WorkspaceId,
        current: &str,
    ) -> Result<Self, Error> {
        let epochs = match bound {
            Some(bound) if bound == workspace => epochs(db, workspace, current).await?,
            Some(_) => return Err(Error::Unauthorized),
            None => vec![current.to_owned()],
        };
        Self::capture_epochs(db, workspace, current, epochs, bound.is_some()).await
    }

    pub(super) async fn capture_epochs<C: GenericClient + Sync>(
        db: &C,
        workspace: &WorkspaceId,
        current: &str,
        epochs: Vec<String>,
        bound: bool,
    ) -> Result<Self, Error> {
        let visible = visibilities(db, workspace.as_str(), &epochs).await?;
        Ok(Self {
            epochs,
            visible,
            workspace: workspace.clone(),
            current: current.into(),
            bound,
        })
    }

    pub async fn watermark<C: GenericClient + Sync>(&self, db: &C) -> Result<i64, Error> {
        db.query_one("SELECT COALESCE(MAX(id),0) FROM observation_query_request WHERE workspace=$1 AND control_epoch=ANY($2)", &[&self.workspace.as_str(), &self.epochs])
            .await.map_err(storage)?.try_get(0).map_err(storage)
    }

    pub async fn population<C: GenericClient + Sync>(
        &self,
        db: &C,
        from: i64,
        to: i64,
        watermark: i64,
        runs: Option<&Vec<String>>,
        parameters: ListParameters<'_>,
    ) -> Result<ListPopulation, Error> {
        let ListParameters {
            epochs,
            from: from_parameter,
            to: to_parameter,
            watermark: watermark_parameter,
        } = parameters;
        if !self.recovered() {
            return Ok(ListPopulation {
                prefix: "WITH".into(),
                requests: "observation_query_request",
                scope: format!("r.control_epoch=({epochs}::text[])[1]"),
                content_deleted: "FALSE",
            });
        }
        // This check uses its own fixed argument order. Population SQL below
        // independently formats the caller's parameter positions.
        let ambiguous: bool = db
            .query_one(
                include_str!("../sessions/ambiguous.sql"),
                &[
                    &self.workspace.as_str(),
                    &self.epochs,
                    &from,
                    &to,
                    &watermark,
                    &runs,
                ],
            )
            .await
            .map_err(storage)?
            .try_get(0)
            .map_err(storage)?;
        if ambiguous {
            return Err(Error::Corrupt);
        }
        Ok(ListPopulation {
            prefix: format!(
                include_str!("../sessions/recovered.sql"),
                epochs = epochs,
                from = from_parameter,
                to = to_parameter,
                watermark = watermark_parameter
            ),
            requests: "recovered_requests",
            scope: "TRUE".into(),
            content_deleted: "r.content_deleted",
        })
    }

    pub async fn check<C: GenericClient + Sync>(&self, db: &C) -> Result<(), Error> {
        if visibilities(db, self.workspace.as_str(), &self.epochs).await? != self.visible {
            return Err(Error::StalePreview);
        }
        if self.bound && epochs(db, &self.workspace, &self.current).await? != self.epochs {
            return Err(Error::StalePreview);
        }
        Ok(())
    }
}

async fn visibilities<C: GenericClient + Sync>(
    db: &C,
    workspace: &str,
    epochs: &[String],
) -> Result<Vec<i64>, Error> {
    db.query("SELECT COALESCE(m.visibility,0) FROM unnest($2::text[]) WITH ORDINALITY AS e(epoch,ord) LEFT JOIN observation_query_meta m ON m.workspace=$1 AND m.control_epoch=e.epoch ORDER BY e.ord", &[&workspace,&epochs])
        .await.map_err(storage)?.iter().map(|row|row.try_get(0).map_err(storage)).collect()
}
