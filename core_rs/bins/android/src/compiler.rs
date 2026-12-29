//! Android-aware profile compiler wrapping pure [`DefaultProfileCompiler`].
//!
//! Resolves dynamic Android inputs before invoking the pure compiler:
//! - On-disk cached `tun.{include,exclude}-package-{url,file}` lists (downloaded
//!   at most once per `(profileId, url)` and usable offline across restarts/recovery).
//! - On-demand `packages.list` host inventory via [`AndroidPlatformBroker`].
//! - On-disk cached remote resolver lists for StormDNS / Soar.
//! - Isolated `:validator` verification (`engine.validate`) of compiled configs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use flclashm_compiler::{
    CompileCapabilities, CompileInput, CompilerError, DefaultProfileCompiler, ProfileCompiler,
    RawProfile, RuntimePlan, SecurityPolicy, md5_hex,
};
use flclashm_coordinator::{AsyncPlanCompiler, CancellationToken};
use flclashm_service::{HttpClient, HttpRequest};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::broker::AndroidPlatformBroker;

const ACCESS_CONTROL_SETTING_KEY: &str = "vpn.access-control";
const MAX_LIST_BYTES: usize = 4 << 20;
const LIST_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const LIST_BG_REFRESH_TIMEOUT: Duration = Duration::from_secs(20);
const LIST_REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(15 * 60);
const PLATFORM_CALL_TIMEOUT: Duration = Duration::from_secs(60);

static VALIDATION_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct PreparedExternalInputs {
    installed_packages: Option<Vec<String>>,
    package_lists: Option<BTreeMap<String, String>>,
    remote_lists: BTreeMap<String, String>,
}

/// Full Android compiler bridge implementing both [`ProfileCompiler`] and [`AsyncPlanCompiler`].
pub struct AndroidProfileCompiler {
    home_dir: PathBuf,
    profiles_dir: PathBuf,
    self_packages: Vec<String>,
    port_offset: i32,
    service_key: [u8; 32],
    user_agent: String,
    http_client: Arc<dyn HttpClient>,
    broker: Arc<AndroidPlatformBroker>,
    rt: tokio::runtime::Handle,
    validate_via_host: bool,
    refresh_attempts: Arc<Mutex<HashMap<PathBuf, Instant>>>,
    compile_gate: Arc<tokio::sync::Mutex<()>>,
}

