//! Asynchronous request/response broker for Android host platform upcalls.
//!
//! Mirrors Go `core/backend/host/broker.go` and `BackendHost.kt`:
//! - Sends `{"id":"","method":"message","data":{"type":"backendPlatform","data":{"id":...,"method":...,"input":...}},"code":0}`
//!   through the registered event listener.
//! - Completes awaiting callers when Kotlin invokes `backend.platform.complete`.
//! - Sends `{"id":...,"method":"request.cancel"}` when a caller times out or is cancelled.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// Type-erased event sink invoked with serialized outer action-result JSON envelopes.
pub type EventCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Thread-safe holder for the active event listener (`Core.setEventListener`).
#[derive(Default)]
pub struct EventSinkHub {
    listener: RwLock<Option<EventCallback>>,
}

impl EventSinkHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the active event listener, dropping any previous listener (and its JNI GlobalRef).
    pub fn set_listener(&self, listener: Option<EventCallback>) {
        let previous = {
            let mut guard = self
                .listener
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::replace(&mut *guard, listener)
        };
        drop(previous);
    }

    /// Returns `true` if a listener is currently registered.
    pub fn has_listener(&self) -> bool {
        self.listener
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    /// Emits an outer `ActionResult` envelope with `method = "message"`, `code = 0`.
    pub fn emit_message(&self, msg_type: &str, data: Value) {
        let listener = self
            .listener
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(cb) = listener else {
            return;
        };
        let envelope = json!({
            "id": "",
            "method": "message",
            "data": {
                "type": msg_type,
                "data": data,
            },
            "code": 0,
        });
        if let Ok(encoded) = serde_json::to_string(&envelope) {
            cb(&encoded);
        }
    }
}

/// Coordinates host platform upcalls (`backendPlatform`) and their completions
/// (`backend.platform.complete`) with timeout and cancellation support.
pub struct AndroidPlatformBroker {
    events: Arc<EventSinkHub>,
    seq: AtomicU64,
    pending: Mutex<HashMap<String, oneshot::Sender<Result<Value, String>>>>,
}

impl AndroidPlatformBroker {
    pub fn new(events: Arc<EventSinkHub>) -> Self {
        Self {
            events,
            seq: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Sends a platform request to Kotlin and waits for `backend.platform.complete`.
    pub async fn call(
        &self,
        method: &str,
        input: Value,
        timeout: Duration,
        cancel: Option<CancellationToken>,
    ) -> Result<Value, String> {
        if !self.events.has_listener() {
            return Err(format!("platform listener unavailable for {method}"));
        }
        let id = format!("platform-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(id.clone(), tx);
        }

        struct PendingGuard<'a> {
            broker: &'a AndroidPlatformBroker,
            id: String,
            armed: bool,
        }
        impl Drop for PendingGuard<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let removed = self
                    .broker
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&self.id)
                    .is_some();
                if removed {
                    self.broker.send_cancel(&self.id);
                }
            }
        }
        let mut pending_guard = PendingGuard {
            broker: self,
            id: id.clone(),
            armed: true,
        };

        let payload = if input.is_null() {
            json!({
                "id": id,
                "method": method,
                "input": {},
            })
        } else {
            json!({
                "id": id,
                "method": method,
                "input": input,
            })
        };
        self.events.emit_message("backendPlatform", payload);

        let result = match cancel {
            Some(token) => {
                tokio::select! {
                    biased;
                    () = token.cancelled() => Err("platform request cancelled".to_owned()),
                    res = tokio::time::timeout(timeout, rx) => match res {
                        Ok(Ok(inner)) => inner,
                        Ok(Err(_)) => Err("platform request channel closed".to_owned()),
                        Err(_) => Err(format!("platform request `{method}` timed out")),
                    }
                }
            }
            None => match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(inner)) => inner,
                Ok(Err(_)) => Err("platform request channel closed".to_owned()),
                Err(_) => Err(format!("platform request `{method}` timed out")),
            },
        };

        if result.is_ok() {
            pending_guard.armed = false;
        }
        drop(pending_guard);

        result
    }

    /// Synchronous helper safe to invoke from ANY thread (including inside a Tokio runtime).
    pub fn call_sync(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        method: &str,
        input: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.call_sync_cancellable(rt, method, input, timeout, None)
    }

    /// Synchronous helper with cooperative cancellation support.
    pub fn call_sync_cancellable(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        method: &str,
        input: Value,
        timeout: Duration,
        cancel: Option<CancellationToken>,
    ) -> Result<Value, String> {
        if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Err("platform request cancelled".to_owned());
        }
        let broker = Arc::clone(self);
        let method_owned = method.to_owned();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        rt.spawn(async move {
            let outcome = broker.call(&method_owned, input, timeout, cancel).await;
            let _ = tx.send(outcome);
        });
        let recv_res = if tokio::runtime::Handle::try_current()
            .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        {
            tokio::task::block_in_place(|| rx.recv())
        } else {
            rx.recv()
        };
        recv_res.unwrap_or_else(|_| Err("platform call worker terminated".to_owned()))
    }

    /// Delivers a `backend.platform.complete` response from Kotlin to the waiting caller.
    pub fn complete(&self, payload: &Value) -> bool {
        let Some(id) = payload.get("id").and_then(Value::as_str) else {
            return false;
        };
        let waiter = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(id);
        let Some(tx) = waiter else {
            return false;
        };

        let error = payload
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let outcome = if let Some(err_msg) = error {
            Err(err_msg.to_owned())
        } else {
            Ok(payload.get("value").cloned().unwrap_or(Value::Null))
        };
        tx.send(outcome).is_ok()
    }

    /// Fails all currently pending platform calls (used during runtime shutdown).
    pub fn fail_all(&self, reason: &str) {
        let drained: Vec<(String, oneshot::Sender<Result<Value, String>>)> = {
            let mut guard = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.drain().collect()
        };
        for (id, tx) in drained {
            self.send_cancel(&id);
            let _ = tx.send(Err(reason.to_owned()));
        }
    }

    fn send_cancel(&self, id: &str) {
        self.events.emit_message(
            "backendPlatform",
            json!({
                "id": id,
                "method": "request.cancel",
            }),
        );
    }
}
