//! Google sign-in (OAuth 2.0 loopback redirect + PKCE S256) and Google Drive
//! profile backup.
//!
//! Signing in with Google does not authenticate a Mojang/Microsoft session — it
//! gives Ferrum a player identity backed by an offline profile whose username,
//! UUID, skin, and settings are synced in the user's private Google Drive
//! `appDataFolder`.

use crate::oauth::{pkce_s256, random_token, url_encode, LoopbackServer};
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const SCOPE: &str = "openid email profile https://www.googleapis.com/auth/drive.appdata";
const DRIVE_FILES: &str = "https://www.googleapis.com/drive/v3/files";
const DRIVE_UPLOAD: &str = "https://www.googleapis.com/upload/drive/v3/files";

/// File name of the profile backup inside Drive's hidden app folder.
pub const BACKUP_NAME: &str = "ferrum-profile.json";

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Profile backup payload
// ---------------------------------------------------------------------------

/// What Ferrum stores in Google Drive. Only the machine-independent parts of
/// the offline identity are included (never the game folder, Java path or
/// OAuth tokens).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProfileBackup {
    pub version: u32,
    pub offline_name: String,
    pub offline_uuid: String,
    /// Managed skin PNG, base64-encoded; empty when no skin is selected.
    pub skin_png_base64: String,
    /// "wide" or "slim".
    pub skin_model: String,
    pub memory_mb: Option<u32>,
    pub saved_at: u64,
}

impl ProfileBackup {
    pub const CURRENT_VERSION: u32 = 1;

    pub fn to_json(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec_pretty(self)?)
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).context("parsing the Google Drive profile backup")
    }
}

pub fn b64_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn b64_decode(text: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .context("decoding base64 data from the backup")
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn http() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(15))
        .user_agent(concat!("FerrumLauncher/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("building HTTP client")
}

fn parse_json(resp: reqwest::blocking::Response) -> Result<(reqwest::StatusCode, Value)> {
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok((status, value))
}

fn google_error(body: &Value) -> String {
    let code = body.get("error").and_then(Value::as_str).unwrap_or("unknown_error");
    match body.get("error_description").and_then(Value::as_str) {
        Some(desc) if !desc.is_empty() => format!("{code}: {desc}"),
        _ => code.to_string(),
    }
}

fn drive_error(status: reqwest::StatusCode, body: &Value, raw: &str) -> String {
    let msg = body
        .get("error")
        .and_then(|e| e.get("message").or(Some(e)))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                "unknown error".to_string()
            } else {
                trimmed.chars().take(240).collect()
            }
        });
    let reason = body
        .get("error")
        .and_then(|e| e.get("errors"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let with_reason = if reason.is_empty() {
        msg
    } else {
        format!("{msg} [{reason}]")
    };
    if status == reqwest::StatusCode::FORBIDDEN {
        format!(
            "{with_reason} — ensure the Google Drive API is enabled in your Google Cloud project and Drive app-data access was approved"
        )
    } else {
        with_reason
    }
}

/// Reads `(email, name)` claims out of an OpenID Connect ID token. The token came
/// straight from Google's token endpoint over TLS, so the signature does not
/// need to be verified for display purposes.
fn id_token_claims(id_token: &str) -> (Option<String>, Option<String>) {
    let Some(payload) = id_token.split('.').nth(1) else {
        return (None, None);
    };
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let Ok(raw) = engine.decode(payload) else {
        return (None, None);
    };
    let Ok(value) = serde_json::from_slice::<Value>(&raw) else {
        return (None, None);
    };
    let email = value.get("email").and_then(Value::as_str).map(str::to_string);
    let name = value.get("name").and_then(Value::as_str).map(str::to_string);
    (email, name)
}

/// Derives a valid 3..=16 character Minecraft offline username from a Google
/// display name or email address.
pub fn suggested_username(email: &str, display_name: &str) -> String {
    let candidate = if !display_name.trim().is_empty() {
        display_name.trim()
    } else {
        email.split('@').next().unwrap_or("").trim()
    };
    let mut cleaned: String = candidate
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    while cleaned.contains("__") {
        cleaned = cleaned.replace("__", "_");
    }
    let trimmed = cleaned.trim_matches('_').to_string();
    let mut final_name: String = trimmed.chars().take(16).collect();
    if final_name.chars().count() < 3 {
        final_name = "Player".to_string();
    }
    final_name
}

// ---------------------------------------------------------------------------
// Token endpoint
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleToken {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: u64,
    pub email: String,
    pub name: String,
}

fn token_from_response(
    status: reqwest::StatusCode,
    body: Value,
    require_refresh: bool,
) -> Result<GoogleToken> {
    if !status.is_success() {
        bail!("Google rejected the sign-in request ({})", google_error(&body));
    }
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("Google token response did not include an access token"))?;
    let refresh_token = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if require_refresh && refresh_token.is_none() {
        bail!(
            "Google did not return a refresh token. Remove Ferrum at https://myaccount.google.com/permissions and sign in again."
        );
    }
    let expires_in = body.get("expires_in").and_then(Value::as_u64).unwrap_or(3600);
    let (email, name) = body
        .get("id_token")
        .and_then(Value::as_str)
        .map(id_token_claims)
        .unwrap_or((None, None));
    Ok(GoogleToken {
        access_token,
        refresh_token,
        expires_in,
        email: email.unwrap_or_default(),
        name: name.unwrap_or_default(),
    })
}

