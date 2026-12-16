use std::{
    fmt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};

use crate::{Result, YtdlmError};

#[derive(Clone)]
pub struct AuthTokens {
    access_token: SecretString,
    refresh_token: Option<SecretString>,
    expires_at_unix_ms: Option<u64>,
}

impl AuthTokens {
    #[must_use]
    pub fn new(
        access_token: SecretString,
        refresh_token: Option<SecretString>,
        expires_at_unix_ms: Option<u64>,
    ) -> Self {
        Self {
            access_token,
            refresh_token,
            expires_at_unix_ms,
        }
    }

    pub fn access_token(&self) -> &SecretString {
        &self.access_token
    }

    pub fn refresh_token(&self) -> Option<&SecretString> {
        self.refresh_token.as_ref()
    }

    pub const fn expires_at_unix_ms(&self) -> Option<u64> {
        self.expires_at_unix_ms
    }
}

impl fmt::Debug for AuthTokens {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthTokens")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_at_unix_ms", &self.expires_at_unix_ms)
            .finish()
    }
}

#[derive(Clone)]
pub struct AuthStore {
    path: PathBuf,
    protect_parent_directory: bool,
}

impl AuthStore {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            protect_parent_directory: false,
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn load(&self) -> Result<Option<AuthTokens>> {
        let path = self.path.clone();
        let contents = tokio::task::spawn_blocking(move || {
            if path.exists() {
                set_private_permissions(&path, false)?;
            }
            match std::fs::read(path) {
                Ok(contents) => Ok(Some(contents)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        })
        .await
        .map_err(|error| {
            YtdlmError::Authentication(format!("auth file worker failed: {error}"))
        })??;
        let Some(contents) = contents else {
            return Ok(None);
        };
        let stored: StoredAuth = serde_json::from_slice(&contents)
            .map_err(|_| YtdlmError::Authentication("stored auth file is invalid".into()))?;
        if stored.access_token.is_empty() {
            return Err(YtdlmError::Authentication(
                "stored auth file has no access token".into(),
            ));
        }
        Ok(Some(AuthTokens::new(
            SecretString::new(stored.access_token.into_boxed_str()),
            stored
                .refresh_token
                .filter(|token| !token.is_empty())
                .map(|token| SecretString::new(token.into_boxed_str())),
            stored.expires_at_unix_ms,
        )))
    }

    pub async fn save(&self, tokens: &AuthTokens) -> Result<()> {
        let path = self.path.clone();
        let protect_parent_directory = self.protect_parent_directory;
        let stored = StoredAuth {
            access_token: tokens.access_token.expose_secret().to_owned(),
            refresh_token: tokens
                .refresh_token
                .as_ref()
                .map(|token| token.expose_secret().to_owned()),
            expires_at_unix_ms: tokens.expires_at_unix_ms,
        };
        let contents = serde_json::to_vec_pretty(&stored)?;
        tokio::task::spawn_blocking(move || {
            save_atomically(&path, &contents, protect_parent_directory)
        })
            .await
            .map_err(|error| {
                YtdlmError::Authentication(format!("auth file worker failed: {error}"))
            })??;
        Ok(())
    }

    pub async fn clear(&self) -> Result<()> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        })
        .await
        .map_err(|error| {
            YtdlmError::Authentication(format!("auth file worker failed: {error}"))
        })??;
        Ok(())
    }
}

impl Default for AuthStore {
    fn default() -> Self {
        let config_dir = std::env::var_os("YTDLM_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                directories::BaseDirs::new()
                    .map(|directories| directories.home_dir().join(".ytdlm"))
            })
            .unwrap_or_else(|| PathBuf::from(".ytdlm"));
        Self {
            path: config_dir.join("auth.json"),
            protect_parent_directory: true,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct StoredAuth {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default, rename = "expires_at", alias = "expires_at_unix_ms")]
    expires_at_unix_ms: Option<u64>,
}

fn save_atomically(
    path: &Path,
    contents: &[u8],
    protect_parent_directory: bool,
) -> std::io::Result<()> {
    use std::io::Write;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    if protect_parent_directory {
        set_private_permissions(parent, true)?;
    }
    let mut temp = tempfile::Builder::new()
        .prefix(".auth-")
        .tempfile_in(parent)?;
    temp.write_all(contents)?;
    temp.as_file().sync_all()?;
    set_private_permissions(temp.path(), false)?;
    temp.persist(path).map(|_| ()).map_err(|error| error.error)
}

#[cfg(unix)]
fn set_private_permissions(path: &Path, directory: bool) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(if directory { 0o700 } else { 0o600 }),
    )
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path, _directory: bool) -> std::io::Result<()> {
    Ok(())
}

#[must_use]
pub fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(u128::from(u64::MAX)) as u64
        })
}
