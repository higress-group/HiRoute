//! Observation-format adapter for the stopped-source import composition.
use hiroute_local_storage::{
    LocalStorageError,
    offline_import::{
        ObservationImportConnection, ObservationImportDigest, ObservationImportVerifier,
    },
};
use hiroute_observation::{ContentDigestAccumulator, DigestAuthority, LocalObservationStore};

pub struct ObservationVerifier;

impl ObservationImportVerifier for ObservationVerifier {
    fn validate_snapshot(
        &self,
        connection: &ObservationImportConnection,
    ) -> Result<(), LocalStorageError> {
        LocalObservationStore::validate_import_snapshot(connection)
            .map_err(|_| LocalStorageError::InvalidData)
    }
    fn content_accumulator(
        &self,
        key: [u8; 32],
        media_type: &str,
    ) -> Box<dyn ObservationImportDigest> {
        Box::new(ContentDigest(
            DigestAuthority::new(key).content_accumulator(media_type),
        ))
    }
    fn chunk_bytes(&self) -> usize {
        hiroute_observation::managed_text::CHUNK_BYTES
    }
}

struct ContentDigest(ContentDigestAccumulator);
impl ObservationImportDigest for ContentDigest {
    fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
    fn finish(self: Box<Self>) -> (String, u64) {
        let (digest, size) = self.0.finish();
        (digest.as_str().to_owned(), size)
    }
}
