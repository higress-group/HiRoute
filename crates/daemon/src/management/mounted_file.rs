use std::{io::Read, path::Path};
use zeroize::Zeroizing;

#[derive(Debug)]
pub enum MountedFileError {
    Unavailable,
    TooLarge,
}

pub fn read_mounted_file(
    path: &Path,
    limit: usize,
) -> Result<Zeroizing<Vec<u8>>, MountedFileError> {
    // Hold the resolved regular file across read, even if the projected volume rotates.
    let file = std::fs::canonicalize(path)
        .and_then(|path| hiroute_platform::private_fs::open_regular_file(&path))
        .map_err(|_| MountedFileError::Unavailable)?;
    let mut bytes = Zeroizing::new(Vec::new());
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| MountedFileError::Unavailable)?;
    if bytes.len() > limit {
        return Err(MountedFileError::TooLarge);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_oversized_or_nonregular_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mount");
        std::fs::write(&path, b"mount").unwrap();
        assert_eq!(read_mounted_file(&path, 5).unwrap().as_slice(), b"mount");
        assert!(matches!(
            read_mounted_file(&path, 4),
            Err(MountedFileError::TooLarge)
        ));
        assert!(matches!(
            read_mounted_file(dir.path(), 5),
            Err(MountedFileError::Unavailable)
        ));
    }
}
