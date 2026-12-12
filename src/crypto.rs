//! age key handling.

// Classic X25519 keys, as in the design: every `age` release can decrypt them.
// age 0.13 marks them deprecated in favour of post-quantum keys.
#![allow(deprecated)]

use std::path::Path;

use age::secrecy::ExposeSecret;
use age::x25519::Identity;
use anyhow::{Context, anyhow};

/// Secret key type used to decrypt backups.
pub type SecretKey = age::x25519::Identity;
/// Public key type used to encrypt backups.
pub type PublicKey = age::x25519::Recipient;

/// Creates a new key pair, returned as (secret key, public key).
pub fn generate_identity() -> (String, String) {
    let identity = Identity::generate();
    let secret = identity.to_string().expose_secret().to_string();
    (secret, identity.to_public().to_string())
}

/// Reads the first secret key of an age identity file.
pub fn load_identity(path: &Path) -> anyhow::Result<SecretKey> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read key file {}", path.display()))?;
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("AGE-SECRET-KEY-"))
        .with_context(|| format!("no age secret key in {}", path.display()))?;
    line.parse()
        .map_err(|e| anyhow!("invalid secret key in {}: {e}", path.display()))
}

/// Parses age public keys.
pub fn parse_recipients(list: &[String]) -> anyhow::Result<Vec<PublicKey>> {
    list.iter()
        .map(|key| {
            key.parse()
                .map_err(|e| anyhow!("invalid recipient {key:?}: {e}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_identity_round_trips() {
        let (secret, public) = generate_identity();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.txt");
        std::fs::write(&path, format!("# public key: {public}\n{secret}\n")).unwrap();
        let identity = load_identity(&path).unwrap();
        assert_eq!(identity.to_public().to_string(), public);
        assert_eq!(parse_recipients(&[public]).unwrap().len(), 1);
    }

    #[test]
    fn rejects_bad_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.txt");
        std::fs::write(&path, "# only a comment\n").unwrap();
        assert!(load_identity(&path).is_err());
        assert!(parse_recipients(&["age1nope".to_string()]).is_err());
    }
}