impl AndroidProfileCompiler {
    #[allow(
        clippy::too_many_arguments,
        reason = "composition root wires all Android compiler dependencies explicitly"
    )]
    pub fn new(
        home_dir: PathBuf,
        profiles_dir: PathBuf,
        self_packages: Vec<String>,
        port_offset: i32,
        service_key: [u8; 32],
        user_agent: String,
        http_client: Arc<dyn HttpClient>,
        broker: Arc<AndroidPlatformBroker>,
        rt: tokio::runtime::Handle,
        validate_via_host: bool,
    ) -> Self {
        Self {
            home_dir,
            profiles_dir,
            self_packages,
            port_offset,
            service_key,
            user_agent,
            http_client,
            broker,
            rt,
            validate_via_host,
            refresh_attempts: Arc::new(Mutex::new(HashMap::new())),
            compile_gate: Default::default(),
        }
    }

    fn with_shared_refresh_state(&self) -> Self {
        Self {
            home_dir: self.home_dir.clone(),
            profiles_dir: self.profiles_dir.clone(),
            self_packages: self.self_packages.clone(),
            port_offset: self.port_offset,
            service_key: self.service_key,
            user_agent: self.user_agent.clone(),
            http_client: Arc::clone(&self.http_client),
            broker: Arc::clone(&self.broker),
            rt: self.rt.clone(),
            validate_via_host: self.validate_via_host,
            refresh_attempts: Arc::clone(&self.refresh_attempts),
            compile_gate: self.compile_gate.clone(),
        }
    }

    /// Validates raw YAML profile text using the full compiler + isolated `:validator` host.
    ///
    /// Preserves raw YAML error prefixes (`"yaml: ..."`) and engine validation errors
    /// (`"missing-outbound"`, etc.) required by the Android E2E contract.
    pub fn validate_source(&self, source: &str) -> Result<(), String> {
        let _ = flclashm_service::codec::parse_profile_yaml(source)?;
        let input = CompileInput {
            version: 1,
            catalog_revision: 0,
            profile: Some(RawProfile {
                id: "validation".to_owned(),
                revision: 1,
                text: source.to_owned(),
                metadata: Map::new(),
                source_missing: false,
            }),
            profiles: BTreeMap::new(),
            settings: Map::new(),
            authoring: None,
            capabilities: CompileCapabilities {
                platform: "android".to_owned(),
                self_packages: self.self_packages.clone(),
            },
        };
        self.compile_sync(&input, 1, None)
            .map(|_| ())
            .map_err(unwrap_compiler_error)
    }

    /// Validates a single compiled Clash proxy config map through `:validator`.
    pub fn validate_compiled_config(&self, config: &Value) -> Result<(), String> {
        self.validate_through_host_sync(config, None)
    }

    fn compile_sync(
        &self,
        input: &CompileInput,
        generation: u64,
        cancel: Option<&CancellationToken>,
    ) -> Result<Arc<RuntimePlan>, CompilerError> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(CompilerError::ValidationFailed("cancelled".to_owned()));
        }
        let prepared = self.prepare_external_inputs(input, cancel)?;

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(CompilerError::ValidationFailed("cancelled".to_owned()));
        }

        let mut compiler = DefaultProfileCompiler::new(SecurityPolicy)
            .with_home_dir(self.home_dir.to_string_lossy().into_owned())
            .with_profiles_dir(self.profiles_dir.to_string_lossy().into_owned())
            .with_port_offset(self.port_offset)
            .with_service_key(self.service_key);

        if let Some(packages) = prepared.installed_packages {
            compiler = compiler.with_installed_packages(packages);
        }
        if let Some(lists) = prepared.package_lists {
            compiler = compiler.with_package_lists(lists);
        }
        if !prepared.remote_lists.is_empty() {
            compiler = compiler.with_remote_lists(prepared.remote_lists);
        }

        let plan = compiler.compile(input, generation)?;

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(CompilerError::ValidationFailed("cancelled".to_owned()));
        }

        if self.validate_via_host {
            let payload: Value = serde_json::from_str(plan.payload_json())
                .map_err(|err| CompilerError::InvalidJson(err.to_string()))?;
            if let Some(config) = payload.get("config") {
                self.validate_through_host_sync(config, cancel)
                    .map_err(CompilerError::ValidationFailed)?;
            }
        }

        Ok(plan)
    }

    fn prepare_external_inputs(
        &self,
        input: &CompileInput,
        cancel: Option<&CancellationToken>,
    ) -> Result<PreparedExternalInputs, CompilerError> {
        let mut prepared = PreparedExternalInputs::default();

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(CompilerError::ValidationFailed("cancelled".to_owned()));
        }

        let Some(profile) = &input.profile else {
            return Ok(prepared);
        };
        let is_custom = profile
            .metadata
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t == "custom");
        if is_custom || profile.source_missing || profile.text.trim().is_empty() {
            return Ok(prepared);
        }

        let Ok(parsed) = flclashm_service::codec::parse_profile_yaml(&profile.text) else {
            // Let DefaultProfileCompiler emit the exact canonical YAML error.
            return Ok(prepared);
        };

        if input.capabilities.platform == "android"
            && !owns_setting(&input.settings, ACCESS_CONTROL_SETTING_KEY)
            && let Some(tun) = parsed.get("tun").and_then(Value::as_object)
        {
            let (urls, needs_inventory) = inspect_tun_packages(tun);
            if !urls.is_empty() {
                let mut map = BTreeMap::new();
                for url in &urls {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(CompilerError::ValidationFailed("cancelled".to_owned()));
                    }
                    let body = self
                        .read_or_fetch_cached_list("package-lists", &profile.id, url, cancel)
                        .map_err(CompilerError::ValidationFailed)?;
                    map.insert(format!("{}:{url}", profile.id), body.clone());
                    map.insert(url.clone(), body);
                }
                prepared.package_lists = Some(map);
            }
            if needs_inventory {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(CompilerError::ValidationFailed("cancelled".to_owned()));
                }
                let val = self
                    .broker
                    .call_sync_cancellable(
                        &self.rt,
                        "packages.list",
                        Value::Null,
                        PLATFORM_CALL_TIMEOUT,
                        cancel.cloned(),
                    )
                    .map_err(CompilerError::ValidationFailed)?;
                let pkgs: Vec<String> = serde_json::from_value(val).map_err(|err| {
                    CompilerError::ValidationFailed(format!("invalid packages.list reply: {err}"))
                })?;
                prepared.installed_packages = Some(pkgs);
            }
        }

        for (kind, url) in collect_remote_resolver_urls(&parsed) {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(CompilerError::ValidationFailed("cancelled".to_owned()));
            }
            if let Ok(body) = self.read_or_fetch_cached_list("resolver-lists", &kind, &url, cancel)
            {
                prepared
                    .remote_lists
                    .insert(format!("{kind}:{url}"), body.clone());
                prepared.remote_lists.insert(url, body);
            }
        }

        Ok(prepared)
    }

    fn read_or_fetch_cached_list(
        &self,
        subdir: &str,
        scope: &str,
        address: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, String> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err("cancelled".to_owned());
        }

        let dir = self.profiles_dir.join(subdir);
        // Package-list URLs identify the same list across temporary validation IDs and
        // persisted profile IDs (matching Go `PackageListCache.Read`), so key them by URL.
        let key_input = if subdir == "package-lists" {
            address.to_owned()
        } else {
            format!("{scope}\n{address}")
        };
        let key_hex = hex::encode(Sha256::digest(key_input.as_bytes()));
        let path = dir.join(format!("{key_hex}.list"));
        if let Some(cached) = read_bounded_utf8_file(&path, MAX_LIST_BYTES) {
            self.schedule_background_refresh(path, address);
            return Ok(cached);
        }

        // Reuse existing Go package-list cache (`profiles/providers/<profile>/packages/<md5(url)>`)
        // immediately so migrated profiles work offline, and refresh in background with rate limiting.
        if subdir == "package-lists"
            && let Some((legacy_path, cached)) =
                read_legacy_go_package_list_cache(&self.profiles_dir, scope, address)
        {
            self.schedule_background_refresh(legacy_path, address);
            return Ok(cached);
        }

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err("cancelled".to_owned());
        }

        let mut headers = BTreeMap::new();
        if !self.user_agent.is_empty() {
            headers.insert("User-Agent".to_owned(), self.user_agent.clone());
        }
        let req = HttpRequest {
            url: address.to_owned(),
            headers,
            timeout: LIST_FETCH_TIMEOUT,
            max_body_bytes: MAX_LIST_BYTES,
        };
        let resp = if let Some(token) = cancel {
            let cancel_flag = Arc::new(AtomicBool::new(token.is_cancelled()));
            let watcher_flag = Arc::clone(&cancel_flag);
            let watcher_token = token.clone();
            let watcher = self.rt.spawn(async move {
                watcher_token.cancelled().await;
                watcher_flag.store(true, Ordering::SeqCst);
            });
            let res = self.http_client.get_cancellable(&req, Some(cancel_flag));
            watcher.abort();
            res.map_err(|err| match err {
                flclashm_service::HttpError::Cancelled => "cancelled".to_owned(),
                other => format!("download list {address}: {other}"),
            })?
        } else {
            self.http_client
                .get(&req)
                .map_err(|err| format!("download list {address}: {err}"))?
        };
        if !(200..300).contains(&resp.status) {
            return Err(format!("download list {address}: HTTP {}", resp.status));
        }
        let body = String::from_utf8_lossy(&resp.body).into_owned();

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err("cancelled".to_owned());
        }

        write_cached_list_atomic(&path, &body);
        if let Ok(mut attempts) = self.refresh_attempts.lock() {
            attempts.insert(path, Instant::now());
        }
        Ok(body)
    }

    /// Triggers a rate-limited (at most once per 15 minutes per cache file) background HTTP
    /// refresh for a cached package/resolver list without stalling offline compilation.
    fn schedule_background_refresh(&self, target_path: PathBuf, address: &str) {
        let now = Instant::now();
        {
            let mut attempts = self
                .refresh_attempts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if attempts.get(&target_path).is_some_and(|prev| {
                now.saturating_duration_since(*prev) < LIST_REFRESH_MIN_INTERVAL
            }) {
                return;
            }
            attempts.insert(target_path.clone(), now);
        }

        let client = Arc::clone(&self.http_client);
        let url = address.to_owned();
        let user_agent = self.user_agent.clone();
        self.rt.spawn_blocking(move || {
            let mut headers = BTreeMap::new();
            if !user_agent.is_empty() {
                headers.insert("User-Agent".to_owned(), user_agent);
            }
            let req = HttpRequest {
                url,
                headers,
                timeout: LIST_BG_REFRESH_TIMEOUT,
                max_body_bytes: MAX_LIST_BYTES,
            };
            if let Ok(resp) = client.get(&req)
                && (200..300).contains(&resp.status)
            {
                let body = String::from_utf8_lossy(&resp.body);
                write_cached_list_atomic(&target_path, &body);
            }
        });
    }

    fn validate_through_host_sync(
        &self,
        config: &Value,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), String> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err("cancelled".to_owned());
        }

        let root = self.home_dir.join("backend").join("validation");
        fs::create_dir_all(&root).map_err(|err| format!("create validation dir: {err}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o700));
        }

        let encoded =
            serde_json::to_vec(config).map_err(|err| format!("encode validation config: {err}"))?;

        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let (path, mut file) = {
            let mut created = None;
            let mut last_err = None;
            for _ in 0..64 {
                let seq = VALIDATION_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
                let candidate = root.join(format!("config-{}-{seq}.json", std::process::id()));
                match opts.open(&candidate) {
                    Ok(f) => {
                        created = Some((candidate, f));
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                        last_err = Some(err);
                    }
                    Err(err) => return Err(err.to_string()),
                }
            }
            match created {
                Some(pair) => pair,
                None => {
                    return Err(last_err
                        .map(|err| err.to_string())
                        .unwrap_or_else(|| "exhausted validation file names".to_owned()));
                }
            }
        };
        let write_res = (|| -> Result<(), String> {
            file.write_all(&encoded).map_err(|err| err.to_string())?;
            file.sync_all().map_err(|err| err.to_string())?;
            Ok(())
        })();
        drop(file);
        if let Err(err) = write_res {
            let _ = fs::remove_file(&path);
            return Err(err);
        }

        let result = self.broker.call_sync_cancellable(
            &self.rt,
            "engine.validate",
            json!({ "path": path.to_string_lossy() }),
            PLATFORM_CALL_TIMEOUT,
            cancel.cloned(),
        );
        let _ = fs::remove_file(&path);
        result.map(|_| ())
    }
}

