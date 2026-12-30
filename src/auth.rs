//! Accounts: offline profiles, Google-backed offline profiles, and the
//! Microsoft -> Xbox Live -> XSTS -> Minecraft-services chain using direct
//! browser loopback OAuth + PKCE with account selection.

use crate::oauth::{pkce_s256, random_token, url_encode, LoopbackServer};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const AUTH_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize";
const TOKEN_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/token";
const SCOPE: &str = "XboxLive.signin offline_access";

// ---------------------------------------------------------------------------
// Account model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountKind {
    Offline,
    Google,
    Microsoft,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Account {
    pub kind: AccountKind,
    /// In-game name shown to servers.
    pub name: String,
    /// Player UUID without dashes.
    pub uuid: String,
    /// Minecraft session token (for offline/Google accounts: a placeholder).
    pub access_token: String,
    /// `legacy` for offline/Google accounts, `msa` for Microsoft accounts.
    pub user_type: String,
    pub xuid: String,
    /// Azure application client id used for this account's login.
    #[serde(default)]
    pub client_id: String,
    /// Associated email (for Google-backed offline profiles).
    #[serde(default)]
    pub email: String,
    /// Microsoft refresh token (Microsoft accounts only).
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Unix time at which the Minecraft access token stops being valid.
    #[serde(default)]
    pub expires_at: Option<u64>,
}

impl Account {
    pub fn is_microsoft(&self) -> bool {
        self.kind == AccountKind::Microsoft
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Offline-mode UUID, matching Java's `UUID.nameUUIDFromBytes("OfflinePlayer:" + name)`.
pub fn offline_uuid(name: &str) -> String {
    let digest = md5::compute(format!("OfflinePlayer:{name}").as_bytes());
    let mut bytes = digest.0;
    bytes[6] = (bytes[6] & 0x0f) | 0x30; // version 3
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    hex::encode(bytes)
}

fn validate_offline_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        bail!("enter an offline username first");
    }
    if name.chars().count() > 16 {
        bail!("offline usernames can be at most 16 characters");
    }
    if name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("offline usernames cannot contain spaces or control characters");
    }
    Ok(name.to_string())
}

pub fn offline_account(name: &str) -> Result<Account> {
    let name = validate_offline_name(name)?;
    let uuid = offline_uuid(&name);
    Ok(Account {
        kind: AccountKind::Offline,
        name,
        uuid,
        access_token: "0".into(),
        user_type: "legacy".into(),
        xuid: String::new(),
        client_id: String::new(),
        email: String::new(),
        refresh_token: None,
        expires_at: None,
    })
}

pub fn google_account(name: &str, email: &str) -> Result<Account> {
    let name = validate_offline_name(name)?;
    let uuid = offline_uuid(&name);
    Ok(Account {
        kind: AccountKind::Google,
        name,
        uuid,
        access_token: "0".into(),
        user_type: "legacy".into(),
        xuid: String::new(),
        client_id: String::new(),
        email: email.trim().to_string(),
        refresh_token: None,
        expires_at: None,
    })
}

// ---------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------

fn http() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(15))
        .user_agent(concat!("FerrumLauncher/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("building HTTP client")
}

fn oauth_error(body: &Value) -> String {
    let code = body.get("error").and_then(Value::as_str).unwrap_or("unknown_error");
    match body.get("error_description").and_then(Value::as_str) {
        Some(desc) if !desc.is_empty() => format!("{code}: {desc}"),
        _ => code.to_string(),
    }
}

fn parse_json(resp: reqwest::blocking::Response) -> Result<(reqwest::StatusCode, Value)> {
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok((status, value))
}

fn parse_json_or_raw(resp: reqwest::blocking::Response) -> (reqwest::StatusCode, Value, String) {
    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, value, text)
}

