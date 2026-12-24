//! Platform OS event policy: network handover deduplication & throttling,
//! screen-off grace window, Doze wake-lock release, SSID/transport suspend rules,
//! service loss recovery, and VPN revocation durable stop.
//!
//! 1:1 behavioral port of `core/backend/platform_policy.go`, validated against
//! `spec/golden/coordinator/platform_events_network_revoked_service_loss.json`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use flclashm_api::{PlatformEvent, PlatformEventKind, RuntimeObservation, RuntimeState};
use flclashm_compiler::RuntimePlan;
use serde::Deserialize;

/// Minimum spacing between two `reset_network` calls.
pub const NETWORK_RESET_THROTTLE: Duration = Duration::from_secs(5);

/// Minimum spacing between two `probe_health` calls.
pub const HEALTH_PROBE_THROTTLE: Duration = Duration::from_secs(45);

/// Grace delay after `screenOn = false` before releasing the wake lock.
pub const SCREEN_OFF_GRACE: Duration = Duration::from_secs(2 * 60);

/// Periodic health watchdog interval while running and awake.
pub const WATCHDOG_PROBE_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Monotonic / mockable clock abstraction for deterministic coordinator testing.
pub trait Clock: Send + Sync {
    /// Returns current timestamp in milliseconds since an arbitrary epoch
    /// (wall-clock unix millis in production, virtual millis in deterministic tests).
    fn now_ms(&self) -> i64;
}

/// Real system wall clock.
#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .unwrap_or(0)
    }
}

/// Deterministic mock clock for tests (`advance_secs` / `advance_ms`).
#[derive(Debug)]
pub struct ManualClock {
    now_ms: AtomicI64,
}

impl ManualClock {
    pub fn new(initial_ms: i64) -> Self {
        Self {
            now_ms: AtomicI64::new(initial_ms),
        }
    }

    pub fn advance_secs(&self, secs: i64) {
        self.now_ms
            .fetch_add(secs.saturating_mul(1_000), Ordering::SeqCst);
    }

