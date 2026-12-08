use anyhow::{Result, anyhow};
use ring::signature::{ED25519, UnparsedPublicKey};

/// What the checksum list's signature adds to the list's own name.
pub(super) const SUFFIX: &str = ".sig";
/// The public half of the release key. The private half stays on the publisher's computer, so
/// access to the GitHub account alone cannot sign an update.
const PUBLIC_KEY: [u8; 32] = [
    0x2c, 0x1f, 0x94, 0xb1, 0x67, 0x66, 0x64, 0x42, 0x1d, 0x9f, 0xcd, 0xdb,
    0x00, 0x76, 0x0b, 0x6e, 0x82, 0x51, 0xf5, 0x20, 0x42, 0x46, 0x61, 0x16,
    0x0a, 0x87, 0x6c, 0x1a, 0x1a, 0xcc, 0x4a, 0x7d,
];

/// Checks that `signature` was made by the release key over this checksum list for `version`.
/// The version is signed too, so an older signed release cannot pass for a newer one.
pub(super) fn verify(version: &str, sums: &str, signature: &[u8]) -> Result<()> {
    let signed = format!("ondelya {version}\n{sums}");
    UnparsedPublicKey::new(&ED25519, PUBLIC_KEY)
        .verify(signed.as_bytes(), signature)
        .map_err(|_| anyhow!("the update's signature is not valid"))
}
