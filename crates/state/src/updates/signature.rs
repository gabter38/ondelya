use anyhow::{Result, anyhow};
use ring::signature::{ED25519, UnparsedPublicKey};

/// What the checksum list's signature adds to the list's own name.
pub(super) const SUFFIX: &str = ".sig";
/// The public halves of the release keys, newest first. The current key signs every release as
/// it is published; the first one, whose private half was lost, still checks releases it signed.
const PUBLIC_KEYS: [[u8; 32]; 2] = [
    [
        0x36, 0x88, 0x3b, 0xc6, 0x7c, 0xc1, 0x0b, 0x8f, 0x87, 0x44, 0xe0, 0x2c,
        0x13, 0x70, 0x79, 0x74, 0xa9, 0xa3, 0xc1, 0xaa, 0x27, 0x5d, 0xe0, 0x8c,
        0x9d, 0x63, 0xbf, 0x75, 0x2e, 0xb8, 0xaf, 0xe8,
    ],
    [
        0x2c, 0x1f, 0x94, 0xb1, 0x67, 0x66, 0x64, 0x42, 0x1d, 0x9f, 0xcd, 0xdb,
        0x00, 0x76, 0x0b, 0x6e, 0x82, 0x51, 0xf5, 0x20, 0x42, 0x46, 0x61, 0x16,
        0x0a, 0x87, 0x6c, 0x1a, 0x1a, 0xcc, 0x4a, 0x7d,
    ],
];

/// Checks that `signature` was made by a release key over this checksum list for `version`.
/// The version is signed too, so an older signed release cannot pass for a newer one.
pub(super) fn verify(version: &str, sums: &str, signature: &[u8]) -> Result<()> {
    let signed = format!("ondelya {version}\n{sums}");
    PUBLIC_KEYS
        .iter()
        .any(|key| {
            UnparsedPublicKey::new(&ED25519, key)
                .verify(signed.as_bytes(), signature)
                .is_ok()
        })
        .then_some(())
        .ok_or_else(|| anyhow!("the update's signature is not valid"))
}
