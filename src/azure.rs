//! Pictures for a Teams bot. A bot cannot upload a file to a channel, so each picture goes to a private
//! Azure Blob container, and the note's card shows it through a link that can only read that one picture,
//! until a date. The account key and the links never appear in a message or an error.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::hash::{BuildHasher, Hasher};

pub const VERSION: &str = "2022-11-02";
/// How long the link that writes a picture works.
const WRITE_MINUTES: i64 = 15;

/// A container that takes pictures.
#[derive(Clone)]
pub struct Container {
    /// The address of the storage account's blob service.
    pub url: String,
    pub account: String,
    pub name: String,
    key: Vec<u8>,
    /// How long the link in a note works.
    pub link_days: u32,
}

// By hand, so that the key cannot end up in a log.
impl std::fmt::Debug for Container {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Container({}/{})", self.account, self.name)
    }
}

/// Where to write one picture, and the link that shows it.
pub struct Upload {
    pub write: String,
    pub read: String,
}

fn percent_encoded(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// A name that no other upload has, which keeps the picture's own name readable.
fn blob_name(file: &str, now: DateTime<Utc>) -> String {
    // The standard library seeds each `RandomState` from the system's random numbers.
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let digest = Sha256::digest(random.to_le_bytes());
    let word: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
    let safe: String = file
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{}-{word}-{safe}", now.format("%Y%m%d-%H%M%S"))
}

impl Container {
    /// `key` is the account key as Azure shows it.
    pub fn new(
        url: String,
        account: String,
        name: String,
        key: &str,
        link_days: u32,
    ) -> Result<Self, String> {
        let key = STANDARD
            .decode(key.trim())
            .map_err(|_| "the storage key is not an Azure account key".to_string())?;
        Ok(Self {
            url,
            account,
            name,
            key,
            link_days,
        })
    }

    /// The query of a shared access signature for one blob, over https only.
    fn signature(&self, blob: &str, permissions: &str, expiry: DateTime<Utc>) -> String {
        let expiry = expiry.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let resource = format!("/blob/{}/{}/{blob}", self.account, self.name);
        // The 16 fields of this version, in order: permissions, start, expiry, resource, identifier,
        // IP, protocol, version, resource type, snapshot, encryption scope and 5 response headers.
        let signed = [
            permissions,
            "",
            &expiry,
            &resource,
            "",
            "",
            "https",
            VERSION,
            "b",
            "",
            "",
            "",
            "",
            "",
            "",
            "",
        ]
        .join("\n");
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC takes a key of any length");
        mac.update(signed.as_bytes());
        let signature = STANDARD.encode(mac.finalize().into_bytes());
        format!(
            "sv={VERSION}&spr=https&se={}&sr=b&sp={permissions}&sig={}",
            percent_encoded(&expiry),
            percent_encoded(&signature)
        )
    }

    pub fn upload(&self, file: &str, now: DateTime<Utc>) -> Upload {
        let blob = blob_name(file, now);
        let address = format!("{}/{}/{blob}", self.url, self.name);
        let write = self.signature(&blob, "cw", now + chrono::Duration::minutes(WRITE_MINUTES));
        let read = self.signature(
            &blob,
            "r",
            now + chrono::Duration::days(i64::from(self.link_days)),
        );
        Upload {
            write: format!("{address}?{write}"),
            read: format!("{address}?{read}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn a_link_is_signed_as_azure_expects() {
        let key = STANDARD.encode(b"a test key");
        let container = Container::new(
            "https://acct.blob.core.windows.net".into(),
            "acct".into(),
            "shots".into(),
            &key,
            30,
        )
        .unwrap();
        let expiry = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
        // The signature was made apart from this code, from the same text and key.
        assert_eq!(
            container.signature("a.png", "r", expiry),
            "sv=2022-11-02&spr=https&se=2026-01-02T03%3A04%3A05Z&sr=b&sp=r&sig=%2BRbnxAPirjHD3dM7GPUq%2F5bMH4kW5FfVHvOs4l%2Fi%2F0E%3D"
        );
        assert!(!format!("{container:?}").contains(&key));
        let upload = container.upload("my shot (1).png", expiry);
        assert!(upload.read.contains("/shots/20260102-030405-"));
        assert!(upload.read.contains("-my_shot__1_.png?"));
        assert!(upload.write.contains("&sp=cw&"));
        assert!(Container::new(String::new(), "a".into(), "b".into(), "!!", 1).is_err());
    }
}