impl ProfileCompiler for AndroidProfileCompiler {
    fn compile(
        &self,
        input: &CompileInput,
        generation: u64,
    ) -> Result<Arc<RuntimePlan>, CompilerError> {
        self.compile_sync(input, generation, None)
    }
}

#[async_trait]
impl AsyncPlanCompiler for AndroidProfileCompiler {
    async fn compile_plan(
        &self,
        input: &Value,
        generation: u64,
        cancel: CancellationToken,
    ) -> Result<Arc<RuntimePlan>, CompilerError> {
        if cancel.is_cancelled() {
            return Err(CompilerError::ValidationFailed("cancelled".to_owned()));
        }
        // Stop may supersede an apply while its blocking work is still unwinding.
        // Fence the next compilation without holding the coordinator's command mutex on Stop.
        let permit = self.compile_gate.clone().lock_owned().await;
        let compile_input: CompileInput = if input.is_null() {
            CompileInput::default()
        } else {
            <CompileInput as serde::Deserialize>::deserialize(input)
                .map_err(|err| CompilerError::InvalidJson(err.to_string()))?
        };

        let worker = self.with_shared_refresh_state();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            worker.compile_sync(&compile_input, generation, Some(&cancel))
        })
        .await
        .map_err(|err| CompilerError::ValidationFailed(err.to_string()))?
    }
}

