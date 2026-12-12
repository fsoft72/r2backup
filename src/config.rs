//! Configuration file and R2 credentials.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::Deserialize;

/// Default size of one upload part, in bytes.
pub const DEFAULT_PART_SIZE: u64 = 64 * MIB;
const MIB: u64 = 1024 * 1024;
const MIN_PART_SIZE_MIB: u64 = 5;
const MAX_PART_SIZE_MIB: u64 = 5120;
const DEFAULT_STATE_DIR: &str = "/var/lib/r2backup";

/// Resolved configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// S3 endpoint URL.
    pub endpoint: String,
    /// Bucket name.
    pub bucket: String,
    /// age public keys, empty on a restore only machine.
    pub recipients: Vec<String>,
    /// Directory holding locks and snapshot files.
    pub state_dir: PathBuf,
    /// Upload part size in bytes.
    pub part_size: u64,
    /// R2 access key id.
    pub access_key_id: String,
    /// R2 secret access key.
    pub secret_access_key: String,
}

/// Configuration file as written by the user.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    account_id: Option<String>,
    endpoint: Option<String>,
    bucket: String,
    #[serde(default)]
    recipients: Vec<String>,
    state_dir: Option<PathBuf>,
    part_size_mib: Option<u64>,
    access_key_id: Option<String>,
    secret_access_key: Option<String>,
}

/// Loads the configuration file; environment variables override credentials.
pub fn load(path: &Path) -> anyhow::Result<Config> {
    let context = || format!("cannot read config {}", path.display());
    let text = fs::read_to_string(path).with_context(context)?;
    // The parse error is reduced to its message: the full one quotes the file.
    let file: FileConfig = toml::from_str(&text)
        .map_err(|e| anyhow::anyhow!("invalid config {}: {}", path.display(), e.message()))?;

    let holds_secrets = file.access_key_id.is_some() || file.secret_access_key.is_some();
    let mode = fs::metadata(path)
        .with_context(context)?
        .permissions()
        .mode();
    if holds_secrets && mode & 0o077 != 0 {
        bail!(
            "config {} holds credentials: permissions must be 0600, found {:o}",
            path.display(),
            mode & 0o777
        );
    }

    let part_size_mib = file.part_size_mib.unwrap_or(DEFAULT_PART_SIZE / MIB);
    if !(MIN_PART_SIZE_MIB..=MAX_PART_SIZE_MIB).contains(&part_size_mib) {
        bail!("part_size_mib must be between {MIN_PART_SIZE_MIB} and {MAX_PART_SIZE_MIB}");
    }
    let endpoint = match (file.endpoint, file.account_id) {
        (Some(endpoint), _) => endpoint,
        (None, Some(id)) => format!("https://{id}.r2.cloudflarestorage.com"),
        (None, None) => bail!("config needs account_id or endpoint"),
    };

    let mut config = Config {
        endpoint,
        bucket: file.bucket,
        recipients: file.recipients,
        state_dir: file.state_dir.unwrap_or_else(|| DEFAULT_STATE_DIR.into()),
        part_size: part_size_mib * MIB,
        access_key_id: file.access_key_id.unwrap_or_default(),
        secret_access_key: file.secret_access_key.unwrap_or_default(),
    };
    _apply_env(&mut config, |name| std::env::var(name).ok());
    Ok(config)
}

/// Overrides the credentials with the values returned by `lookup`.
fn _apply_env(config: &mut Config, lookup: impl Fn(&str) -> Option<String>) {
    if let Some(value) = lookup("R2_ACCESS_KEY_ID") {
        config.access_key_id = value;
    }
    if let Some(value) = lookup("R2_SECRET_ACCESS_KEY") {
        config.secret_access_key = value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// Writes a config file with the given mode and loads it.
    fn load_str(toml: &str, mode: u32) -> anyhow::Result<Config> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, toml).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        load(&path)
    }

    const BASE: &str = "account_id = \"abc\"\nbucket = \"b\"\n";

    #[test]
    fn account_id_builds_endpoint() {
        let cfg = load_str(BASE, 0o600).unwrap();
        assert_eq!(cfg.endpoint, "https://abc.r2.cloudflarestorage.com");
        assert_eq!(cfg.part_size, DEFAULT_PART_SIZE);
        assert_eq!(cfg.state_dir, std::path::PathBuf::from("/var/lib/r2backup"));
    }

    #[test]
    fn refuses_readable_secrets() {
        let toml = format!("{BASE}secret_access_key = \"s\"\n");
        let err = load_str(&toml, 0o644).unwrap_err();
        assert!(format!("{err:#}").contains("permissions"), "{err:#}");
        assert!(load_str(&toml, 0o600).is_ok());
        assert!(load_str(BASE, 0o644).is_ok());
    }

    #[test]
    fn rejects_part_size_out_of_range() {
        for size in ["4", "5121"] {
            assert!(load_str(&format!("{BASE}part_size_mib = {size}\n"), 0o600).is_err());
        }
    }

    #[test]
    fn rejects_unknown_key() {
        assert!(load_str(&format!("{BASE}buckett = \"x\"\n"), 0o600).is_err());
    }

    #[test]
    fn example_config_is_valid() {
        assert!(load_str(include_str!("../config.example.toml"), 0o600).is_ok());
    }

    #[test]
    fn environment_overrides_credentials() {
        let mut cfg = load_str(&format!("{BASE}access_key_id = \"file\"\n"), 0o600).unwrap();
        _apply_env(&mut cfg, |name| {
            (name == "R2_ACCESS_KEY_ID").then(|| "env".to_string())
        });
        assert_eq!(cfg.access_key_id, "env");
        assert_eq!(cfg.secret_access_key, "");
    }
}
