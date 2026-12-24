//! Configuration and credential loading.
//!
//! `ebo.toml` is the only source of settings; the command-line flags that
//! expose a value override it.

use std::io::Write;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const DEFAULT_AUTH_KEY: &str = "3C7VTIGz";

/// Config file loaded when `--config` is not given.
const DEFAULT_CONFIG_PATH: &str = "ebo.toml";

/// A misspelled or removed key is a parse error, not a setting that silently
/// does nothing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// 20-character TUTK UID. Required.
    pub uid: String,
    /// TUTK AV token/password. Required.
    pub token: String,
    /// AV account/identity. Required.
    pub identity: String,
    /// IOTC discovery/auth key: static string from the ROLA app.
    #[serde(default = "default_auth_key")]
    pub auth_key: String,
    /// Robot LAN address. Without it, every LAN neighbour is scanned instead.
    #[serde(default)]
    pub robot_ip: Option<Ipv4Addr>,
    /// Robot IOTC UDP port. The EBO picks a new one on every boot, so a pinned
    /// value goes stale; omitting it makes the client scan for the port.
    #[serde(default)]
    pub robot_port: Option<u16>,
    /// Enabot numeric user id, used only by `ebo discover`.
    #[serde(default)]
    pub user_id: Option<String>,
    /// Cloud JWT for the optional `0x9930` authorization message. Omitting it
    /// skips the message; firmware that requires it may then not start media.
    /// A malformed or expired token is a startup error.
    #[serde(default)]
    pub start_token: Option<String>,
    /// Joystick amplitude used by `ebo move` when `--speed` is omitted, in
    /// `0..=1`. Unrelated to the robot's stored `control-speed` level.
    #[serde(default = "default_speed")]
    pub speed: f32,
}

fn default_speed() -> f32 {
    1.0
}

fn default_auth_key() -> String {
    DEFAULT_AUTH_KEY.to_string()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            uid: String::new(),
            token: String::new(),
            identity: String::new(),
            auth_key: default_auth_key(),
            robot_ip: None,
            robot_port: None,
            user_id: None,
            start_token: None,
            speed: default_speed(),
        }
    }
}

/// Create or truncate a file that only its owner can read.
///
/// # Errors
/// Returns an error if the file cannot be opened or its mode cannot be set.
pub fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    // An existing file keeps its old mode, so set it explicitly.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

impl Config {
    /// Load and validate the configuration.
    ///
    /// # Errors
    /// Returns an error if the config file cannot be read or parsed, or if the
    /// resulting credentials are missing or invalid.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let cfg = Self::load_partial(path)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Load without requiring credentials, for `ebo discover`. Reads
    /// `--config`, else `ebo.toml`, else returns the defaults.
    ///
    /// # Errors
    /// Returns an error if the config file cannot be read or parsed.
    pub fn load_partial(path: Option<&Path>) -> Result<Self> {
        let default_path = PathBuf::from(DEFAULT_CONFIG_PATH);
        let Some(path) = path.or_else(|| default_path.exists().then_some(default_path.as_path()))
        else {
            return Ok(Self::default());
        };
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read config {}", path.display()))?;
        let mut cfg: Self =
            toml::from_str(&text).with_context(|| format!("parse config {}", path.display()))?;
        cfg.trim();
        Ok(cfg)
    }

    fn trim(&mut self) {
        for field in [
            &mut self.uid,
            &mut self.token,
            &mut self.identity,
            &mut self.auth_key,
        ] {
            let trimmed = field.trim();
            if trimmed.len() != field.len() {
                *field = trimmed.to_string();
            }
        }
        if self.auth_key.is_empty() {
            self.auth_key = default_auth_key();
        }
    }

    /// Check that the credentials are present and well-formed.
    ///
    /// # Errors
    /// Returns an error if a required credential is missing or has the wrong
    /// length.
    pub fn validate(&self) -> Result<()> {
        if self.uid.is_empty() || self.token.is_empty() || self.identity.is_empty() {
            bail!(
                "missing credentials: uid, token and identity must be set \
                 (run `ebo discover` or fill {DEFAULT_CONFIG_PATH})"
            );
        }
        if self.uid.chars().count() != 20 {
            bail!(
                "TUTK UID must be exactly 20 characters (got {})",
                self.uid.chars().count()
            );
        }
        if self.auth_key.chars().count() != 8 {
            bail!(
                "auth key must be exactly 8 characters (got {})",
                self.auth_key.chars().count()
            );
        }
        if !(0.0..=1.0).contains(&self.speed) {
            bail!("speed must be in 0..=1 (got {})", self.speed);
        }
        Ok(())
    }

    /// Build the optional `0x9930` payload from a configured JWT.
    ///
    /// Returns `Ok(None)` when no token is configured, which skips the message.
    ///
    /// # Errors
    /// Returns an error if a configured token is not a usable JWT -- malformed,
    /// missing its `u_id` claim, expired, or too long for the payload.
    pub fn start_token_payload(&self) -> Result<Option<Vec<u8>>> {
        self.start_token
            .as_deref()
            .map(crate::ebo::start_token::build_start_token)
            .transpose()
            .context("invalid `start_token`")
    }

