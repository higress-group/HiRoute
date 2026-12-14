//! Shared enterprise control-plane wire types. See the crate README for semantics.
//! Messages deliberately have no `Debug` implementation because snapshots carry secrets.

pub mod v1 {
    tonic::include_proto!("hiroute.control.v1");
}

pub mod bundles;
pub mod snapshots;
pub mod upstream_capture;

/// Descriptor for tooling and cross-language interoperability checks.
pub const FILE_DESCRIPTOR_SET: &[u8] = tonic::include_file_descriptor_set!("control");

/// Internal optional evidence transport, independent of the frozen GatewayControl service.
pub mod loss {
    pub mod v1 {
        include!(concat!(env!("OUT_DIR"), "/loss/hiroute.loss.v1.rs"));
    }
}

/// Separate descriptor so the GatewayControl contract descriptor remains unchanged.
pub const LOSS_FILE_DESCRIPTOR_SET: &[u8] = tonic::include_file_descriptor_set!("loss");
/// Optional internal Tier 2 service; the frozen control service is separate.
pub mod tier2 {
    pub mod v1 {
        include!(concat!(env!("OUT_DIR"), "/tier2/hiroute.tier2.v1.rs"));
    }
    pub const FILE_DESCRIPTOR_SET: &[u8] = tonic::include_file_descriptor_set!("tier2");
}
