//! Shared enterprise control-plane wire types. See the crate README for semantics.
//! Messages deliberately have no `Debug` implementation because snapshots carry secrets.

pub mod v1 {
    tonic::include_proto!("hiroute.control.v1");
}

pub mod billing;
pub mod bundles;
pub mod snapshots;
pub mod upstream_capture;

/// Optional internal Tier 2 service; the frozen control service is separate.
pub mod tier2 {
    pub mod v1 {
        include!(concat!(env!("OUT_DIR"), "/tier2/hiroute.tier2.v1.rs"));
    }
}
