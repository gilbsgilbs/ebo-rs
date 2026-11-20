//! Configuration and credential loading.
//!
//! The client needs three pieces of robot-specific data: the 20-character
//! TUTK UID, the token, and the account/identity used for the AV channel. The
//! auth key defaults to a static string from the ROLA app. No license key is
//! required.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const DEFAULT_AUTH_KEY: &str = "3C7VTIGz";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// 20-character TUTK UID. Required: without it the robot cannot be
    /// discovered or addressed.
    pub uid: String,
    /// TUTK AV token/password. Required: AV login and therefore media,
    /// status, and control fail without it.
    pub token: String,
    /// AV account/identity. Required: AV login fails without it.
    pub identity: String,
    /// IOTC discovery/auth key: static string from the ROLA app. Defaults to
    /// the built-in value. A wrong value prevents discovery/session setup.
    #[serde(default = "default_auth_key")]
    pub auth_key: String,
    /// DTLS PSK identity prefix. Defaults to `AUTHTKN_`; some newer TUTK
    /// peer-DTLS modes use `AUTHTKN2`.
    #[serde(default)]
    pub psk_identity_prefix: Option<String>,
    /// Robot LAN address. Required for the high-port scan; without it, only
    /// the classic discovery ports and a subnet sweep are tried.
    #[serde(default)]
    pub robot_ip: Option<Ipv4Addr>,
    /// Robot IOTC UDP port. Optional: when omitted, the client scans the
    /// robot's high UDP ports; setting the wrong port prevents connection.
    #[serde(default)]
    pub robot_port: Option<u16>,
    /// Enabot numeric user id. Needed for `discover` and for a JWT whose
    /// `u_id` claim must be supplied separately.
    #[serde(default)]
    pub user_id: Option<String>,
    /// Optional cloud user-auth JWT for the 0x9930 message. Without a blob or
    /// JWT, the message is skipped. On firmware that requires it, video/audio
    /// may not start; discovery, status, and control are unaffected.
    #[serde(default)]
    pub start_token: Option<String>,
    /// Optional ready-made 1016-byte 0x9930 payload. Takes precedence over
    /// `start_token`; without either the 0x9930 message is skipped. Feature
    /// impact is the same as `start_token`.
    #[serde(default)]
    pub start_token_blob: Option<PathBuf>,
}

fn default_auth_key() -> String {
    DEFAULT_AUTH_KEY.to_string()
}

impl Config {
    /// Load configuration from a TOML file plus environment overrides.
    ///
    /// Precedence: explicit CLI values > environment variables > TOML > an
    /// `.env` file > defaults.
    ///
    /// # Errors
    /// Returns an error if a config or environment file cannot be read or
    /// parsed, or if the resulting credentials are missing or invalid.
    pub fn load(config_path: Option<&Path>, env_file: Option<&Path>) -> Result<Self> {
        let mut cfg = Self::load_partial(config_path, env_file)?;
        cfg.normalize()?;
        Ok(cfg)
    }

    /// Load files and environment without requiring credentials. Useful for
    /// discovery, which obtains the credentials itself.
    ///
    /// # Errors
    /// Returns an error if a config file cannot be read or parsed.
    pub fn load_partial(config_path: Option<&Path>, env_file: Option<&Path>) -> Result<Self> {
        let default_config = PathBuf::from("ebo.toml");
        let config_path =
            config_path.or_else(|| default_config.exists().then_some(default_config.as_path()));
        let mut cfg = if let Some(path) = config_path {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("read config {}", path.display()))?;
            toml::from_str(&text).with_context(|| format!("parse config {}", path.display()))?
        } else {
            Config {
                uid: String::new(),
                token: String::new(),
                identity: String::new(),
                auth_key: DEFAULT_AUTH_KEY.to_string(),
                psk_identity_prefix: None,
                robot_ip: None,
                robot_port: None,
                user_id: None,
                start_token: None,
                start_token_blob: None,
            }
        };

        // An optional .env-style file. Unrecognized keys are ignored.
        let env_path = env_file.map(std::path::Path::to_path_buf).or_else(|| {
            let p = PathBuf::from(".env");
            p.exists().then_some(p)
        });
        if let Some(path) = env_path {
            if let Ok(iter) = dotenvy::from_path_iter(&path) {
                let env: Vec<(String, String)> = iter.filter_map(Result::ok).collect();
                apply_env(&mut cfg, &env);
            }
        }

