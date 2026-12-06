//! Drives TDLib's `authorizationState` machine from a fresh client through to `authorizationStateReady`.
//!
//! TDLib pushes `updateAuthorizationState` whenever the state changes; we never guess the next
//! state ourselves, we just react to whatever TDLib tells us it's waiting for. The one exception
//! is the very first step (`authorizationStateWaitTdlibParameters`), which we answer immediately
//! on startup since it needs no user input.

use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::client::TdClient;

/// What the UI should currently be showing the user.
#[derive(Debug, Clone)]
pub enum AuthStep {
    /// TDLib is still starting up / checking the local session - show a splash, not a form.
    Connecting,
    /// Ask for a phone number (international format, e.g. "+15551234567").
    WaitPhoneNumber,
    /// A code was sent via the given method; ask the user to type it.
    WaitCode { delivery_hint: String },
    /// Two-step verification is on; ask for the password. `hint` may be empty.
    WaitPassword { hint: String },
    /// Fully logged in - safe to start loading chats.
    Ready,
    /// Logged out (either the user asked to, or TDLib invalidated the session).
    LoggedOut,
    /// Something TDLib reported as an error while authenticating (wrong code, flood wait, etc).
    Error(String),
}

/// Credentials every TDLib client instance must supply before anything else - these identify
/// *your application* to Telegram's servers, not the end user. Get api_id/api_hash from
/// https://my.telegram.org (Rust can't legally ship ones baked in - every build needs its own).
pub struct AppCredentials {
    pub api_id: i32,
    pub api_hash: String,
    pub database_directory: String,
    pub files_directory: String,
    /// true while developing against TDLib's test DC; false for the real network.
    pub use_test_dc: bool,
}

pub struct Auth {
    client: TdClient,
}

impl Auth {
    pub fn new(client: TdClient) -> Self {
        Self { client }
    }

    /// Spawns a task that listens for `updateAuthorizationState` and forwards a simplified
    /// `AuthStep` on `steps`. Returns immediately; the task runs until the channel closes.
    pub fn watch(&self, creds: AppCredentials, steps: mpsc::Sender<AuthStep>) {
        let client = self.client.clone();
        tokio::spawn(async move {
            let mut updates = client.subscribe();
            // The explicit getAuthorizationState below and the queued broadcast update can both
            // report authorizationStateWaitTdlibParameters; TDLib answers the second
            // setTdlibParameters with "Unexpected setTdlibParameters". Send it exactly once.
            let mut parameters_set = false;

            // TDLib emits its first `updateAuthorizationState` as soon as the client is created,
            // which can happen before this task subscribes to the broadcast channel - that first
            // update (the `authorizationStateWaitTdlibParameters` one) would then be lost and the
            // client would sit in "Connecting" forever. Asking for the current state explicitly
            // closes that race.
            if let Ok(state) = client
                .call("getAuthorizationState", json!({}), std::time::Duration::from_secs(10))
                .await
            {
                if let Some(step) = step_for_state(&client, &creds, &state, &mut parameters_set).await {
                    if steps.send(step).await.is_err() {
                        return;
                    }
                }
            }

            loop {
                let value = match updates.recv().await {
                    Ok(v) => v,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                };

                let Some(kind) = value.get("@type").and_then(Value::as_str) else { continue };
                if kind != "updateAuthorizationState" {
                    continue;
                }
                let Some(state) = value.get("authorization_state") else { continue };

                if let Some(step) = step_for_state(&client, &creds, state, &mut parameters_set).await {
                    if steps.send(step).await.is_err() {
                        break; // UI side dropped the receiver; stop watching.
                    }
                }
            }
        });
    }

    pub async fn submit_phone_number(&self, phone: &str) -> Result<(), String> {
        self.client
            .call(
                "setAuthenticationPhoneNumber",
                json!({ "phone_number": phone }),
                std::time::Duration::from_secs(15),
            )
            .await
            .map_err(|e| e.to_string())
            .and_then(check_ok)
    }

    pub async fn submit_code(&self, code: &str) -> Result<(), String> {
        self.client
            .call(
                "checkAuthenticationCode",
                json!({ "code": code }),
                std::time::Duration::from_secs(15),
            )
            .await
            .map_err(|e| e.to_string())
            .and_then(check_ok)
    }

    pub async fn submit_password(&self, password: &str) -> Result<(), String> {
        self.client
            .call(
                "checkAuthenticationPassword",
                json!({ "password": password }),
                std::time::Duration::from_secs(15),
            )
            .await
            .map_err(|e| e.to_string())
            .and_then(check_ok)
    }

    pub async fn log_out(&self) {
        self.client.send("logOut", json!({})).await;
    }
}

