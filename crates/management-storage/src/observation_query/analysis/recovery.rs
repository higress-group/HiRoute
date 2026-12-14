//! Epoch coordinates for a retained analysis lease owned only by the serving epoch.
mod hydrate;
mod locks;
mod population;
mod schema;
mod views;
use hiroute_domain::ObservationQueryError as Error;
pub(crate) use population::{
    EpochMember, Population, anchor, authorize, capture, epochs, members, resolve, revisions,
    selector, sources,
};
use serde::{Deserialize, Serialize};

pub(crate) use schema::validate as validate_schema;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NativeLease {
    pub epoch: String,
    pub r: u64,
    pub used_edges: Vec<u64>,
    pub used_roots: Vec<(String, String)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Capture {
    pub epochs: Vec<String>,
    pub source_revisions: Vec<i64>,
    #[serde(default)]
    pub visibility: Vec<i64>,
    pub native: Vec<NativeLease>,
    pub numeric: Option<Vec<u64>>,
}

impl Capture {
    pub(crate) fn validate(&self, current: &str) -> Result<(), Error> {
        if self.epochs.iter().any(|epoch| {
            epoch.is_empty() || epoch.len() > 256 || epoch.chars().any(char::is_control)
        }) || self.source_revisions.iter().any(|revision| *revision < 0)
            || self.epochs.len() < 2
            || self.epochs.last().map(String::as_str) != Some(current)
            || self.epochs.len() != self.source_revisions.len()
            || (!self.visibility.is_empty() && self.visibility.len() != self.epochs.len())
            || self.epochs.len() != self.native.len()
            || self
                .epochs
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != self.epochs.len()
            || self
                .epochs
                .iter()
                .zip(&self.native)
                .any(|(epoch, lease)| epoch != &lease.epoch)
            || self
                .numeric
                .as_ref()
                .is_some_and(|v| v.len() != self.epochs.len())
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

pub(crate) use population::keyword_matches;

pub(crate) use population::{member_prefix, request_population, source_epochs};

pub(crate) use hydrate::{content, contexts, reasons};
pub(crate) use views::{conversations, group_members};

pub(crate) use views::transitions;

pub(crate) use locks::{MetaLocks, lock_lineage};

pub(crate) use population::validate_anchors;

#[cfg(test)]
mod tests {
    use super::*;
    fn capture() -> Capture {
        Capture {
            epochs: vec!["checkpoint".into(), "current".into()],
            source_revisions: vec![4, 7],
            visibility: vec![0, 0],
            native: vec![
                NativeLease {
                    epoch: "checkpoint".into(),
                    r: 3,
                    used_edges: vec![],
                    used_roots: vec![],
                },
                NativeLease {
                    epoch: "current".into(),
                    r: 2,
                    used_edges: vec![],
                    used_roots: vec![],
                },
            ],
            numeric: Some(vec![8, 5]),
        }
    }
    #[test]
    fn equal_physical_ids_never_create_a_cross_namespace_native_anchor() {
        let old = anchor("workspace", "old", "physical-session").unwrap();
        let current = anchor("workspace", "current", "physical-session").unwrap();
        assert_ne!(old, current);
        assert_ne!(old, anchor("another", "old", "physical-session").unwrap());
        assert!(hiroute_domain::SessionId::parse(&old).is_ok());
    }

    #[test]
    fn portable_current_id_cannot_collide_with_a_historical_analysis_anchor() {
        let forged = anchor("workspace", "old", "physical-session").unwrap();
        assert!(
            hiroute_domain::SessionId::parse(&forged).is_ok(),
            "the domain does not reserve analysis prefixes"
        );
        let member = |epoch: &str, id: &str, group: &str| EpochMember {
            epoch: epoch.into(),
            member: super::super::scope::Member {
                id: id.into(),
                anchor: group.into(),
                predecessor: None,
                gap: None,
                edge_versions: vec![],
            },
        };
        let values = vec![
            member("old", "physical-session", &forged),
            member("current", &forged, &forged),
        ];
        assert!(matches!(validate_anchors(&values), Err(Error::Corrupt)));
        let same = vec![
            member("old", "physical-session", &forged),
            member("old", "successor", &forged),
        ];
        assert!(
            validate_anchors(&same).is_ok(),
            "a proven same-epoch group remains legal"
        );
    }

    #[test]
    fn internal_epoch_pins_are_ordered_unique_and_cover_the_same_lineage() {
        assert!(capture().validate("current").is_ok());
        let mut duplicate = capture();
        duplicate.epochs[0] = "current".into();
        assert!(duplicate.validate("current").is_err());
        let mut missing = capture();
        missing.numeric = Some(vec![5]);
        assert!(missing.validate("current").is_err());
        let mut reordered = capture();
        reordered.native.swap(0, 1);
        assert!(reordered.validate("current").is_err());
        let mut foreign = capture();
        foreign.epochs[0] = "checkpoint\n".into();
        assert!(foreign.validate("current").is_err());
    }
}