        // Process environment wins over files.
        let env: Vec<(String, String)> = std::env::vars().collect();
        apply_env(&mut cfg, &env);
        Ok(cfg)
    }

    /// Validate the loaded values.
    ///
    /// # Errors
    /// Returns an error if required credentials are missing or have invalid
    /// lengths.
    pub fn normalize(&mut self) -> Result<()> {
        self.uid = self.uid.trim().to_string();
        self.token = self.token.trim().to_string();
        self.identity = self.identity.trim().to_string();
        self.auth_key = self.auth_key.trim().to_string();
        if self.auth_key.is_empty() {
            self.auth_key = DEFAULT_AUTH_KEY.to_string();
        }
        if self.uid.is_empty() || self.token.is_empty() || self.identity.is_empty() {
            bail!(
                "missing credentials: uid, token and identity must be set \
                 (run `ebo discover` or fill ebo.toml)"
            );
        }
        if self.uid.len() != 20 {
            bail!(
                "TUTK UID must be exactly 20 characters (got {})",
                self.uid.len()
            );
        }
        if self.auth_key.len() != 8 {
            bail!(
                "auth key must be exactly 8 characters (got {})",
                self.auth_key.len()
            );
        }
        Ok(())
    }

    /// Load or build the optional `0x9930` payload.
    ///
    /// A configured blob that cannot be read or has the wrong size, or a
    /// malformed JWT, is logged and treated as absent. The rest of the client
    /// (discovery, status, control) continues to work; only firmware that
    /// requires `0x9930` may lose video/audio.
    #[must_use]
    pub fn start_token_payload(&self) -> Option<Vec<u8>> {
        if let Some(path) = &self.start_token_blob {
            match std::fs::read(path) {
                Ok(blob) if blob.len() == 1016 => return Some(blob),
                Ok(blob) => {
                    tracing::warn!(
                        path = %path.display(),
                        len = blob.len(),
                        "0x9930 blob must be 1016 bytes; ignoring it"
                    );
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "cannot read 0x9930 blob; ignoring it");
                }
            }
        }
        if let Some(jwt) = &self.start_token {
            return match crate::ebo::start_token::build_start_token(jwt, self.user_id.as_deref()) {
                Ok(blob) => Some(blob),
                Err(error) => {
                    tracing::warn!(%error, "invalid 0x9930 JWT; ignoring it");
                    None
                }
            };
        }
        None
    }

    #[must_use]
    pub fn summary(&self) -> String {
        let ip = self
            .robot_ip
            .map_or_else(|| "broadcast".to_string(), |ip| ip.to_string());
        format!(
            "uid={}…{} token={} chars identity={} robot_ip={} robot_port={} start_token={}",
            self.uid.get(..4).unwrap_or(""),
            self.uid
                .get(self.uid.len().saturating_sub(2)..)
                .unwrap_or(""),
            self.token.len(),
            mask(&self.identity),
            ip,
            self.robot_port
                .map_or_else(|| "scan".to_string(), |p| p.to_string()),
            self.start_token.is_some()
        )
    }

    /// # Errors
    /// Returns an error if the file cannot be written or its permissions
    /// cannot be set.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        std::fs::write(path, text).with_context(|| format!("write {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path)?.permissions();
            perms.set_mode(0o600);
            std::fs::set_permissions(path, perms)?;
        }
        Ok(())
    }
}

fn mask(s: &str) -> String {
    if s.len() <= 8 {
        "*".repeat(s.len())
    } else {
        format!("{}…{}", &s[..4], &s[s.len() - 2..])
    }
}

fn apply_env(cfg: &mut Config, env: &[(String, String)]) {
    for (k, v) in env {
        match k.as_str() {
            "EBO_UID" => cfg.uid.clone_from(v),
            "EBO_TOKEN" => cfg.token.clone_from(v),
            "EBO_IDENTITY" => cfg.identity.clone_from(v),
            "EBO_AUTHKEY" | "EBO_AUTH_KEY" => cfg.auth_key.clone_from(v),
            "EBO_ROBOT_IP" => {
                if let Ok(ip) = v.parse::<Ipv4Addr>() {
                    cfg.robot_ip = Some(ip);
                }
            }
            "EBO_ROBOT_PORT" => {
                if let Ok(port) = v.parse::<u16>() {
                    cfg.robot_port = Some(port);
                }
            }
            "EBO_USER_ID" => cfg.user_id = Some(v.clone()),
            "EBO_START_TOKEN" => cfg.start_token = Some(v.clone()),
            "EBO_START_TOKEN_BLOB" => cfg.start_token_blob = Some(PathBuf::from(v)),
            "EBO_PSK_IDENTITY_PREFIX" => cfg.psk_identity_prefix = Some(v.clone()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let mut cfg = Config {
            uid: "A".repeat(20),
            token: "t".into(),
            identity: "i".into(),
            auth_key: String::new(),
            psk_identity_prefix: None,
            robot_ip: None,
            robot_port: None,
            user_id: None,
            start_token: None,
            start_token_blob: None,
        };
        cfg.normalize().unwrap();
        assert_eq!(cfg.auth_key, DEFAULT_AUTH_KEY);
    }
}
