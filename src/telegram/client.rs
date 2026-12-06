//! Thin async wrapper around TDLib's JSON client.
//!
//! Design, matching the "no lots of threads" goal from the brief:
//!   - Exactly ONE extra OS thread: it does nothing but call `td_json_client_receive` in a loop
//!     and hand whatever comes back to Tokio. TDLib requires receive() to always be called from
//!     the same thread for a given client, so this can't just be `tokio::task::spawn_blocking`
//!     on a fresh thread each time - it has to be one long-lived thread.
//!   - Everything else (sending requests, waiting for a specific response, reacting to updates)
//!     runs as ordinary async tasks on Tokio's pool - no extra threads for that.
//!   - Request/response correlation uses TDLib's own `@extra` convention: we tag every request
//!     with a UUID, TDLib echoes it back verbatim on the matching response, and we match on
//!     that. Updates (anything TDLib sends us that we didn't ask for - new messages, auth state
//!     changes, etc.) have no matching request and go out on a broadcast channel instead.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{broadcast, oneshot, Mutex};

use super::ffi;

type PendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;

#[derive(Debug, thiserror::Error)]
pub enum TdError {
    #[error("tdjson returned malformed JSON: {0}")]
    BadJson(#[from] serde_json::Error),
    #[error("request timed out waiting for a TDLib response")]
    Timeout,
    #[error("the TDLib client has been shut down")]
    Closed,
}

/// A live connection to a single TDLib instance.
///
/// Cheap to clone (it's just an Arc'd handle); clones all share the same underlying client
/// and polling thread.
#[derive(Clone)]
pub struct TdClient {
    inner: Arc<Inner>,
}

struct Inner {
    raw: *mut ffi::td_json_client,
    pending: PendingMap,
    // Unsolicited updates (authorizationState changes, new messages, chat updates, ...).
    // Receiver-side: telegram::auth / telegram::chats / telegram::messages each subscribe.
    updates: broadcast::Sender<Value>,
}

// `*mut td_json_client` is safe to share: TDLib's own docs guarantee send/receive/execute are
// safe to call concurrently from multiple threads EXCEPT that receive() for one client must
// always come from the same thread, which we already guarantee structurally (see poll thread
// below) rather than relying on this unsafe impl to enforce it.
unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

impl TdClient {
    /// Creates a TDLib client and starts its dedicated polling thread.
    /// `log_verbosity`: 0 (fatal only) .. 1024 (everything); TDLib's own docs suggest 1 for
    /// normal use. Call this once per process.
    pub fn new(log_verbosity: i32) -> Self {
        unsafe {
            ffi::td_set_log_verbosity_level(log_verbosity);
            let raw = ffi::td_json_client_create();
            assert!(!raw.is_null(), "td_json_client_create returned null");

            let (tx, _rx) = broadcast::channel(4096);
            let inner = Arc::new(Inner {
                raw,
                pending: Arc::new(Mutex::new(HashMap::new())),
                updates: tx,
            });

            Self::spawn_poll_thread(inner.clone());

            TdClient { inner }
        }
    }

    /// Subscribe to unsolicited updates (authorizationState, new messages, etc).
    /// Each subscriber gets its own receiver and sees every update from the point of
    /// subscription onward; lagging subscribers skip forward rather than block the sender.
    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.inner.updates.subscribe()
    }

    /// Fire-and-forget: send a request with no interest in the specific response (you'll still
    /// see any resulting `updateX` on the broadcast channel if TDLib emits one).
    pub async fn send(&self, method: &str, mut params: Value) {
        self.tag_and_send(method, &mut params, None).await;
    }

