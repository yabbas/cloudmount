//! Platform-independent parts of the tray app: the JSON protocol between the
//! settings page and Rust, and the background actions (connection tests,
//! Google sign-in). Unit-tested on any OS.

use cloudmount_core::config::ProviderConfig;
use cloudmount_core::engine::{Engine, EngineOptions};
use cloudmount_core::providers::{self, oauth};
use cloudmount_core::Config;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

/// A message from the settings page: `{"id": 7, "cmd": "save", ...}`.
#[derive(Debug, Deserialize)]
pub struct Envelope {
    pub id: u64,
    #[serde(flatten)]
    pub req: Request,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    GetState,
    Save {
        config: Config,
    },
    Mount,
    Unmount,
    Refresh,
    TestProvider {
        provider: ProviderConfig,
    },
    GoogleSignIn {
        provider: ProviderConfig,
    },
    SetAutostart {
        enabled: bool,
    },
    PickFolder,
    /// `drive`, `config`, `log`, `winfsp`, or `url:https://...`
    Open {
        target: String,
    },
}

#[derive(Debug, Serialize)]
pub struct Reply {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Reply {
    pub fn new(id: u64, result: Result<serde_json::Value, String>) -> Self {
        match result {
            Ok(v) => Reply {
                id,
                ok: true,
                data: Some(v),
                error: None,
            },
            Err(e) => Reply {
                id,
                ok: false,
                data: None,
                error: Some(e),
            },
        }
    }
    /// JavaScript that delivers this reply to the page.
    pub fn to_js(&self) -> String {
        format!(
            "window.cm && window.cm.onReply({})",
            serde_json::to_string(self).unwrap_or_default()
        )
    }
}

/// Everything the settings page shows.
#[derive(Debug, Serialize)]
pub struct State {
    pub config: Config,
    pub config_path: String,
    pub log_path: String,
    pub first_run: bool,
    pub mounted: bool,
    pub mount_point: Option<String>,
    pub mount_error: Option<String>,
    pub winfsp_ok: bool,
    pub winfsp_detail: String,
    pub autostart: bool,
    pub free_letters: Vec<String>,
    /// Google Drive accounts (by display name) that have a saved sign-in.
    pub signed_in: BTreeMap<String, bool>,
    pub version: &'static str,
}

impl State {
    pub fn to_js(&self) -> String {
        format!(
            "window.cm && window.cm.onState({})",
            serde_json::to_string(self).unwrap_or_default()
        )
    }

    pub fn signed_in_map(cfg: &Config) -> BTreeMap<String, bool> {
        cfg.providers
            .iter()
            .filter(|p| matches!(p, ProviderConfig::Gdrive { .. }))
            .map(|p| {
                let n = p.display_name();
                let s = oauth::is_signed_in(&n);
                (n, s)
            })
            .collect()
    }
}

fn small_engine() -> Result<Arc<Engine>, String> {
    Engine::new(EngineOptions {
        block_size: 1 << 20,
        cache_bytes: 4 << 20,
        readahead: 0,
        max_connections: 2,
    })
    .map_err(|e| e.to_string())
}

/// "Test" button: list one directory with the given (possibly unsaved) settings.
/// Blocking — call from a worker thread.
pub fn test_provider(p: &ProviderConfig) -> Result<String, String> {
    if let ProviderConfig::Gdrive { .. } = p {
        if !oauth::is_signed_in(&p.display_name()) {
            return Err("Not signed in yet — click \"Sign in with Google\" first.".into());
        }
    }
    let engine = small_engine()?;
    let provider = providers::build(p, engine.client.clone()).map_err(|e| e.to_string())?;
    engine
        .block_on(providers::test_connection(provider.as_ref(), p))
        .map_err(|e| e.to_string())
}

/// "Sign in with Google": opens the browser and waits (up to 5 minutes).
/// Blocking — call from a worker thread.
pub fn google_sign_in(p: &ProviderConfig) -> Result<String, String> {
    let ProviderConfig::Gdrive {
        client_id,
        client_secret,
        ..
    } = p
    else {
        return Err("not a Google Drive account".into());
    };
    if client_id.trim().is_empty() || client_secret.trim().is_empty() {
        return Err("Enter the client ID and client secret first.".into());
    }
    let engine = small_engine()?;
    let auth = oauth::GoogleAuth::new(
        client_id.trim().to_string(),
        client_secret.trim().to_string(),
        engine.client.clone(),
        &p.display_name(),
    )
    .map_err(|e| e.to_string())?;
    engine
        .block_on(auth.login(oauth::DRIVE_SCOPE))
        .map_err(|e| e.to_string())?;
    Ok("Signed in to Google Drive.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_page_messages() {
        let e: Envelope = serde_json::from_str(r#"{"id":3,"cmd":"get_state"}"#).unwrap();
        assert!(matches!(e.req, Request::GetState));

        let e: Envelope = serde_json::from_str(
            r#"{"id":4,"cmd":"test_provider","provider":{"type":"alldebrid","name":"AD","api_key":"k"}}"#,
        )
        .unwrap();
        assert!(matches!(
            e.req,
            Request::TestProvider {
                provider: ProviderConfig::Alldebrid { .. }
            }
        ));

        let cfg = serde_json::to_value(Config::default()).unwrap();
        let msg = serde_json::json!({"id": 5, "cmd": "save", "config": cfg});
        let e: Envelope = serde_json::from_value(msg).unwrap();
        assert!(matches!(e.req, Request::Save { .. }));

        let e: Envelope =
            serde_json::from_str(r#"{"id":6,"cmd":"open","target":"url:https://winfsp.dev"}"#)
                .unwrap();
        assert!(matches!(e.req, Request::Open { .. }));
    }

    #[test]
    fn reply_js() {
        let r = Reply::new(9, Err("bad \"key\"".into()));
        let js = r.to_js();
        assert!(js.starts_with("window.cm && window.cm.onReply({"));
        assert!(js.contains(r#""error":"bad \"key\"""#));
    }

    #[test]
    fn test_local_provider() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"x").unwrap();
        let p = ProviderConfig::Local {
            name: Some("L".into()),
            path: dir.path().into(),
        };
        assert_eq!(test_provider(&p).unwrap(), "Connected: 1 items");
        let bad = ProviderConfig::Local {
            name: None,
            path: dir.path().join("missing"),
        };
        assert!(test_provider(&bad).is_err());
    }
}
