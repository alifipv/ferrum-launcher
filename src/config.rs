//! Persistent launcher settings and saved accounts (`config.json`).

use crate::auth::Account;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Settings {
    pub game_dir: String,
    pub java_path: String,
    pub client_id: String,
    pub offline_name: String,
    pub accounts: Vec<Account>,
    pub last_account: Option<String>,
    pub memory_mb: Option<u32>,
    /// Path of Ferrum's managed copy of the offline skin PNG (empty = none).
    pub offline_skin_path: String,
    /// "wide" or "slim" arm model of the selected offline skin.
    pub offline_skin_model: String,
    pub google_client_id: String,
    pub google_client_secret: String,
    /// Google account email shown in the UI after signing in with Google.
    pub google_email: String,
    /// Google OAuth refresh token (plaintext, like the Microsoft one).
    pub google_refresh_token: String,
}

impl Settings {
    /// The account that should be used for the next launch.
    pub fn active_account(&self) -> Option<&Account> {
        if let Some(uuid) = &self.last_account {
            if let Some(acc) = self.accounts.iter().find(|a| &a.uuid == uuid) {
                return Some(acc);
            }
        }
        self.accounts.last()
    }

    /// Saves/updates an account and makes it the active one.
    pub fn set_active(&mut self, account: &Account) {
        self.accounts.retain(|a| a.uuid != account.uuid);
        self.accounts.push(account.clone());
        self.last_account = Some(account.uuid.clone());
    }

    pub fn sign_out(&mut self) {
        self.accounts.clear();
        self.last_account = None;
    }
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ferrum-launcher")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

/// Default `.minecraft` location for the current platform.
pub fn default_game_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(data) = dirs::data_dir() {
            return data.join(".minecraft");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = dirs::home_dir() {
            return home.join("Library/Application Support/minecraft");
        }
    }
    dirs::home_dir()
        .map(|h| h.join(".minecraft"))
        .unwrap_or_else(|| PathBuf::from(".minecraft"))
}

/// Reads `config.json`, returning defaults when it does not exist or is corrupt.
pub fn load() -> Settings {
    match std::fs::read_to_string(config_path()) {
        Ok(raw) => {
            let trimmed = raw.trim_start_matches('\u{feff}');
            serde_json::from_str(trimmed).unwrap_or_default()
        }
        Err(_) => Settings::default(),
    }
}

/// Defaults baked into release builds at compile time with
/// `FERRUM_MS_CLIENT_ID=... cargo build --release` (etc.), so players do not
/// have to enter their own OAuth credentials in Settings.
const fn baked(value: Option<&'static str>) -> &'static str {
    match value {
        Some(v) => v,
        None => "",
    }
}

pub const BAKED_MS_CLIENT_ID: &str = baked(option_env!("FERRUM_MS_CLIENT_ID"));
pub const BAKED_GOOGLE_CLIENT_ID: &str = baked(option_env!("FERRUM_GOOGLE_CLIENT_ID"));
pub const BAKED_GOOGLE_CLIENT_SECRET: &str = baked(option_env!("FERRUM_GOOGLE_CLIENT_SECRET"));

fn env_override(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn credential_default(env_name: &str, baked_value: &str) -> String {
    env_override(env_name).unwrap_or_else(|| baked_value.trim().to_string())
}

/// The OAuth credentials this build falls back to: (Microsoft ID, Google ID, Google secret).
fn credential_defaults() -> (String, String, String) {
    (
        credential_default("FERRUM_MS_CLIENT_ID", BAKED_MS_CLIENT_ID),
        credential_default("FERRUM_GOOGLE_CLIENT_ID", BAKED_GOOGLE_CLIENT_ID),
        credential_default("FERRUM_GOOGLE_CLIENT_SECRET", BAKED_GOOGLE_CLIENT_SECRET),
    )
}

/// Fills empty credential fields from the environment or the baked values.
pub fn fill_default_credentials(s: &mut Settings) {
    let (ms_id, google_id, google_secret) = credential_defaults();
    for (field, default) in [
        (&mut s.client_id, ms_id),
        (&mut s.google_client_id, google_id),
        (&mut s.google_client_secret, google_secret),
    ] {
        if field.trim().is_empty() {
            *field = default;
        }
    }
}

/// Clears a credential that is only the build's default, so that a newer build
/// with a different baked value is not overridden by an old `config.json`.
fn strip_default(field: &mut String, default: &str) {
    if field.trim() == default {
        field.clear();
    }
}

/// Loads settings and fills in sensible defaults. OAuth credentials come from
/// `config.json` first, then runtime environment variables, then the values
/// baked in at compile time (`FERRUM_MS_CLIENT_ID`, `FERRUM_GOOGLE_CLIENT_ID`,
/// `FERRUM_GOOGLE_CLIENT_SECRET`).
pub fn load_or_init() -> Settings {
    let mut s = load();
    if s.game_dir.trim().is_empty() {
        s.game_dir = default_game_dir().display().to_string();
    }
    if s.offline_name.trim().is_empty() {
        s.offline_name = "Player".to_string();
    }
    fill_default_credentials(&mut s);
    if s.offline_skin_model.trim().is_empty() {
        s.offline_skin_model = "wide".to_string();
    }
    if s.last_account.is_none() {
        s.last_account = s.accounts.last().map(|a| a.uuid.clone());
    }
    s
}

/// Writes settings atomically (temp file + rename).
pub fn save(settings: &Settings) -> anyhow::Result<()> {
    let dir = config_dir();
    std::fs::create_dir_all(&dir)?;
    let mut stored = settings.clone();
    let (ms_id, google_id, google_secret) = credential_defaults();
    strip_default(&mut stored.client_id, &ms_id);
    strip_default(&mut stored.google_client_id, &google_id);
    strip_default(&mut stored.google_client_secret, &google_secret);
    let raw = serde_json::to_string_pretty(&stored)?;
    let tmp = dir.join("config.json.tmp");
    let target = config_path();
    std::fs::write(&tmp, raw)?;
    if std::fs::rename(&tmp, &target).is_err() {
        let _ = std::fs::remove_file(&target);
        std::fs::rename(&tmp, &target)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_default_credentials_are_stripped() {
        let mut same = "baked".to_string();
        let mut own = "mine".to_string();
        strip_default(&mut same, "baked");
        strip_default(&mut own, "baked");
        assert_eq!(same, "");
        assert_eq!(own, "mine");
    }
}