/// Maps a TDLib `AuthorizationState` object to the step the UI should show. Returns `None` for
/// states this client doesn't handle yet (`WaitRegistration`, `WaitOtherDeviceConfirmation`,
/// ...), so the watcher just keeps waiting instead of showing a wrong screen.
async fn step_for_state(
    client: &TdClient,
    creds: &AppCredentials,
    state: &Value,
    parameters_set: &mut bool,
) -> Option<AuthStep> {
    let state_type = state.get("@type").and_then(Value::as_str)?;
    log::info!("authorization state: {state_type}");

    let step = match state_type {
        "authorizationStateWaitTdlibParameters" => {
            if !*parameters_set {
                *parameters_set = true;
                if let Err(err) = set_parameters(client, creds).await {
                    return Some(AuthStep::Error(format!("TDLib parameters: {err}")));
                }
            }
            AuthStep::Connecting
        }
        // TDLib 1.8.0 still asks for the database key separately, even for an unencrypted
        // database (newer versions folded this into setTdlibParameters). This client never sets
        // an encryption key, so confirm the empty key and stay on "Connecting" until TDLib
        // moves on to waitPhoneNumber.
        "authorizationStateWaitEncryptionKey" => {
            if let Err(err) = client
                .call(
                    "checkDatabaseEncryptionKey",
                    json!({ "encryption_key": "" }),
                    std::time::Duration::from_secs(10),
                )
                .await
            {
                return Some(AuthStep::Error(format!("database encryption key: {err}")));
            }
            AuthStep::Connecting
        }
        "authorizationStateWaitPhoneNumber" => AuthStep::WaitPhoneNumber,
        "authorizationStateWaitCode" => {
            let hint = state
                .get("code_info")
                .and_then(|ci| ci.get("type"))
                .and_then(|t| t.get("@type"))
                .and_then(Value::as_str)
                .unwrap_or("authenticationCodeTypeTelegramMessage")
                .to_string();
            AuthStep::WaitCode { delivery_hint: hint }
        }
        "authorizationStateWaitPassword" => {
            let hint = state
                .get("password_hint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            AuthStep::WaitPassword { hint }
        }
        "authorizationStateReady" => AuthStep::Ready,
        "authorizationStateLoggingOut" | "authorizationStateClosed" => AuthStep::LoggedOut,
        _ => return None, // not handled yet - see README
    };

    Some(step)
}

async fn set_parameters(
    client: &TdClient,
    creds: &AppCredentials,
) -> Result<(), String> {
    // The shape of `setTdlibParameters` changed across TDLib versions:
    //   - 1.8.0 .. 1.8.x: nested object `{"parameters": { ... }}` (encryption key is a separate
    //     `checkDatabaseEncryptionKey` call), see td_api.tl of that tag;
    //   - newer TDLib (1.8.7x): flat object with `database_encryption_key` merged in.
    // Sending only one of the shapes makes the client sit on "Connecting" forever, because
    // TDLib rejects the request and auth never advances. Try the modern flat shape first and
    // fall back to the nested one, so one binary works with both.
    let common = json!({
        "database_directory": creds.database_directory,
        "files_directory": creds.files_directory,
        "use_test_dc": creds.use_test_dc,
        // Persist what TDLib is allowed to persist locally: files, chat metadata and
        // message history all live in TDLib's own database directory, which is exactly
        // what this project relies on instead of duplicating history in SQLite.
        "use_file_database": true,
        "use_chat_info_database": true,
        "use_message_database": true,
        "use_secret_chats": false,
        "api_id": creds.api_id,
        "api_hash": creds.api_hash,
        "system_language_code": "en",
        "device_model": "Mortal Desktop",
        "system_version": std::env::consts::OS,
        "application_version": env!("CARGO_PKG_VERSION"),
    });
    let timeout = std::time::Duration::from_secs(15);

    // Modern TDLib: flat, `database_encryption_key` present (empty = unencrypted database).
    let mut modern = common.clone();
    modern["database_encryption_key"] = json!("");
    let mut flat_error = String::new();
    match client.call("setTdlibParameters", modern, timeout).await {
        Ok(value) if value.get("@type").and_then(Value::as_str) == Some("ok") => return Ok(()),
        Ok(value) => {
            flat_error = format!("flat setTdlibParameters rejected: {value}");
            log::debug!("{flat_error}");
        }
        Err(err) => {
            flat_error = format!("flat setTdlibParameters failed: {err}");
            log::debug!("{flat_error}");
        }
    }

    // Older TDLib (1.8.0): nested `parameters`, plus the fields that version still had.
    let mut legacy = common;
    legacy["enable_storage_optimizer"] = json!(true);
    legacy["ignore_file_names"] = json!(false);
    match client
        .call("setTdlibParameters", json!({ "parameters": legacy }), timeout)
        .await
    {
        Ok(value) if value.get("@type").and_then(Value::as_str) == Some("ok") => Ok(()),
        Ok(value) => Err(format!(
            "{flat_error}; nested setTdlibParameters rejected: {value}"
        )),
        Err(err) => Err(format!("{flat_error}; nested setTdlibParameters failed: {err}")),
    }
}

fn check_ok(response: Value) -> Result<(), String> {
    match response.get("@type").and_then(Value::as_str) {
        Some("ok") => Ok(()),
        Some("error") => {
            let message = response
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown TDLib error");
            Err(message.to_string())
        }
        _ => Ok(()), // some other object type: treat as success, let the auth-state watcher drive the UI
    }
}
