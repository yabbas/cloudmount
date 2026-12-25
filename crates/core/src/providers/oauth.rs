//! Google OAuth 2.0 for installed apps: loopback redirect + PKCE, with the
//! refresh token stored in the config directory.

use crate::config::config_dir;
use crate::error::{Error, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive.readonly";

#[derive(Serialize, Deserialize, Clone, Default)]
struct TokenFile {
    refresh_token: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    expires_at: u64,
}

pub struct GoogleAuth {
    client_id: String,
    client_secret: String,
    http: reqwest::Client,
    path: PathBuf,
    state: Mutex<Option<TokenFile>>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl GoogleAuth {
    pub fn new(
        client_id: String,
        client_secret: String,
        http: reqwest::Client,
        provider_name: &str,
    ) -> anyhow::Result<Self> {
        let path = token_path(provider_name);
        let state = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<TokenFile>(&s).ok());
        Ok(Self {
            client_id,
            client_secret,
            http,
            path,
            state: Mutex::new(state),
        })
    }

    /// A valid access token, refreshed when it is about to expire.
    pub async fn token(&self) -> Result<(String, Duration)> {
        let mut st = self.state.lock().await;
        let tf = st.as_mut().ok_or_else(|| {
            Error::Auth(
                "not signed in to Google Drive — sign in from CloudMount Settings (or run `cloudmount-cli auth \"<provider name>\"`)".into(),
            )
        })?;
        if tf.access_token.is_empty() || tf.expires_at < now() + 120 {
            let resp: serde_json::Value = self
                .http
                .post(TOKEN_URL)
                .form(&[
                    ("client_id", self.client_id.as_str()),
                    ("client_secret", self.client_secret.as_str()),
                    ("refresh_token", tf.refresh_token.as_str()),
                    ("grant_type", "refresh_token"),
                ])
                .send()
                .await?
                .json()
                .await?;
            let at = resp["access_token"]
                .as_str()
                .ok_or_else(|| Error::Auth(format!("token refresh failed: {resp}")))?;
            tf.access_token = at.to_string();
            tf.expires_at = now() + resp["expires_in"].as_u64().unwrap_or(3600);
            let _ = save(&self.path, tf);
        }
        Ok((
            tf.access_token.clone(),
            Duration::from_secs(tf.expires_at.saturating_sub(now() + 60)),
        ))
    }

    /// Interactive sign-in. Prints a URL (and tries to open the browser),
    /// waits for the redirect on 127.0.0.1, then stores the refresh token.
    pub async fn login(&self, scope: &str) -> Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let redirect = format!("http://127.0.0.1:{port}");

        let mut raw = [0u8; 32];
        rand::fill(&mut raw);
        let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(sha2::Sha256::digest(verifier.as_bytes()));

        let url = format!(
            "{AUTH_URL}?client_id={}&redirect_uri={}&response_type=code&scope={}&code_challenge={challenge}&code_challenge_method=S256&access_type=offline&prompt=consent",
            urlencoding::encode(&self.client_id),
            urlencoding::encode(&redirect),
            urlencoding::encode(scope),
        );
        println!("Open this URL to sign in:\n\n{url}\n");
        open_browser(&url);

        let code = tokio::task::spawn_blocking(move || -> Result<String> {
            // Poll so an abandoned sign-in gives up instead of hanging forever.
            listener.set_nonblocking(true)?;
            let deadline = std::time::Instant::now() + Duration::from_secs(300);
            let mut stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() > deadline {
                            return Err(Error::Auth("sign-in timed out after 5 minutes".into()));
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    Err(e) => return Err(e.into()),
                }
            };
            stream.set_nonblocking(false)?;
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line)?;
            let target = line.split_whitespace().nth(1).unwrap_or("");
            let parsed = url::Url::parse(&format!("http://localhost{target}"))
                .map_err(|e| Error::Auth(e.to_string()))?;
            let code = parsed.query_pairs().find(|(k, _)| k == "code").map(|(_, v)| v.into_owned());
            let body = if code.is_some() {
                "Signed in. You can close this tab and return to CloudMount."
            } else {
                "Sign-in failed. Check the terminal."
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            code.ok_or_else(|| Error::Auth(format!("no code in redirect: {target}")))
        })
        .await
        .map_err(|e| Error::Auth(e.to_string()))??;

        let resp: serde_json::Value = self
            .http
            .post(TOKEN_URL)
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("code", code.as_str()),
                ("code_verifier", verifier.as_str()),
                ("grant_type", "authorization_code"),
                ("redirect_uri", redirect.as_str()),
            ])
            .send()
            .await?
            .json()
            .await?;
        let refresh = resp["refresh_token"]
            .as_str()
            .ok_or_else(|| Error::Auth(format!("no refresh token returned: {resp}")))?;
        let tf = TokenFile {
            refresh_token: refresh.to_string(),
            access_token: resp["access_token"].as_str().unwrap_or("").to_string(),
            expires_at: now() + resp["expires_in"].as_u64().unwrap_or(0),
        };
        save(&self.path, &tf)?;
        *self.state.lock().await = Some(tf);
        println!("Token saved to {}", self.path.display());
        Ok(())
    }
}

/// Where the refresh token for a provider (by display name) is stored.
pub fn token_path(provider_name: &str) -> PathBuf {
    let safe: String = provider_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    config_dir().join("tokens").join(format!("{safe}.json"))
}

pub fn is_signed_in(provider_name: &str) -> bool {
    token_path(provider_name).exists()
}

fn save(path: &PathBuf, tf: &TokenFile) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(tf)?)
}

fn open_browser(url: &str) {
    #[cfg(windows)]
    let _ = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}