fn write_cached_list_atomic(path: &Path, body: &str) {
    let Some(dir) = path.parent() else {
        return;
    };
    let _ = fs::create_dir_all(dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let stem = path.file_name().and_then(|n| n.to_str()).unwrap_or("list");
    let mut opts = fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut created = None;
    for _ in 0..64 {
        let candidate = dir.join(format!(
            ".{stem}.{}.{}.tmp",
            std::process::id(),
            VALIDATION_FILE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        match opts.open(&candidate) {
            Ok(f) => {
                created = Some((candidate, f));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return,
        }
    }
    let Some((tmp, mut file)) = created else {
        return;
    };
    if file.write_all(body.as_bytes()).is_ok() && file.sync_all().is_ok() {
        drop(file);
        let _ = fs::rename(&tmp, path);
    } else {
        drop(file);
        let _ = fs::remove_file(&tmp);
    }
}

fn is_safe_cache_scope(scope: &str) -> bool {
    !scope.is_empty()
        && scope != "validation"
        && scope != "."
        && scope != ".."
        && !scope
            .chars()
            .any(|c| matches!(c, '/' | '\\' | '\0' | '\r' | '\n'))
}

/// Reads an existing Go package-list cache entry (`profiles/providers/<profile>/packages/<md5(url)>`),
/// preferring the exact profile scope (excluding synthetic `"validation"`) and falling back to any
/// sibling profile's cached copy of the same URL (matching Go `PackageListCache.Resolve`).
fn read_legacy_go_package_list_cache(
    profiles_dir: &Path,
    scope: &str,
    address: &str,
) -> Option<(PathBuf, String)> {
    let md5_name = md5_hex(address.as_bytes());
    let providers_dir = profiles_dir.join("providers");
    let canonical_providers = fs::canonicalize(&providers_dir).ok()?;

    if is_safe_cache_scope(scope) {
        let exact = providers_dir.join(scope).join("packages").join(&md5_name);
        if let Ok(canonical_exact) = fs::canonicalize(&exact)
            && canonical_exact.starts_with(&canonical_providers)
            && let Some(body) = read_bounded_utf8_file(&canonical_exact, MAX_LIST_BYTES)
        {
            return Some((canonical_exact, body));
        }
    }

    if let Ok(entries) = fs::read_dir(&canonical_providers) {
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            if dir.file_name().and_then(|n| n.to_str()) == Some("validation") {
                continue;
            }
            let candidate = dir.join("packages").join(&md5_name);
            if let Ok(canonical_candidate) = fs::canonicalize(&candidate)
                && canonical_candidate.starts_with(&canonical_providers)
                && let Some(body) = read_bounded_utf8_file(&canonical_candidate, MAX_LIST_BYTES)
            {
                return Some((canonical_candidate, body));
            }
        }
    }
    None
}

fn read_bounded_utf8_file(path: &Path, limit: usize) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return None;
    }
    let raw = fs::read(path).ok()?;
    if raw.len() > limit {
        return None;
    }
    Some(String::from_utf8_lossy(&raw).into_owned())
}

/// Strips the generic `"profile validation failed: "` wrapper so raw YAML/engine
/// diagnostics (such as `"yaml: ..."` or `"missing-outbound"`) surface directly.
pub(crate) fn unwrap_compiler_error(err: CompilerError) -> String {
    match err {
        CompilerError::ValidationFailed(msg) => msg,
        other => other.to_string(),
    }
}

fn owns_setting(settings: &Map<String, Value>, key: &str) -> bool {
    settings
        .get("appSetting")
        .and_then(Value::as_object)
        .and_then(|app| app.get("ownedSettings"))
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(key)))
}