/// Exchanges a stored refresh token for a new access token.
pub fn refresh_access_token(client_id: &str, client_secret: &str, refresh_token: &str) -> Result<GoogleToken> {
    let resp = http()?
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id.trim()),
            ("client_secret", client_secret.trim()),
            ("refresh_token", refresh_token),
        ])
        .send()
        .context("refreshing the Google session")?;
    let (status, body) = parse_json(resp)?;
    if !status.is_success() {
        let msg = google_error(&body);
        bail!("Google session is no longer valid ({msg}) — sign in with Google again");
    }
    token_from_response(status, body, false)
}

// ---------------------------------------------------------------------------
// Browser sign-in (loopback redirect + PKCE S256)
// ---------------------------------------------------------------------------

pub fn build_authorize_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
) -> String {
    format!(
        "{AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&access_type=offline&prompt={}",
        url_encode(client_id.trim()),
        url_encode(redirect_uri),
        url_encode(SCOPE),
        url_encode(state),
        url_encode(challenge),
        url_encode("select_account consent"),
    )
}

/// Runs the browser sign-in: opens Google's account chooser and consent page,
/// waits for the redirect to `http://127.0.0.1:<port>` and exchanges the code.
/// `on_url` receives the consent URL so it can be logged/shown as a fallback.
pub fn sign_in(
    client_id: &str,
    client_secret: &str,
    cancel: &AtomicBool,
    on_url: &dyn Fn(&str),
) -> Result<GoogleToken> {
    let client_id = client_id.trim();
    let client_secret = client_secret.trim();
    if client_id.is_empty() || client_secret.is_empty() {
        bail!("Google sign-in needs an OAuth client ID and client secret");
    }
    let server = LoopbackServer::bind(false)?;
    let redirect = format!("http://127.0.0.1:{}", server.port);
    let verifier = random_token(64)?;
    let challenge = pkce_s256(&verifier);
    let state = random_token(24)?;
    let auth_url = build_authorize_url(client_id, &redirect, &state, &challenge);

    on_url(&auth_url);
    let _ = open::that(&auth_url);

    let code = match server.wait_for_code(&state, "Google", cancel, Duration::from_secs(300)) {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("{e:#}");
            if msg.contains("access_denied") {
                bail!(
                    "{msg} — if Google showed Error 403: access_denied, add your email under Google Cloud Console -> OAuth consent screen -> Test users (or publish the app)."
                );
            }
            return Err(e);
        }
    };

    let resp = http()?
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("redirect_uri", redirect.as_str()),
            ("code_verifier", verifier.as_str()),
        ])
        .send()
        .context("exchanging the Google authorization code")?;
    let (status, body) = parse_json(resp)?;
    token_from_response(status, body, true)
}

// ---------------------------------------------------------------------------
// Google Drive app data folder
// ---------------------------------------------------------------------------

fn parse_drive_response(resp: reqwest::blocking::Response) -> (reqwest::StatusCode, Value, String) {
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, value, text)
}