fn api_error_detail(body: &Value, raw: &str) -> String {
    let from_json = body
        .get("errorMessage")
        .or_else(|| body.get("error_description"))
        .or_else(|| body.get("message"))
        .or_else(|| body.get("Message"))
        .or_else(|| body.get("error"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    // Show the complete HTTP error body so rejected Xbox/Minecraft requests are
    // not hidden behind a truncated or missing summary.
    let trimmed = raw.trim();
    match (from_json, trimmed.is_empty()) {
        (Some(msg), true) => msg,
        (Some(msg), false) if !trimmed.contains(&msg) => format!("{msg} — {trimmed}"),
        (_, false) => trimmed.to_string(),
        (None, true) => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Microsoft browser sign-in (loopback + PKCE S256)
// ---------------------------------------------------------------------------

pub fn build_authorize_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
) -> String {
    format!(
        "{AUTH_URL}?client_id={}&response_type=code&redirect_uri={}&response_mode=query&scope={}&state={}&code_challenge={}&code_challenge_method=S256&prompt=select_account",
        url_encode(client_id.trim()),
        url_encode(redirect_uri),
        url_encode(SCOPE),
        url_encode(state),
        url_encode(challenge),
    )
}

/// Opens Microsoft's account chooser directly in the browser, waits on a local
/// loopback redirect (`http://localhost:<port>`), and exchanges the code via PKCE.
pub fn sign_in_browser(
    client_id: &str,
    cancel: &AtomicBool,
    on_url: &dyn Fn(&str),
) -> Result<MsToken> {
    let client_id = client_id.trim();
    if client_id.is_empty() {
        bail!("no Azure client ID configured");
    }
    let server = LoopbackServer::bind(true)?;
    let redirect = format!("http://localhost:{}", server.port);
    let verifier = random_token(64)?;
    let challenge = pkce_s256(&verifier);
    let state = random_token(24)?;
    let auth_url = build_authorize_url(client_id, &redirect, &state, &challenge);

    on_url(&auth_url);
    let _ = open::that(&auth_url);

    let code = match server.wait_for_code(&state, "Microsoft", cancel, Duration::from_secs(300)) {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("{e:#}");
            // Redirect URI mistakes are shown on Microsoft's page and never
            // reach the app, so all we see here is a timeout.
            if msg.contains("timed out") {
                bail!(
                    "{msg}. If the Microsoft page showed an error, add http://localhost under Authentication -> Mobile and desktop applications in your Azure app registration."
                );
            }
            return Err(e);
        }
    };

    let resp = http()?
        .post(TOKEN_URL)
        .form(&[
            ("client_id", client_id),
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", redirect.as_str()),
            ("code_verifier", verifier.as_str()),
            ("scope", SCOPE),
        ])
        .send()
        .context("exchanging the Microsoft authorization code")?;
    let (status, body) = parse_json(resp)?;
    ms_token_from_response(status, body)
}

#[derive(Debug, Clone)]
pub struct MsToken {
    pub access_token: String,
    pub refresh_token: Option<String>,
}

fn ms_token_from_response(status: reqwest::StatusCode, body: Value) -> Result<MsToken> {
    if !status.is_success() {
        bail!("Microsoft sign-in failed ({}): {}", status.as_u16(), oauth_error(&body));
    }
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Microsoft token response did not contain an access token"))?
        .to_string();
    Ok(MsToken {
        access_token,
        refresh_token: body
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// Exchanges a stored refresh token for fresh Microsoft tokens.
pub fn refresh_ms_token(client_id: &str, refresh_token: &str) -> Result<MsToken> {
    let resp = http()?
        .post(TOKEN_URL)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
            ("scope", SCOPE),
        ])
        .send()
        .context("refreshing Microsoft session")?;
    let (status, body) = parse_json(resp)?;
    ms_token_from_response(status, body)
}

// ---------------------------------------------------------------------------
// Xbox Live -> XSTS -> Minecraft services
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct XboxTokenResponse {
    #[serde(rename = "Token")]
    token: String,
    #[serde(rename = "DisplayClaims")]
    display_claims: XboxDisplayClaims,
}

#[derive(Debug, Deserialize)]
struct XboxDisplayClaims {
    #[serde(default)]
    xui: Vec<XboxXui>,
}

#[derive(Debug, Deserialize)]
struct XboxXui {
    uhs: String,
}

fn xsts_error_message(xerr: i64) -> &'static str {
    match xerr {
        2148916233 => "this Microsoft account has no Xbox profile. Sign in at xbox.com once to create one, then try again.",
        2148916235 => "Xbox Live is not available in this account's country or region.",
        2148916236 | 2148916237 => "this account needs adult verification (South Korea).",
        2148916238 => "this is a child account; an adult must add it to a Microsoft family group before it can play online.",
        _ => "Xbox Live authorization was refused for this account.",
    }
}

fn xbox_authenticate(ms_access_token: &str) -> Result<(String, String)> {
    let client = http()?;

    // 1. Xbox Live user token (RPS).
    let resp = client
        .post("https://user.auth.xboxlive.com/user/authenticate")
        .header(reqwest::header::ACCEPT, "application/json")
        .header("x-xbl-contract-version", "1")
        .json(&json!({
            "Properties": {
                "AuthMethod": "RPS",
                "SiteName": "user.auth.xboxlive.com",
                "RpsTicket": format!("d={ms_access_token}")
            },
            "RelyingParty": "http://auth.xboxlive.com",
            "TokenType": "JWT"
        }))
        .send()
        .context("contacting Xbox Live")?;
    let (status, body, raw) = parse_json_or_raw(resp);
    if !status.is_success() {
        let detail = api_error_detail(&body, &raw);
        if detail.is_empty() {
            bail!("Xbox Live authentication failed (HTTP {})", status.as_u16());
        }
        bail!(
            "Xbox Live authentication failed (HTTP {}): {detail}",
            status.as_u16()
        );
    }
    let xbl: XboxTokenResponse =
        serde_json::from_value(body).context("parsing Xbox Live response")?;
    let uhs = xbl
        .display_claims
        .xui
        .first()
        .map(|x| x.uhs.clone())
        .ok_or_else(|| anyhow!("Xbox Live response did not include a user hash"))?;

    // 2. XSTS token for Minecraft services.
    let resp = client
        .post("https://xsts.auth.xboxlive.com/xsts/authorize")
        .header(reqwest::header::ACCEPT, "application/json")
        .header("x-xbl-contract-version", "1")
        .json(&json!({
            "Properties": {
                "SandboxId": "RETAIL",
                "UserTokens": [xbl.token]
            },
            "RelyingParty": "rp://api.minecraftservices.com/",
            "TokenType": "JWT"
        }))
        .send()
        .context("contacting Xbox XSTS")?;
    let (status, body, raw) = parse_json_or_raw(resp);
    if !status.is_success() {
        let detail = api_error_detail(&body, &raw);
        if let Some(xerr) = body.get("XErr").and_then(Value::as_i64) {
            let message = xsts_error_message(xerr);
            if detail.is_empty() {
                bail!("{message} (XErr {xerr})");
            }
            bail!("{message} (XErr {xerr}): {detail}");
        }
        if detail.is_empty() {
            bail!("Xbox XSTS authorization failed (HTTP {})", status.as_u16());
        }
        bail!(
            "Xbox XSTS authorization failed (HTTP {}): {detail}",
            status.as_u16()
        );
    }
    let xsts_token = body
        .get("Token")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("XSTS response did not include a token"))?;
    Ok((uhs, xsts_token))
}

struct McSession {
    access_token: String,
    expires_in: u64,
}

fn minecraft_login(uhs: &str, xsts_token: &str) -> Result<McSession> {
    let resp = http()?
        .post("https://api.minecraftservices.com/authentication/login_with_xbox")
        .header(reqwest::header::ACCEPT, "application/json")
        .json(&json!({ "identityToken": format!("XBL3.0 x={uhs};{xsts_token}") }))
        .send()
        .context("contacting Minecraft services")?;
    let (status, body, raw) = parse_json_or_raw(resp);
    if !status.is_success() {
        let detail = api_error_detail(&body, &raw);
        if status == reqwest::StatusCode::FORBIDDEN {
            let reason = if detail.is_empty() {
                "Invalid app registration".to_string()
            } else {
                detail
            };
            bail!(
                "Minecraft login failed (HTTP 403): {reason}. Mojang requires this Azure client ID to be approved at https://aka.ms/mce-reviewappid (see https://aka.ms/AppRegInfo)."
            );
        }
        if detail.is_empty() {
            bail!("Minecraft login failed (HTTP {})", status.as_u16());
        }
        bail!("Minecraft login failed (HTTP {}): {detail}", status.as_u16());
    }
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("Minecraft login response did not include an access token"))?;
    Ok(McSession {
        access_token,
        expires_in: body.get("expires_in").and_then(Value::as_u64).unwrap_or(86_400),
    })
}