fn is_http_url(raw: &str) -> bool {
    Url::parse(raw.trim()).is_ok_and(|u| {
        u.host_str().is_some_and(|h| !h.is_empty()) && matches!(u.scheme(), "http" | "https")
    })
}

fn inspect_tun_packages(tun: &Map<String, Value>) -> (Vec<String>, bool) {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let mut needs_inventory = false;

    for mode in ["include", "exclude"] {
        if let Some(inline) = tun.get(&format!("{mode}-package")) {
            let items: Vec<&Value> = match inline {
                Value::Array(arr) => arr.iter().collect(),
                Value::Null => Vec::new(),
                other => vec![other],
            };
            for item in items {
                if let Some(s) = item.as_str() {
                    let p = s.trim().trim_start_matches('!').trim();
                    if p.contains('*')
                        || p.starts_with("re:")
                        || p.starts_with("regex:")
                        || p.starts_with("regexp:")
                    {
                        needs_inventory = true;
                    }
                }
            }
        }
        for kind in ["file", "url"] {
            let Some(raw) = tun.get(&format!("{mode}-package-{kind}")) else {
                continue;
            };
            if raw.is_null() {
                continue;
            }
            needs_inventory = true;
            let items: Vec<&Value> = match raw {
                Value::Array(arr) => arr.iter().collect(),
                other => vec![other],
            };
            for item in items {
                let candidate = if let Some(s) = item.as_str() {
                    Some(s.trim().to_owned())
                } else if let Some(obj) = item.as_object() {
                    obj.get("url")
                        .and_then(Value::as_str)
                        .or_else(|| obj.get("path").and_then(Value::as_str))
                        .map(|s| s.trim().to_owned())
                } else {
                    None
                };
                if let Some(addr) = candidate
                    && is_http_url(&addr)
                    && seen.insert(addr.clone())
                {
                    urls.push(addr);
                }
            }
        }
    }

    (urls, needs_inventory)
}

