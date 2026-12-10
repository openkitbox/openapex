//! Placeholder allocation. HMAC is deterministic, so no plaintext cache is
//! needed: the same key + kind + value always produces the same tag. The only
//! retained state is `placeholder -> full HMAC digest` for collision checks,
//! which cannot be reversed to plaintext.

use std::collections::BTreeMap;

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use super::types::{FindingKind, PlaceholderStyle, Redaction};

const TAG_HEX_LEN: usize = 16; // 64 bits
const MAX_TRIALS: usize = 64;
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

pub(crate) struct Allocator {
    key: [u8; 32],
    style: PlaceholderStyle,
    /// placeholder → full HMAC digest. Not plaintext.
    issued: BTreeMap<String, [u8; 32]>,
}

impl Allocator {
    #[must_use]
    pub(crate) fn new(key: [u8; 32], style: PlaceholderStyle) -> Self {
        Self {
            key,
            style,
            issued: BTreeMap::new(),
        }
    }

    /// Allocate a placeholder for one value. On a (very unlikely) tag
    /// collision for a different value, append a trial counter, keeping the
    /// mapping unambiguous.
    #[must_use]
    pub(crate) fn redact(&mut self, value: &str, kind: &FindingKind) -> Redaction {
        let digest = self.digest(kind, value);
        let tag = hex(&digest[..TAG_HEX_LEN / 2]);
        let mut placeholder = self.format(kind, &tag, value, 0);
        for trial in 1..=MAX_TRIALS {
            match self.issued.get(&placeholder) {
                None => break,
                Some(existing) if *existing == digest => break,
                Some(_) => placeholder = format!("<{}_{}_{}>", kind.as_str(), tag, trial),
            }
        }
        self.issued.insert(placeholder.clone(), digest);
        Redaction {
            placeholder,
            kind: kind.clone(),
            value: value.to_owned(),
        }
    }

    fn format(&self, kind: &FindingKind, tag: &str, value: &str, trial: usize) -> String {
        if trial > 0 {
            return format!("<{}_{}_{}>", kind.as_str(), tag, trial);
        }
        match self.style {
            PlaceholderStyle::Token => format!("<{}_{}>", kind.as_str(), tag),
            PlaceholderStyle::Natural => natural(kind, value, tag),
        }
    }

    fn digest(&self, kind: &FindingKind, value: &str) -> [u8; 32] {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key)
            .expect("HMAC-SHA256 accepts keys of any length");
        mac.update(kind.as_str().as_bytes());
        mac.update(b"\0");
        mac.update(value.as_bytes());
        mac.finalize().into_bytes().into()
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(HEX_DIGITS[usize::from(byte & 0xf)]));
    }
    out
}

fn natural(kind: &FindingKind, value: &str, tag: &str) -> String {
    match kind {
        FindingKind::Email => format!("redacted-{tag}@private.invalid"),
        FindingKind::Url => format!("https://private.invalid/r/{tag}"),
        FindingKind::IpAddress => {
            if value.contains(':') {
                format!("2001:db8::{tag}")
            } else {
                let last = u8::from_str_radix(&tag[..2], 16).unwrap_or(0) % 254 + 1;
                format!("192.0.2.{last}")
            }
        }
        FindingKind::Phone => {
            let last = u32::from_str_radix(&tag[..4], 16).unwrap_or(0) % 10_000;
            format!("+1-555-{last:04}")
        }
        FindingKind::PaymentCard => format!("411111111111{tag:0>4}", tag = &tag[..4]),
        FindingKind::CommonSecret | FindingKind::Custom(_) => {
            format!("<{}_{}>", kind.as_str(), tag)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_value_maps_to_same_placeholder() {
        let mut allocator = Allocator::new([7u8; 32], PlaceholderStyle::Natural);
        let first = allocator.redact("alice@example.com", &FindingKind::Email);
        let second = allocator.redact("alice@example.com", &FindingKind::Email);
        assert_eq!(first.placeholder, second.placeholder);
        assert!(first.placeholder.ends_with("@private.invalid"));
        assert_ne!(first.placeholder, first.value);
    }
}