fn drive_find_id(
    client: &reqwest::blocking::Client,
    access_token: &str,
    name: &str,
) -> Result<Option<String>> {
    let query = format!("name = '{name}' and trashed = false");
    let resp = client
        .get(DRIVE_FILES)
        .bearer_auth(access_token)
        .query(&[
            ("spaces", "appDataFolder"),
            ("q", query.as_str()),
            ("fields", "files(id,name)"),
        ])
        .send()
        .context("listing Google Drive app data")?;
    let (status, body, raw) = parse_drive_response(resp);
    if !status.is_success() {
        bail!(
            "Google Drive request failed (HTTP {}): {}",
            status.as_u16(),
            drive_error(status, &body, &raw)
        );
    }
    Ok(body
        .get("files")
        .and_then(Value::as_array)
        .and_then(|files| files.first())
        .and_then(|f| f.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string))
}

fn drive_upload_media(
    client: &reqwest::blocking::Client,
    access_token: &str,
    file_id: &str,
    payload: &[u8],
) -> Result<()> {
    let resp = client
        .patch(format!("{DRIVE_UPLOAD}/{file_id}"))
        .query(&[("uploadType", "media")])
        .bearer_auth(access_token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(payload.to_vec())
        .send()
        .context("uploading the profile backup to Google Drive")?;
    let (status, body, raw) = parse_drive_response(resp);
    if !status.is_success() {
        bail!(
            "Google Drive upload failed (HTTP {}): {}",
            status.as_u16(),
            drive_error(status, &body, &raw)
        );
    }
    Ok(())
}

/// Creates or replaces `ferrum-profile.json` in the Drive app data folder.
pub fn backup_profile(client_id: &str, client_secret: &str, refresh_token: &str, payload: &[u8]) -> Result<()> {
    let token = refresh_access_token(client_id, client_secret, refresh_token)?;
    let client = http()?;
    let existing = drive_find_id(&client, &token.access_token, BACKUP_NAME)?;
    let file_id = match existing {
        Some(id) => id,
        None => {
            let resp = client
                .post(DRIVE_FILES)
                .bearer_auth(&token.access_token)
                .json(&json!({ "name": BACKUP_NAME, "parents": ["appDataFolder"] }))
                .send()
                .context("creating the profile backup in Google Drive")?;
            let (status, body, raw) = parse_drive_response(resp);
            if !status.is_success() {
                bail!(
                    "Google Drive request failed (HTTP {}): {}",
                    status.as_u16(),
                    drive_error(status, &body, &raw)
                );
            }
            body.get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| anyhow!("Google Drive did not return a file id for the new backup"))?
        }
    };
    drive_upload_media(&client, &token.access_token, &file_id, payload)
}

/// Downloads `ferrum-profile.json` from the Drive app data folder, if present.
pub fn restore_profile(client_id: &str, client_secret: &str, refresh_token: &str) -> Result<Option<Vec<u8>>> {
    let token = refresh_access_token(client_id, client_secret, refresh_token)?;
    let client = http()?;
    let Some(file_id) = drive_find_id(&client, &token.access_token, BACKUP_NAME)? else {
        return Ok(None);
    };
    let resp = client
        .get(format!("{DRIVE_FILES}/{file_id}"))
        .query(&[("alt", "media")])
        .bearer_auth(&token.access_token)
        .send()
        .context("downloading the profile backup from Google Drive")?;
    let status = resp.status();
    if !status.is_success() {
        let (status, body, raw) = parse_drive_response(resp);
        bail!(
            "Google Drive download failed (HTTP {}): {}",
            status.as_u16(),
            drive_error(status, &body, &raw)
        );
    }
    Ok(Some(resp.bytes().context("reading the profile backup")?.to_vec()))
}