fn minecraft_profile(mc_access_token: &str) -> Result<(String, String)> {
    let resp = http()?
        .get("https://api.minecraftservices.com/minecraft/profile")
        .bearer_auth(mc_access_token)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .context("fetching Minecraft profile")?;
    let (status, body, raw) = parse_json_or_raw(resp);
    if status == reqwest::StatusCode::NOT_FOUND {
        bail!("no Minecraft: Java Edition profile found: the account does not own the game, or has not chosen a Java username yet");
    }
    if !status.is_success() {
        let detail = api_error_detail(&body, &raw);
        if detail.is_empty() {
            bail!("fetching the Minecraft profile failed (HTTP {})", status.as_u16());
        }
        bail!(
            "fetching the Minecraft profile failed (HTTP {}): {detail}",
            status.as_u16()
        );
    }
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Minecraft profile has no id"))?
        .to_string();
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Minecraft profile has no name"))?
        .to_string();
    Ok((id, name))
}

/// Completes the login chain from a Microsoft token to a launchable account.
/// `expires_in` of the returned account refers to the Minecraft session token.
pub fn complete_login(ms: &MsToken, client_id: &str) -> Result<Account> {
    let (uhs, xsts) = xbox_authenticate(&ms.access_token)?;
    let mc = minecraft_login(&uhs, &xsts)?;
    let (id, name) = minecraft_profile(&mc.access_token)?;
    let expires_at = unix_now() + mc.expires_in.saturating_sub(120);
    Ok(Account {
        kind: AccountKind::Microsoft,
        name,
        uuid: id,
        access_token: mc.access_token,
        user_type: "msa".into(),
        xuid: String::new(),
        client_id: client_id.trim().to_string(),
        email: String::new(),
        refresh_token: ms.refresh_token.clone(),
        expires_at: Some(expires_at),
    })
}

