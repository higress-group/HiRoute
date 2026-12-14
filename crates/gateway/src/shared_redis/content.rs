//! Authenticated opaque history envelopes. Keys and plaintext never enter diagnostics.
use std::{io::Read, path::Path};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use zeroize::Zeroizing;

use super::RedisConfigError;

pub(super) const MAGIC: &[u8] = b"hiroute-content-aes256gcm/v1\0";
const NONCE_LEN: usize = 12;

pub(super) struct ContentCipher(LessSafeKey);

impl ContentCipher {
    pub(super) fn load(path: &Path) -> Result<Self, RedisConfigError> {
        // Borrow a mounted key without changing permissions or link ownership.
        // Bound the read before validating the fixed-size hexadecimal material.
        let canonical = std::fs::canonicalize(path).map_err(|_| RedisConfigError::ContentKey)?;
        let file = hiroute_platform::private_fs::open_regular_file(&canonical)
            .map_err(|_| RedisConfigError::ContentKey)?;
        let mut encoded = Zeroizing::new(Vec::with_capacity(67));
        file.take(67)
            .read_to_end(&mut encoded)
            .map_err(|_| RedisConfigError::ContentKey)?;
        let encoded = encoded
            .strip_suffix(b"\r\n")
            .or_else(|| encoded.strip_suffix(b"\n"))
            .unwrap_or(&encoded);
        let mut key = Zeroizing::new([0u8; 32]);
        if encoded.len() != 64 {
            return Err(RedisConfigError::ContentKey);
        }
        for (value, digits) in key.iter_mut().zip(encoded.chunks_exact(2)) {
            let high = (digits[0] as char)
                .to_digit(16)
                .ok_or(RedisConfigError::ContentKey)?;
            let low = (digits[1] as char)
                .to_digit(16)
                .ok_or(RedisConfigError::ContentKey)?;
            *value = ((high << 4) | low) as u8;
        }
        Self::from_bytes(key.as_ref()).map_err(|_| RedisConfigError::ContentKey)
    }

    fn from_bytes(key: &[u8]) -> Result<Self, ()> {
        UnboundKey::new(&AES_256_GCM, key)
            .map(|key| Self(LessSafeKey::new(key)))
            .map_err(|_| ())
    }

