use std::io;
use std::path::Path;
use std::time::SystemTime;

use tonic::metadata::{Ascii, MetadataValue};

pub(super) struct CachedToken {
    pub stamp: CredentialStamp,
    pub authorization: MetadataValue<Ascii>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CredentialStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
}

impl CredentialStamp {
    pub async fn read(path: &Path) -> io::Result<Self> {
        let metadata = tokio::fs::metadata(path).await?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            identity: (metadata.dev(), metadata.ino()),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}