fn collect_remote_resolver_urls(parsed: &Map<String, Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Some(proxies) = parsed.get("proxies").and_then(Value::as_array) else {
        return out;
    };
    for item in proxies {
        let Some(proxy) = item.as_object() else {
            continue;
        };
        let Some(kind) = proxy.get("type").and_then(Value::as_str) else {
            continue;
        };
        let kind_lower = kind.trim().to_ascii_lowercase();
        if kind_lower != "stormdns" && kind_lower != "soar" {
            continue;
        }
        let Some(resolvers) = proxy.get("resolvers") else {
            continue;
        };
        let items: Vec<&Value> = match resolvers {
            Value::Array(arr) => arr.iter().collect(),
            Value::String(_) => vec![resolvers],
            _ => Vec::new(),
        };
        for r in items {
            if let Some(s) = r.as_str() {
                let trimmed = s.trim();
                if is_http_url(trimmed) && seen.insert((kind_lower.clone(), trimmed.to_owned())) {
                    out.push((kind_lower.clone(), trimmed.to_owned()));
                }
            }
        }
    }
    out
}

/// Validates a staged config file inside `<home>/backend/validation/config-*`
/// without requiring `backend.open` (used by the isolated `:validator` process).
pub async fn validate_isolated_file(home: &Path, path: &Path) -> String {
    const MAX_VALIDATION_BYTES: u64 = 32 << 20;

    let root = match fs::canonicalize(home.join("backend").join("validation")) {
        Ok(dir) => dir,
        Err(err) => return err.to_string(),
    };
    let canonical = match fs::canonicalize(path) {
        Ok(p) => p,
        Err(err) => return err.to_string(),
    };
    let file_name = canonical.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if canonical.parent() != Some(root.as_path()) || !file_name.starts_with("config-") {
        return "invalid validation path".to_owned();
    }
    let meta = match fs::metadata(&canonical) {
        Ok(m) => m,
        Err(err) => return err.to_string(),
    };
    if !meta.is_file() {
        return "invalid validation path".to_owned();
    }
    if meta.len() > MAX_VALIDATION_BYTES {
        return "configuration too large".to_owned();
    }

    match flclashm_engine::ConcordEngineAdapter::validate_config_file(Some(home), &canonical).await
    {
        Ok(None) => String::new(),
        Ok(Some(issue)) => issue,
        Err(err) => err.to_string(),
    }
}