    pub(super) fn seal(&self, state_key: &str, payload: Vec<u8>) -> Result<Vec<u8>, ()> {
        let mut nonce = [0; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|_| ())?;
        let mut payload = payload;
        self.0
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(state_key),
                &mut payload,
            )
            .map_err(|_| ())?;
        let mut sealed = Vec::with_capacity(NONCE_LEN + payload.len());
        sealed.extend_from_slice(&nonce);
        sealed.extend_from_slice(&payload);
        // History cells embed this envelope in a JSON string through Redis cjson.
        let encoded = STANDARD.encode(sealed);
        let mut envelope = Vec::with_capacity(MAGIC.len() + encoded.len());
        envelope.extend_from_slice(MAGIC);
        envelope.extend_from_slice(encoded.as_bytes());
        Ok(envelope)
    }

    pub(super) fn open(&self, state_key: &str, envelope: Vec<u8>) -> Result<Vec<u8>, ()> {
        let encoded = envelope.strip_prefix(MAGIC).ok_or(())?;
        let mut sealed = STANDARD.decode(encoded).map_err(|_| ())?;
        if sealed.len() < NONCE_LEN + 16 {
            return Err(());
        }
        let nonce = sealed[..NONCE_LEN].try_into().map_err(|_| ())?;
        let plaintext = self
            .0
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(state_key),
                &mut sealed[NONCE_LEN..],
            )
            .map_err(|_| ())?;
        Ok(plaintext.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypted_history_round_trip_binds_session_and_detects_tampering() {
        let cipher = ContentCipher::from_bytes(&[7; 32]).unwrap();
        let plaintext = b"private-visible-snippet".to_vec();
        let sealed = cipher
            .seal("tenant:session:a:ah:state", plaintext.clone())
            .unwrap();
        assert!(
            !sealed
                .windows(plaintext.len())
                .any(|bytes| bytes == plaintext)
        );
        assert_eq!(
            cipher
                .open("tenant:session:a:ah:state", sealed.clone())
                .unwrap(),
            plaintext
        );
        assert!(
            cipher
                .open("tenant:session:b:ah:state", sealed.clone())
                .is_err()
        );
        assert!(
            cipher
                .open("tenant:session:a:ah:state:prepared", sealed.clone())
                .is_err()
        );
        assert!(
            ContentCipher::from_bytes(&[8; 32])
                .unwrap()
                .open("tenant:session:a:ah:state", sealed.clone())
                .is_err()
        );
        let mut tampered = sealed;
        *tampered.last_mut().unwrap() ^= 1;
        assert!(cipher.open("tenant:session:a:ah:state", tampered).is_err());
        assert!(cipher.open("tenant:session:a:ah:state", plaintext).is_err());
    }

    #[test]
    fn encrypted_envelope_survives_the_history_json_string_cell() {
        let cipher = ContentCipher::from_bytes(&[7; 32]).unwrap();
        let payload = br#"{"visible":"private snippet","binary_digest":[0,255,128]}"#.to_vec();
        let sealed = cipher
            .seal("tenant:session:a:ah:state", payload.clone())
            .unwrap();
        let text = std::str::from_utf8(&sealed).unwrap();
        let cell = serde_json::json!({"payload": text});
        let encoded_cell = serde_json::to_vec(&cell).unwrap();
        let decoded_cell: serde_json::Value = serde_json::from_slice(&encoded_cell).unwrap();
        let retained = decoded_cell["payload"]
            .as_str()
            .unwrap()
            .as_bytes()
            .to_vec();
        assert_eq!(retained, sealed);
        assert_eq!(
            cipher.open("tenant:session:a:ah:state", retained).unwrap(),
            payload
        );
    }

    #[test]
    fn prepared_envelope_authenticates_its_exact_sibling_address() {
        let cipher = ContentCipher::from_bytes(&[7; 32]).unwrap();
        let key = "tenant:session:a:history:branch:prepared";
        let payload = br#"{"schema_version":"hiroute.gateway.agent-history-prepared/v1"}"#;
        let sealed = cipher.seal(key, payload.to_vec()).unwrap();
        assert_eq!(cipher.open(key, sealed.clone()).unwrap(), payload);
        for wrong in [
            "tenant:session:a:history:branch",
            "tenant:session:b:history:branch:prepared",
            "tenant:session:a:history:other:prepared",
        ] {
            assert!(cipher.open(wrong, sealed.clone()).is_err());
        }
        assert!(
            ContentCipher::from_bytes(&[8; 32])
                .unwrap()
                .open(key, sealed.clone())
                .is_err()
        );
        let mut changed = sealed;
        let last = changed.last_mut().unwrap();
        *last = if *last == b'A' { b'B' } else { b'A' };
        assert!(cipher.open(key, changed).is_err());
    }

    #[test]
    fn configured_key_file_is_validated_and_redacted() {
        let path = std::env::temp_dir().join(format!(
            "hiroute-content-key-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut config = super::super::RedisConfig::new(
            "rediss://localhost:6379".into(),
            "gateway".into(),
            "password-file".into(),
            "ca-file".into(),
            "tenant:".into(),
        );
        config.content_key_file = Some(path.clone());
        let secret = "07".repeat(32);
        std::fs::write(&path, format!("{secret}\n")).unwrap();
        let client = super::super::SharedRedis::new(config.clone()).unwrap();
        let plaintext = b"visible-history".to_vec();
        let sealed = client
            .encode_content("tenant:session:main", plaintext.clone())
            .unwrap();
        assert_eq!(
            client
                .decode_content("tenant:session:main", sealed.clone())
                .unwrap(),
            plaintext
        );
        assert!(
            client
                .decode_content("tenant:session:main", plaintext)
                .is_err()
        );
        let debug = format!("{config:?} {client:?}");
        assert!(!debug.contains(&secret));
        assert!(!debug.contains(path.to_str().unwrap()));
        config.content_key_file = None;
        let local = super::super::SharedRedis::new(config.clone()).unwrap();
        assert!(local.decode_content("tenant:session:main", sealed).is_err());
        assert_eq!(
            local
                .encode_content("tenant:session:main", b"legacy".to_vec())
                .unwrap(),
            b"legacy"
        );
        assert_eq!(
            local
                .decode_content("tenant:session:main", b"legacy".to_vec())
                .unwrap(),
            b"legacy"
        );
        config.content_key_file = Some(path.clone());
        for invalid in [
            "",
            "bad-key",
            &"gg".repeat(32),
            &"0".repeat(63),
            &"0".repeat(67),
            &"0".repeat(1_000_000),
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(matches!(
                super::super::SharedRedis::new(config.clone()),
                Err(RedisConfigError::ContentKey)
            ));
        }
        #[cfg(unix)]
        {
            // Match management's borrowed projected-Secret admission: follow the
            // configured mount link, retain foreign permissions, reject special
            // files without waiting for a FIFO peer.
            use std::os::unix::fs::{PermissionsExt, symlink};
            let projected = path.with_extension("projected");
            std::fs::write(&path, format!("{secret}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o440)).unwrap();
            symlink(&path, &projected).unwrap();
            assert!(ContentCipher::load(&projected).is_ok());
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o440
            );
            std::fs::remove_file(&projected).unwrap();
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&projected)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(matches!(
                ContentCipher::load(&projected),
                Err(RedisConfigError::ContentKey)
            ));
            std::fs::remove_file(&projected).unwrap();
        }
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            super::super::SharedRedis::new(config),
            Err(RedisConfigError::ContentKey)
        ));
    }

    #[test]
    fn each_envelope_uses_a_fresh_nonce() {
        let cipher = ContentCipher::from_bytes(&[7; 32]).unwrap();
        let first = cipher.seal("same-state", b"same-payload".to_vec()).unwrap();
        let second = cipher.seal("same-state", b"same-payload".to_vec()).unwrap();
        assert_ne!(first, second);
    }
}
