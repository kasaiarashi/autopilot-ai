//! The Teams app that holds a bot: a manifest and two icons in a zip file. A team adds it, and from
//! then on the bot can post there.

use chrono::{DateTime, Datelike, Timelike, Utc};
use flate2::Compression;
use flate2::write::DeflateEncoder;
use serde_json::json;
use std::io::Write;

const COLOR_ICON: &[u8] = include_bytes!("../public/teams-color.png");
const OUTLINE_ICON: &[u8] = include_bytes!("../public/teams-outline.png");
const SITE: &str = env!("CARGO_PKG_REPOSITORY");

/// Who the app says made it. Teams asks for the three addresses.
#[derive(Debug, Clone)]
pub struct Developer {
    pub name: String,
    pub website: String,
    pub privacy: String,
    pub terms: String,
}

impl Default for Developer {
    fn default() -> Self {
        Self {
            name: "AutoPilot".into(),
            website: SITE.into(),
            privacy: SITE.into(),
            terms: SITE.into(),
        }
    }
}

/// The app takes the id of its bot, so that building it again updates the same app. The shape is that of
/// an app for a bot that only posts, which a tenant took: Teams answers a manifest that it does not
/// like with a message that names no reason.
fn manifest(app_id: &str, developer: &Developer, version: &str) -> serde_json::Value {
    json!({
        "$schema": "https://developer.microsoft.com/json-schemas/teams/v1.25/MicrosoftTeams.schema.json",
        "manifestVersion": "1.25",
        "version": version,
        "id": app_id,
        "developer": {
            "name": developer.name,
            "websiteUrl": developer.website,
            "privacyUrl": developer.privacy,
            "termsOfUseUrl": developer.terms,
        },
        "name": { "short": "AutoPilot", "full": "AutoPilot notes" },
        "description": {
            "short": "Progress notes from AutoPilot.",
            "full": "Posts progress notes about AutoPilot jobs, such as delivered work, failures and open questions.",
        },
        "icons": { "color": "color.png", "outline": "outline.png" },
        "accentColor": "#3F53E0",
        "bots": [{
            "botId": app_id,
            "scopes": ["team"],
            "supportsFiles": false,
            "isNotificationOnly": true,
        }],
        "permissions": ["identity", "messageTeamMembers"],
        "validDomains": [],
        // Teams asks for it of every app with a bot in a team, from manifest 1.25 on.
        "supportsChannelFeatures": "tier1",
    })
}

/// CRC-32, as zip files use it.
fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg())
        })
    })
}

/// The date and time as a zip file holds them.
fn dos_time(now: DateTime<Utc>) -> (u16, u16) {
    let time = (now.hour() << 11) | (now.minute() << 5) | (now.second() / 2);
    let date = ((now.year().clamp(1980, 2107) - 1980) as u32) << 9 | (now.month() << 5) | now.day();
    (time as u16, date as u16)
}

fn deflated(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data)?;
    encoder.finish()
}

/// A zip file with compressed files, as the usual tools make it.
fn zip(files: &[(&str, &[u8])], now: DateTime<Utc>) -> std::io::Result<Vec<u8>> {
    let (time, date) = dos_time(now);
    let two = |out: &mut Vec<u8>, value: u16| out.extend(value.to_le_bytes());
    let four = |out: &mut Vec<u8>, value: u32| out.extend(value.to_le_bytes());
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        let packed = deflated(data)?;
        // What both headers of a file hold: the version needed, flags, the method (deflate), time,
        // date, checksum, both sizes and the lengths of the name and of the extra field.
        let mut shared = Vec::new();
        for value in [20, 0, 8, time, date] {
            two(&mut shared, value);
        }
        for value in [crc32(data), packed.len() as u32, data.len() as u32] {
            four(&mut shared, value);
        }
        two(&mut shared, name.len() as u16);
        two(&mut shared, 0);

        four(&mut out, 0x0403_4b50);
        out.extend(&shared);
        out.extend(name.as_bytes());
        out.extend(&packed);

        four(&mut directory, 0x0201_4b50);
        two(&mut directory, 20);
        directory.extend(&shared);
        // Comment length, disk, and both kinds of attributes.
        for _ in 0..3 {
            two(&mut directory, 0);
        }
        four(&mut directory, 0);
        four(&mut directory, offset);
        directory.extend(name.as_bytes());
    }
    let start = out.len() as u32;
    out.extend(&directory);
    four(&mut out, 0x0605_4b50);
    two(&mut out, 0);
    two(&mut out, 0);
    two(&mut out, files.len() as u16);
    two(&mut out, files.len() as u16);
    four(&mut out, directory.len() as u32);
    four(&mut out, start);
    two(&mut out, 0);
    Ok(out)
}

/// The package to upload to Teams.
pub fn package(app_id: &str, developer: &Developer, version: &str) -> std::io::Result<Vec<u8>> {
    let manifest = serde_json::to_string_pretty(&manifest(app_id, developer, version))?;
    zip(
        &[
            ("manifest.json", manifest.as_bytes()),
            ("color.png", COLOR_ICON),
            ("outline.png", OUTLINE_ICON),
        ],
        Utc::now(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The width and height in the header of a PNG file.
    fn size(png: &[u8]) -> (u32, u32) {
        let number = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
        (number(16), number(20))
    }

    #[test]
    fn the_icons_have_the_sizes_that_teams_asks_for() {
        assert_eq!(size(COLOR_ICON), (192, 192));
        assert_eq!(size(OUTLINE_ICON), (32, 32));
    }

    #[test]
    fn the_manifest_has_what_a_tenant_took_for_a_posting_bot() {
        let manifest = manifest("id", &Developer::default(), "1.0.1");
        assert_eq!(manifest["supportsChannelFeatures"], "tier1");
        assert_eq!(manifest["manifestVersion"], "1.25");
        assert_eq!(manifest["version"], "1.0.1");
        assert_eq!(manifest["name"]["short"], "AutoPilot");
    }

    /// The color type in the header of a PNG file: 6 is red, green, blue and transparency.
    #[test]
    fn the_icons_have_a_transparency_channel_and_no_colour_profile() {
        for icon in [COLOR_ICON, OUTLINE_ICON] {
            assert_eq!(icon[25], 6);
            assert!(!icon.windows(4).any(|word| word == b"iCCP"));
        }
    }

    #[test]
    fn the_package_holds_the_manifest_and_the_icons() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        let package = package(
            "00000000-0000-0000-0000-000000000001",
            &Developer::default(),
            "1.0.0",
        )
        .unwrap();
        assert!(package.starts_with(b"PK\x03\x04"));
        let end = &package[package.len() - 22..];
        assert_eq!(&end[..4], b"PK\x05\x06");
        assert_eq!(u16::from_le_bytes([end[10], end[11]]), 3);
    }
}
