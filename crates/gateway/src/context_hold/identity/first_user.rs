//! Hash the complete observation anchor equally before and after Replay externalization.
use std::io::Read;

use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::content_ref::ContentValueExt;
use crate::replay::ReplayStore;
use crate::server::core_runtime::model_ir::{ContentPart, MessageRole, ModelRequestIRV1};

const PUBLIC_WRAPPERS: &[&str] = &[
    "# AGENTS.md instructions",
    "<environment_context>",
    "<system-reminder>",
    "<recommended_plugins>",
    "<send_user_message_question_reply>",
];

pub(super) fn first_user_digest(
    request: &ModelRequestIRV1,
    key: &[u8; 32],
    replay: Option<&ReplayStore>,
) -> Option<[u8; 32]> {
    let message = request
        .messages
        .iter()
        .find(|m| m.role == MessageRole::User)?;
    if message.content.is_empty() {
        return None;
    }
    let mut budget = super::super::fingerprint::FingerprintBudget::default();
    let mut mac = Hmac::<Sha256>::new_from_slice(key).ok()?;
    mac.update(b"complete-first-user/v1");
    let mut non_whitespace = false;
    for (index, part) in message.content.iter().enumerate() {
        let ContentPart::Text { text } = part else {
            return None;
        };
        let reference = text.content_ref();
        let bytes = reference
            .as_ref()
            .map_or(text.len() as u64, |r| r.byte_len());
        budget.bytes(usize::try_from(bytes).ok()?)?;
        mac.update(&bytes.to_be_bytes());
        let scan = if let Some(reference) = reference {
            scan_text(replay?.reader(&reference).ok()?, &mut mac, index == 0)?
        } else {
            scan_text(text.as_bytes(), &mut mac, index == 0)?
        };
        non_whitespace |= scan;
    }
    non_whitespace.then(|| mac.finalize().into_bytes().into())
}

fn scan_text(mut reader: impl Read, mac: &mut Hmac<Sha256>, reject_public: bool) -> Option<bool> {
    let mut bytes = [0_u8; 8196];
    let mut retained = 0;
    let mut non_whitespace = false;
    let mut line_prefix = String::new();
    let mut matching = reject_public;
    loop {
        let count = reader.read(&mut bytes[retained..8192]).ok()?;
        if count == 0 {
            return (retained == 0).then_some(non_whitespace);
        }
        mac.update(&bytes[retained..retained + count]);
        let total = retained + count;
        let text = match std::str::from_utf8(&bytes[..total]) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() => {
                std::str::from_utf8(&bytes[..error.valid_up_to()]).ok()?
            }
            Err(_) => return None,
        };
        for character in text.chars() {
            non_whitespace |= !character.is_whitespace();
            if character == '\n' {
                line_prefix.clear();
                matching = reject_public;
            } else if matching {
                if line_prefix.is_empty() && character.is_whitespace() {
                    continue;
                }
                line_prefix.push(character);
                if PUBLIC_WRAPPERS.contains(&line_prefix.as_str()) {
                    return None;
                }
                matching = PUBLIC_WRAPPERS.iter().any(|m| m.starts_with(&line_prefix));
            }
        }
        let consumed = text.len();
        retained = total - consumed;
        bytes.copy_within(consumed..total, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ShortReads<'a>(&'a [u8]);
    impl Read for ShortReads<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            let count = bytes.len().min(self.0.len()).min(3);
            bytes[..count].copy_from_slice(&self.0[..count]);
            self.0 = &self.0[count..];
            Ok(count)
        }
    }

    #[test]
    fn streamed_unicode_hash_matches_inline_and_checks_late_public_wrappers() {
        let key = [7; 32];
        let text = format!("{}用户任务", "上下文 ".repeat(3000));
        let mut inline = Hmac::<Sha256>::new_from_slice(&key).unwrap();
        let mut streamed = Hmac::<Sha256>::new_from_slice(&key).unwrap();
        assert_eq!(scan_text(text.as_bytes(), &mut inline, true), Some(true));
        assert_eq!(
            scan_text(ShortReads(text.as_bytes()), &mut streamed, true),
            Some(true)
        );
        assert_eq!(
            inline.finalize().into_bytes(),
            streamed.finalize().into_bytes()
        );
        for rejected in [
            " \u{2003}\n\u{3000}\t".to_owned(),
            format!("{}\n  <system-reminder>context", "plain text".repeat(2000)),
        ] {
            let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
            assert_ne!(
                scan_text(ShortReads(rejected.as_bytes()), &mut mac, true),
                Some(true)
            );
        }
    }
}