    /// Send a request and wait (up to `timeout`) for the response TDLib correlates to it via
    /// `@extra`. Use this for anything where you need the direct answer - e.g. `getChats`,
    /// `getMessage`, `checkAuthenticationCode`.
    pub async fn call(
        &self,
        method: &str,
        mut params: Value,
        timeout: Duration,
    ) -> Result<Value, TdError> {
        let (resp_tx, resp_rx) = oneshot::channel();
        let extra = self.tag_and_send(method, &mut params, Some(resp_tx)).await;

        let result = tokio::time::timeout(timeout, resp_rx).await;
        match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_canceled)) => Err(TdError::Closed),
            Err(_elapsed) => {
                // Don't leave a dead entry around forever if TDLib never answers.
                self.inner.pending.lock().await.remove(&extra);
                Err(TdError::Timeout)
            }
        }
    }

    async fn tag_and_send(
        &self,
        method: &str,
        params: &mut Value,
        waiter: Option<oneshot::Sender<Value>>,
    ) -> String {
        let extra = uuid_v4();
        if let Value::Object(map) = params {
            map.insert("@type".to_string(), Value::String(method.to_string()));
            map.insert("@extra".to_string(), Value::String(extra.clone()));
        }

        if let Some(tx) = waiter {
            self.inner.pending.lock().await.insert(extra.clone(), tx);
        }

        let payload = serde_json::to_string(params).expect("request serializes to JSON");
        let c_payload = CString::new(payload).expect("request has no interior NUL");

        unsafe {
            ffi::td_json_client_send(self.inner.raw, c_payload.as_ptr());
        }

        extra
    }

    fn spawn_poll_thread(inner: Arc<Inner>) {
        // The thread below is not a Tokio worker, so it has no implicit runtime context;
        // tokio::spawn inside it panics with "there is no reactor running". Capture a handle
        // while we're still on the runtime (TdClient::new is called from a Tokio task) and use
        // that handle from the receive thread instead.
        let handle = tokio::runtime::Handle::current();
        let handle = handle.clone();
        std::thread::Builder::new()
            .name("tdlib-receive".into())
            .spawn(move || loop {
                // 1.0s: short enough that shutdown (when we add it) is responsive, long enough
                // to not busy-spin. TDLib blocks internally for up to this long if idle.
                let raw_response = unsafe { ffi::td_json_client_receive(inner.raw, 1.0) };
                if raw_response.is_null() {
                    continue;
                }

                let text = unsafe { CStr::from_ptr(raw_response) }.to_string_lossy().into_owned();
                let inner = inner.clone();

                // Hand the parsed value to Tokio; the receive thread itself does no async work
                // and no JSON parsing beyond what's needed to route the message, so it's back
                // to blocking on the next receive() as fast as possible.
                handle.spawn(async move {
                    route_incoming(&inner, &text).await;
                });
            })
            .expect("failed to spawn the TDLib receive thread");
    }
}

async fn route_incoming(inner: &Inner, text: &str) {
    let value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("tdjson sent malformed JSON, dropping it: {e}");
            return;
        }
    };

    // TDLib answers every request with either the result object or an `error` object. Errors for
    // fire-and-forget requests (`send`) have no waiter, so without this they'd vanish silently.
    // (Errors that belong to a `call` are logged/handled by the caller, below.)
    let extra = value.get("@extra").and_then(Value::as_str).map(str::to_owned);

    if let Some(extra) = extra {
        let waiter = inner.pending.lock().await.remove(&extra);
        if let Some(tx) = waiter {
            // The request that caused this response handles it (including error objects).
            let _ = tx.send(value);
            return;
        }
        // Had an @extra we don't recognise (already timed out, or not ours) - fall through
        // and still broadcast it, in case something else wants to see it.
    }

    // Errors nobody is waiting for (fire-and-forget `send`) would otherwise vanish silently.
    if value.get("@type").and_then(Value::as_str) == Some("error") {
        log::warn!("TDLib error response: {text}");
    }

    // No subscribers is a normal, expected state at startup - not an error.
    let _ = inner.updates.send(value);
}

impl Drop for Inner {
    fn drop(&mut self) {
        unsafe {
            ffi::td_json_client_destroy(self.raw);
        }
    }
}

fn uuid_v4() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    // Good enough for request correlation within one process's lifetime - not trying to be a
    // real UUID, just unique-enough-per-request. Avoids pulling in the `uuid` crate for this.
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let counter = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{nanos:x}-{counter:x}")
}

static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