/// Returns an account whose Minecraft token is still valid, refreshing it
/// through the stored Microsoft refresh token when needed.
pub fn ensure_fresh(account: &Account, log: &dyn Fn(String)) -> Result<Account> {
    if !account.is_microsoft() {
        return Ok(account.clone());
    }
    let now = unix_now();
    let valid_for = account.expires_at.unwrap_or(0).saturating_sub(now);
    if valid_for > 300 && !account.access_token.is_empty() {
        return Ok(account.clone());
    }
    let refresh_token = account
        .refresh_token
        .clone()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow!("your Minecraft session expired — sign in with Microsoft again"))?;
    if account.client_id.trim().is_empty() {
        bail!("this saved account has no Azure client ID — sign in with Microsoft again");
    }
    log("Refreshing Microsoft session…".into());
    let ms = refresh_ms_token(&account.client_id, &refresh_token)
        .context("refreshing the Microsoft session (you may need to sign in again)")?;
    let mut refreshed = complete_login(&ms, &account.client_id)?;
    // Some tenants omit refresh_token on refresh; keep the previous one then.
    if refreshed.refresh_token.is_none() {
        refreshed.refresh_token = Some(refresh_token);
    }
    Ok(refreshed)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_uuid_is_deterministic_and_matches_java_layout() {
        let a = offline_uuid("Steve");
        let b = offline_uuid("Steve");
        assert_eq!(a, b);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        // Version 3 and RFC 4122 variant nibbles, as produced by Java's nameUUIDFromBytes.
        assert_eq!(&a[12..13], "3");
        assert!(matches!(&a[16..17], "8" | "9" | "a" | "b"));
        assert_ne!(a, offline_uuid("Alex"));
    }

    #[test]
    fn offline_account_validates_name() {
        assert!(offline_account("   ").is_err());
        assert!(offline_account("has space").is_err());
        assert!(offline_account("abcdefghijklmnopq").is_err());
        let acc = offline_account("  Player_1 ").unwrap();
        assert_eq!(acc.name, "Player_1");
        assert_eq!(acc.user_type, "legacy");
        assert!(!acc.is_microsoft());
    }

    #[test]
    fn oauth_errors_are_summarised() {
        let body: Value =
            json!({"error":"invalid_client","error_description":"AADSTS7000215: bad secret"});
        let msg = oauth_error(&body);
        assert!(msg.starts_with("invalid_client: AADSTS7000215"));
    }

    #[test]
    fn xsts_errors_have_friendly_text() {
        assert!(xsts_error_message(2148916233).contains("no Xbox profile"));
        assert!(xsts_error_message(2148916238).contains("child account"));
        assert!(xsts_error_message(42).contains("refused"));
    }

    #[test]
    fn xbox_response_parses_display_claims() {
        let raw = r#"{"Token":"abc","DisplayClaims":{"xui":[{"uhs":"12345"}]}}"#;
        let parsed: XboxTokenResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.token, "abc");
        assert_eq!(parsed.display_claims.xui[0].uhs, "12345");
    }

    #[test]
    fn ms_token_parsing_requires_access_token() {
        let ok = ms_token_from_response(
            reqwest::StatusCode::OK,
            json!({"access_token":"AT","refresh_token":"RT","expires_in":3600}),
        )
        .unwrap();
        assert_eq!(ok.access_token, "AT");
        assert_eq!(ok.refresh_token.as_deref(), Some("RT"));
        assert!(ms_token_from_response(reqwest::StatusCode::BAD_REQUEST, json!({"error":"bad"})).is_err());
    }

    #[test]
    fn fresh_offline_account_is_returned_unchanged() {
        let acc = offline_account("Tester").unwrap();
        let out = ensure_fresh(&acc, &|_| {}).unwrap();
        assert_eq!(acc, out);
    }

    #[test]
    fn expired_microsoft_account_without_refresh_token_fails_cleanly() {
        let mut acc = offline_account("Tester").unwrap();
        acc.kind = AccountKind::Microsoft;
        acc.expires_at = Some(0);
        acc.client_id = "cid".into();
        let err = ensure_fresh(&acc, &|_| {}).unwrap_err().to_string();
        assert!(err.contains("expired"), "unexpected error: {err}");
    }

    #[test]
    fn google_account_uses_offline_uuid_and_email() {
        let acc = google_account("Tester", "tester@gmail.com").unwrap();
        assert_eq!(acc.kind, AccountKind::Google);
        assert!(!acc.is_microsoft());
        assert_eq!(acc.user_type, "legacy");
        assert_eq!(acc.uuid, offline_uuid("Tester"));
        assert_eq!(acc.email, "tester@gmail.com");
    }

    #[test]
    fn authorize_url_requests_account_selection_and_s256_pkce() {
        let url = build_authorize_url("cid-123", "http://localhost:54321", "st-1", "ch-1");
        assert!(url.starts_with(AUTH_URL));
        assert!(url.contains("prompt=select_account"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A54321"));
    }

    #[test]
    fn api_error_detail_prefers_json_fields_and_falls_back_to_raw() {
        assert_eq!(
            api_error_detail(&json!({"errorMessage": "Invalid app registration"}), ""),
            "Invalid app registration"
        );
        assert_eq!(api_error_detail(&Value::Null, "  Forbidden text  "), "Forbidden text");
        let long = "x".repeat(500);
        assert_eq!(api_error_detail(&Value::Null, &long), long);
        assert_eq!(
            api_error_detail(&json!({"errorMessage": "Bad"}), "{\"XErr\":1}"),
            "Bad — {\"XErr\":1}"
        );
    }
}