    pub fn advance_ms(&self, ms: i64) {
        self.now_ms.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Default for ManualClock {
    fn default() -> Self {
        Self::new(1_700_000_000_000)
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

/// Platform/engine side effects driven by [`PlatformPolicy`].
#[async_trait]
pub trait PlatformEffects: Send + Sync {
    async fn system_dns(&self, servers: &[String]) -> Result<(), String>;
    async fn reset_network(&self) -> Result<(), String>;
    async fn screen_active(&self, active: bool) -> Result<(), String>;
    async fn awake(&self, awake: bool) -> Result<(), String>;
    async fn probe_health(&self) -> Result<bool, String>;
}

/// No-op [`PlatformEffects`] when no engine effects hook is attached.
#[derive(Debug, Default)]
pub struct NoopPlatformEffects;

#[async_trait]
impl PlatformEffects for NoopPlatformEffects {
    async fn system_dns(&self, _servers: &[String]) -> Result<(), String> {
        Ok(())
    }

    async fn reset_network(&self) -> Result<(), String> {
        Ok(())
    }

    async fn screen_active(&self, _active: bool) -> Result<(), String> {
        Ok(())
    }

    async fn awake(&self, _awake: bool) -> Result<(), String> {
        Ok(())
    }

    async fn probe_health(&self) -> Result<bool, String> {
        Ok(true)
    }
}

/// Platform host VPN/service lifecycle adapter (`platform.start`, `platform.stop`, `platform.observe`).
#[async_trait]
pub trait PlatformLifecycleAdapter: Send + Sync {
    async fn start(&self, plan: &RuntimePlan) -> Result<(), String>;
    async fn stop(&self) -> Result<(), String>;
    async fn observe(&self) -> Result<RuntimeObservation, String>;

    /// Acquires a foreground-service hold for the duration of a runtime operation.
    async fn begin_operation(&self, _operation_id: &str) -> Result<(), String> {
        Ok(())
    }

    /// Releases the foreground-service hold acquired by [`Self::begin_operation`].
    async fn end_operation(&self, _operation_id: &str) -> Result<(), String> {
        Ok(())
    }

    /// Checks whether the platform has granted VPN permission (`VpnService.prepare == null`).
    async fn vpn_permission(&self) -> Result<bool, String> {
        Ok(true)
    }
}

/// Default in-memory [`PlatformLifecycleAdapter`] that tracks a running flag cleanly.
#[derive(Debug, Default)]
pub struct NoopPlatformLifecycle {
    running: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl PlatformLifecycleAdapter for NoopPlatformLifecycle {
    async fn start(&self, _plan: &RuntimePlan) -> Result<(), String> {
        self.running.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn stop(&self) -> Result<(), String> {
        self.running.store(false, Ordering::SeqCst);
        Ok(())
    }

    async fn observe(&self) -> Result<RuntimeObservation, String> {
        let state = if self.running.load(Ordering::SeqCst) {
            RuntimeState::Running
        } else {
            RuntimeState::Stopped
        };
        Ok(RuntimeObservation {
            state,
            message: None,
            reason: None,
        })
    }
}

/// Action plan computed by [`PlatformPolicyState`] before performing async effects.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlatformDecision {
    pub ignored: bool,
    pub screen_active: Option<bool>,
    pub system_dns: Option<Vec<String>>,
    pub reset_network: bool,
    pub set_awake: Option<bool>,
    pub probe_health: bool,
    pub network_changed: bool,
    pub network_recovered: bool,
    pub next_release_at_ms: Option<i64>,
    pub next_probe_at_ms: Option<i64>,
    pub next_missed: bool,
}

/// Pure stateful tracker for OS network/screen observations and timers.
#[derive(Clone, Debug)]
pub struct PlatformPolicyState {
    pub network: PlatformEvent,
    pub screen: PlatformEvent,
    pub last_reset_ms: Option<i64>,
    pub last_probe_ms: Option<i64>,
    pub next_probe_ms: Option<i64>,
    pub release_at_ms: Option<i64>,
    pub missed: bool,
}

impl Default for PlatformPolicyState {
    fn default() -> Self {
        Self {
            network: PlatformEvent {
                seq: 0,
                kind: PlatformEventKind::Network,
                dns: Vec::new(),
                scope: None,
                ssid: None,
                transport: None,
                network_handle: None,
                available: false,
                validated: false,
                screen_on: false,
                dozing: false,
            },
            screen: PlatformEvent {
                seq: 0,
                kind: PlatformEventKind::Screen,
                dns: Vec::new(),
                scope: None,
                ssid: None,
                transport: None,
                network_handle: None,
                available: false,
                validated: false,
                screen_on: true,
                dozing: false,
            },
            last_reset_ms: None,
            last_probe_ms: None,
            next_probe_ms: None,
            release_at_ms: None,
            missed: false,
        }
    }
}

impl PlatformPolicyState {
    /// Computes initial `screen_active` / `awake` effects when the runtime starts.
    pub fn on_started(&mut self, now_ms: i64) -> (bool, bool) {
        let screen_active = self.screen.screen_on && !self.screen.dozing;
        let mut awake = screen_active;
        if !self.screen.dozing
            && let Some(release_at) = self.release_at_ms
            && now_ms < release_at
        {
            awake = true;
        }
        self.next_probe_ms =
            Some(now_ms.saturating_add(WATCHDOG_PROBE_INTERVAL.as_millis() as i64));
        (screen_active, awake)
    }

    /// Evaluates a `platform.event` (`Some(event)`) or `platform.tick` (`None`)
    /// without mutating committed fields until effects succeed.
    pub fn plan(
        &self,
        event: Option<&PlatformEvent>,
        running: bool,
        now_ms: i64,
    ) -> PlatformDecision {
        if let Some(ev) = event {
            if ev.kind == PlatformEventKind::Network && ev.seq <= self.network.seq {
                return PlatformDecision {
                    ignored: true,
                    ..PlatformDecision::default()
                };
            }
            if ev.kind == PlatformEventKind::Screen && ev.seq <= self.screen.seq {
                return PlatformDecision {
                    ignored: true,
                    ..PlatformDecision::default()
                };
            }
        }

        let mut release_at_ms = self.release_at_ms;
        let mut next_probe_ms = self.next_probe_ms;
        let mut missed = self.missed;

        let mut decision = PlatformDecision::default();

        if let Some(ev) = event {
            match ev.kind {
                PlatformEventKind::Network => {
                    let network_changed = ev.scope != self.network.scope
                        || ev.network_handle != self.network.network_handle
                        || ev.dns != self.network.dns;
                    let need_reset = ev.available
                        && (self.network.seq == 0
                            || network_changed
                            || !self.network.available
                            || (!self.network.validated && ev.validated));
                    let reset_allowed = self.last_reset_ms.is_none_or(|last| {
                        now_ms.saturating_sub(last) >= NETWORK_RESET_THROTTLE.as_millis() as i64
                    });

                    decision.network_changed = network_changed;
                    decision.network_recovered = ev.available
                        && (network_changed
                            || !self.network.available
                            || (!self.network.validated && ev.validated));

                    if ev.dns != self.network.dns && !ev.dns.is_empty() {
                        decision.system_dns = Some(ev.dns.clone());
                    }
                    if running && need_reset && reset_allowed {
                        decision.reset_network = true;
                    }
                    if running && need_reset && self.screen.screen_on && !self.screen.dozing {
                        decision.probe_health = true;
                    }
                }
                PlatformEventKind::Screen => {
                    decision.screen_active = Some(ev.screen_on && !ev.dozing);
                    if ev.screen_on && !ev.dozing {
                        if running {
                            decision.set_awake = Some(true);
                        }
                        release_at_ms = None;
                        if running && missed {
                            decision.probe_health = true;
                        }
                    }
                    if ev.dozing {
                        if running {
                            decision.set_awake = Some(false);
                        }
                        release_at_ms = None;
                    } else if !ev.screen_on {
                        if running {
                            decision.set_awake = Some(true);
                        }
                        release_at_ms =
                            Some(now_ms.saturating_add(SCREEN_OFF_GRACE.as_millis() as i64));
                    }
                }
                PlatformEventKind::Service | PlatformEventKind::Revoked => {}
            }
        } else if running {
            // platform.tick
            if let Some(release_at) = release_at_ms
                && now_ms >= release_at
            {
                decision.set_awake = Some(false);
                release_at_ms = None;
            }
            if let Some(next_probe) = next_probe_ms
                && now_ms >= next_probe
            {
                next_probe_ms =
                    Some(now_ms.saturating_add(WATCHDOG_PROBE_INTERVAL.as_millis() as i64));
                if self.screen.screen_on && !self.screen.dozing {
                    decision.probe_health = true;
                } else {
                    missed = true;
                }
            }
        }

        if decision.probe_health
            && let Some(last) = self.last_probe_ms
            && now_ms.saturating_sub(last) < HEALTH_PROBE_THROTTLE.as_millis() as i64
        {
            decision.probe_health = false;
        }

        decision.next_release_at_ms = release_at_ms;
        decision.next_probe_at_ms = next_probe_ms;
        decision.next_missed = missed;
        decision
    }

    /// Commits policy bookkeeping after all side effects succeeded.
    /// Returns `true` if `networkSsid` or `networkTransport` changed.
    pub fn commit(
        &mut self,
        event: Option<&PlatformEvent>,
        decision: &PlatformDecision,
        now_ms: i64,
    ) -> bool {
        self.release_at_ms = decision.next_release_at_ms;
        self.next_probe_ms = decision.next_probe_at_ms;
        self.missed = decision.next_missed;

        let mut meta_changed = false;
        if let Some(ev) = event {
            match ev.kind {
                PlatformEventKind::Network => {
                    if self.network.ssid != ev.ssid || self.network.transport != ev.transport {
                        meta_changed = true;
                    }
                    self.network = ev.clone();
                }
                PlatformEventKind::Screen => {
                    self.screen = ev.clone();
                }
                PlatformEventKind::Service | PlatformEventKind::Revoked => {}
            }
        }
        if decision.reset_network {
            self.last_reset_ms = Some(now_ms);
        }
        if decision.probe_health {
            self.last_probe_ms = Some(now_ms);
            self.missed = false;
            self.next_probe_ms =
                Some(now_ms.saturating_add(WATCHDOG_PROBE_INTERVAL.as_millis() as i64));
        }
        meta_changed
    }
}

/// Checks whether a sealed plan payload excludes the current `(ssid, transport)`
/// via `excludeSSIDs` or `suspendRules`.
pub fn plan_excluded_raw(payload_json: &str, ssid: Option<&str>, transport: Option<&str>) -> bool {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct SuspendRule {
        #[serde(default)]
        transport: String,
        #[serde(default)]
        ssid: String,
    }
    #[derive(Deserialize)]
    struct Parsed {
        #[serde(default, rename = "excludeSSIDs")]
        exclude_ssids: Vec<String>,
        #[serde(default, rename = "suspendRules")]
        suspend_rules: Vec<SuspendRule>,
    }

    let Ok(parsed) = serde_json::from_str::<Parsed>(payload_json) else {
        return false;
    };
    let ssid_str = ssid.unwrap_or("");
    let transport_str = transport.unwrap_or("");

    if !ssid_str.is_empty() && parsed.exclude_ssids.iter().any(|entry| entry == ssid_str) {
        return true;
    }
    for rule in &parsed.suspend_rules {
        if !rule.transport.is_empty() && rule.transport != "any" && rule.transport != transport_str
        {
            continue;
        }
        if !rule.ssid.is_empty() && rule.ssid != ssid_str {
            continue;
        }
        if rule.transport == "any"
            && rule.ssid.is_empty()
            && (transport_str.is_empty() || transport_str == "none")
        {
            continue;
        }
        return true;
    }
    false
}