/// True when a profile backup exists in the Drive app data folder.
pub fn has_backup(client_id: &str, client_secret: &str, refresh_token: &str) -> Result<bool> {
    let token = refresh_access_token(client_id, client_secret, refresh_token)?;
    let client = http()?;
    Ok(drive_find_id(&client, &token.access_token, BACKUP_NAME)?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt_with_payload(payload: &Value) -> String {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!(
            "{}.{}.sig",
            engine.encode(b"{\"alg\":\"RS256\"}"),
            engine.encode(serde_json::to_vec(payload).unwrap())
        )
    }

    #[test]
    fn id_token_claims_are_extracted() {
        let jwt = jwt_with_payload(&json!({
            "email": "someone@example.com",
            "name": "Someone Cool",
            "email_verified": true
        }));
        assert_eq!(
            id_token_claims(&jwt),
            (Some("someone@example.com".into()), Some("Someone Cool".into()))
        );
        assert_eq!(id_token_claims("garbage"), (None, None));
        assert_eq!(
            id_token_claims(&jwt_with_payload(&json!({"sub": "1"}))),
            (None, None)
        );
    }

    #[test]
    fn authorize_url_requests_account_chooser_and_s256_pkce() {
        let url = build_authorize_url("gid", "http://127.0.0.1:4444", "st", "ch");
        assert!(url.starts_with(AUTH_URL));
        assert!(url.contains("prompt=select_account%20consent"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("access_type=offline"));
    }

    #[test]
    fn suggested_username_sanitizes_and_bounds() {
        assert_eq!(suggested_username("a@b.c", "Alex Smith!"), "Alex_Smith");
        assert_eq!(suggested_username("very_long_email_user@gmail.com", ""), "very_long_email_");
        assert_eq!(suggested_username("x@y.z", "!!"), "Player");
    }

    #[test]
    fn token_responses_are_parsed_and_errors_reported() {
        let ok = token_from_response(
            reqwest::StatusCode::OK,
            json!({
                "access_token": "AT",
                "refresh_token": "RT",
                "expires_in": 3599,
                "id_token": jwt_with_payload(&json!({"email": "a@b.c", "name": "Alice"}))
            }),
            true,
        )
        .unwrap();
        assert_eq!(ok.access_token, "AT");
        assert_eq!(ok.refresh_token.as_deref(), Some("RT"));
        assert_eq!(ok.expires_in, 3599);
        assert_eq!(ok.email, "a@b.c");
        assert_eq!(ok.name, "Alice");

        // A refresh response has no refresh_token/id_token and is fine.
        let refreshed = token_from_response(
            reqwest::StatusCode::OK,
            json!({"access_token": "AT2", "expires_in": 3600}),
            false,
        )
        .unwrap();
        assert_eq!(refreshed.refresh_token, None);
        assert_eq!(refreshed.email, "");

        // First sign-in requires a refresh token.
        let missing = token_from_response(reqwest::StatusCode::OK, json!({"access_token": "AT"}), true);
        assert!(missing.unwrap_err().to_string().contains("refresh token"));

        // Error responses surface Google's code and description.
        let err = token_from_response(
            reqwest::StatusCode::BAD_REQUEST,
            json!({"error": "invalid_grant", "error_description": "Bad Request"}),
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("invalid_grant") && err.contains("Bad Request"), "{err}");
    }

    #[test]
    fn drive_403_adds_actionable_hint() {
        let msg = drive_error(
            reqwest::StatusCode::FORBIDDEN,
            &json!({"error": {"message": "Google Drive API has not been used", "errors": [{"reason": "accessNotConfigured"}]}}),
            "",
        );
        assert!(msg.contains("accessNotConfigured"));
        assert!(msg.contains("Google Drive API is enabled"));
    }

    #[test]
    fn profile_backup_roundtrips_as_json() {
        let backup = ProfileBackup {
            version: ProfileBackup::CURRENT_VERSION,
            offline_name: "v4uxx_".into(),
            offline_uuid: "069e686ccf143b96ada21f9bc3277d8e".into(),
            skin_png_base64: b64_encode(&[1, 2, 3, 4, 250]),
            skin_model: "slim".into(),
            memory_mb: Some(4096),
            saved_at: 1_800_000_000,
        };
        let bytes = backup.to_json().unwrap();
        assert_eq!(ProfileBackup::from_json(&bytes).unwrap(), backup);
        // Unknown/missing fields are tolerated.
        let minimal = ProfileBackup::from_json(br#"{"offline_name":"X"}"#).unwrap();
        assert_eq!(minimal.offline_name, "X");
        assert_eq!(minimal.skin_model, "");
        assert!(ProfileBackup::from_json(b"not json").is_err());
    }

    #[test]
    fn base64_helpers_roundtrip() {
        let data: Vec<u8> = (0u8..=255).collect();
        let text = b64_encode(&data);
        assert_eq!(b64_decode(&text).unwrap(), data);
        assert!(b64_decode("!!! not base64 !!!").is_err());
    }
}