    /// A redacted one-line description, for logs.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "uid={} token={} chars identity={} robot_ip={} robot_port={} start_token={}",
            mask(&self.uid),
            self.token.chars().count(),
            mask(&self.identity),
            self.robot_ip
                .map_or_else(|| "broadcast".to_string(), |ip| ip.to_string()),
            self.robot_port
                .map_or_else(|| "scan".to_string(), |p| p.to_string()),
            self.start_token.is_some()
        )
    }

    /// Write the configuration to `path` with owner-only permissions.
    ///
    /// # Errors
    /// Returns an error if `path` exists and `force` is false, or if the file
    /// cannot be written.
    pub fn save(&self, path: &Path, force: bool) -> Result<()> {
        if path.exists() && !force {
            bail!(
                "{} already exists; pass --force to overwrite it",
                path.display()
            );
        }
        let text = toml::to_string_pretty(self)?;
        create_private(path)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .with_context(|| format!("write {}", path.display()))?;
        Ok(())
    }
}

/// Show the first four and last two characters of a credential, or stars when it
/// is too short for that to hide anything. Counts characters, not bytes, so a
/// non-ASCII value cannot panic on a char boundary.
fn mask(s: &str) -> String {
    let len = s.chars().count();
    if len <= 8 {
        return "*".repeat(len);
    }
    let head: String = s.chars().take(4).collect();
    let tail: String = s.chars().skip(len - 2).collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    /// `speed` is the amplitude `ebo move` uses when `--speed` is omitted.
    #[test]
    fn speed_defaults_to_full_and_must_be_a_fraction() {
        assert!((Config::default().speed - 1.0).abs() < f32::EPSILON);
        let parsed: Config = toml::from_str(
            "uid = \"01234567890123456789\"\ntoken = \"t\"\nidentity = \"i\"\nspeed = 0.6\n",
        )
        .expect("parse");
        assert!((parsed.speed - 0.6).abs() < f32::EPSILON);
        assert!(parsed.validate().is_ok());

        let out_of_range = Config {
            speed: 1.5,
            ..parsed
        };
        assert!(out_of_range.validate().is_err());
    }

    use super::*;

    fn valid() -> Config {
        Config {
            uid: "A".repeat(20),
            token: "t".into(),
            identity: "i".into(),
            ..Config::default()
        }
    }

    #[test]
    fn default_auth_key_is_used_when_blank() {
        let mut cfg = valid();
        cfg.auth_key = "   ".into();
        cfg.trim();
        assert_eq!(cfg.auth_key, DEFAULT_AUTH_KEY);
        cfg.validate().unwrap();
    }

    #[test]
    fn surrounding_whitespace_is_trimmed() {
        let mut cfg = valid();
        cfg.uid = format!("  {}\n", "A".repeat(20));
        cfg.trim();
        assert_eq!(cfg.uid, "A".repeat(20));
        cfg.validate().unwrap();
    }

    #[test]
    fn missing_credentials_are_rejected() {
        let err = Config::default().validate().unwrap_err().to_string();
        assert!(err.contains("missing credentials"), "{err}");
    }

    #[test]
    fn wrong_uid_length_is_rejected() {
        let mut cfg = valid();
        cfg.uid = "short".into();
        assert!(cfg.validate().unwrap_err().to_string().contains("20"));
    }

    #[test]
    fn summary_redacts_credentials_and_survives_non_ascii() {
        let mut cfg = valid();
        cfg.identity = "héllo wörld identity".into();
        let s = cfg.summary();
        assert!(s.contains("uid=AAAA…AA"), "{s}");
        assert!(!s.contains("héllo wörld identity"), "{s}");
        assert!(s.contains("start_token=false"), "{s}");
        assert_eq!(mask("short"), "*****");
    }

    #[test]
    fn no_start_token_means_no_payload() {
        assert!(valid().start_token_payload().unwrap().is_none());
    }

    #[test]
    fn malformed_start_token_is_an_error_not_a_warning() {
        let mut cfg = valid();
        cfg.start_token = Some("not-a-jwt".into());
        let err = cfg.start_token_payload().unwrap_err().to_string();
        assert!(err.contains("start_token"), "{err}");
    }

    #[test]
    fn save_refuses_to_clobber_without_force() {
        let dir = std::env::temp_dir().join(format!("ebo-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ebo.toml");

        valid().save(&path, false).unwrap();
        let err = valid().save(&path, false).unwrap_err().to_string();
        assert!(err.contains("--force"), "{err}");
        valid().save(&path, true).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "credentials must stay owner-only");
        }
        let reloaded = Config::load(Some(&path)).unwrap();
        assert_eq!(reloaded.uid, valid().uid);
        assert_eq!(reloaded.auth_key, DEFAULT_AUTH_KEY);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
