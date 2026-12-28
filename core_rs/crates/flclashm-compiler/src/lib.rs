//! Pure profile compiler, security policy, and immutable [`RuntimePlan`] sealing.
//!
//! This crate has no network or filesystem dependencies: it transforms raw
//! profiles, settings, and platform capabilities into a sealed, digest-verified
//! [`RuntimePlan`] shared across backend boundaries via [`Arc`].

mod authoring;
mod chains;
mod cli;
mod crypto;
mod defaults;
mod isolation;
mod netpolicy;
pub use netpolicy::{is_public_ip, validate_public_url};
mod nodes;
mod overrides;
mod packages;
mod resolvers;
mod schema;
mod script;
mod yaml;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use flclashm_api::{ErrorCode, PLAN_VERSION};
use flclashm_platform::PlatformHost;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::authoring::{authored_rules, authored_script, custom_config, inject_rule_providers};
use crate::chains::{apply_authored_proxy_chains, authored_proxy_chains};
pub use crate::crypto::md5_hex;
use crate::crypto::sha256_hex;
use crate::defaults::{
    bypass_private_routes, default_bypass_domains, default_patch, default_patch_policy_order,
    join_posix_path, list_cloned, merge_objects, merge_patch, number_f64, object_cloned,
    ordered_object, owns_setting, split_values, sprint_value, text,
};
use crate::isolation::{has_explicit_app_access_rules, resolve_app_isolation};
use crate::nodes::{ExternalCompileOptions, compile_external_nodes, effective_user_doh};
use crate::overrides::{apply_key_overrides, merge_section, override_keys};
use crate::packages::{ACCESS_CONTROL_SETTING_KEY, split_packages, strip_package_rules};
use crate::script::evaluate_profile_script;
use crate::yaml::parse_profile;

/// Current security policy schema version stamped into sealed runtime plans.
pub const RUNTIME_SECURITY_VERSION: u32 = 4;

/// Supported external transport kinds (always run outside the core engine).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportKind {
    Byedpi,
    Olcrtc,
    Qwdtt,
    Stormdns,
    Soar,
    Naiveproxy,
}

impl TransportKind {
    /// All 6 supported external transport kinds.
    pub const ALL: [Self; 6] = [
        Self::Byedpi,
        Self::Olcrtc,
        Self::Qwdtt,
        Self::Stormdns,
        Self::Soar,
        Self::Naiveproxy,
    ];

    /// Wire identifier matching Go `NodePlan.Type` and `capabilities.transports`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Byedpi => "byedpi",
            Self::Olcrtc => "olcrtc",
            Self::Qwdtt => "qwdtt",
            Self::Stormdns => "stormdns",
            Self::Soar => "soar",
            Self::Naiveproxy => "naiveproxy",
        }
    }

    /// Human-readable transport name matching Go `NodeDisplayType`.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Byedpi => "ByeDPI",
            Self::Olcrtc => "OlcRTC",
            Self::Qwdtt => "qWDTT",
            Self::Stormdns => "StormDNS",
            Self::Soar => "Soar",
            Self::Naiveproxy => "NaiveProxy",
        }
    }
}

/// Compiler-owned external transport specification embedded in a [`RuntimePlan`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransportSpec {
    pub node_id: String,
    #[serde(rename = "type")]
    pub kind: TransportKind,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub udp: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub always_on: bool,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub files: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub metadata: BTreeMap<String, String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// Uncompiled profile source and metadata passed into [`ProfileCompiler`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawProfile {
    pub id: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub metadata: Map<String, Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub source_missing: bool,
}

/// Pure host capabilities extracted from a [`PlatformHost`] before compilation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileCapabilities {
    pub platform: String,
    #[serde(default)]
    pub self_packages: Vec<String>,
}

impl CompileCapabilities {
    /// Captures pure capability data from a [`PlatformHost`].
    pub fn from_host(host: &dyn PlatformHost) -> Self {
        Self {
            platform: host.platform_name().to_owned(),
            self_packages: host.self_packages().to_vec(),
        }
    }
}

/// Complete, self-contained compilation input (source data only, never an executable plan).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompileInput {
    pub version: u32,
    #[serde(default)]
    pub catalog_revision: u64,
    #[serde(default)]
    pub profile: Option<RawProfile>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, RawProfile>,
    #[serde(default)]
    pub settings: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authoring: Option<Value>,
    #[serde(default)]
    pub capabilities: CompileCapabilities,
}

impl Default for CompileInput {
    fn default() -> Self {
        Self {
            version: 1,
            catalog_revision: 0,
            profile: None,
            profiles: BTreeMap::new(),
            settings: Map::new(),
            authoring: None,
            capabilities: CompileCapabilities::default(),
        }
    }
}

/// Errors produced during profile compilation, policy enforcement, or plan restoration.
#[derive(Debug, Error)]
pub enum CompilerError {
    #[error("unsupported preparation input version: {0}")]
    UnsupportedInputVersion(u32),

    #[error("plan generation must be positive")]
    InvalidGeneration,

    #[error("unsupported plan version: {0}")]
    UnsupportedPlanVersion(u32),

    #[error("plan digest mismatch (expected {expected}, actual {actual})")]
    DigestMismatch { expected: String, actual: String },

    #[error("invalid JSON document: {0}")]
    InvalidJson(String),

    #[error("expected JSON object")]
    ExpectedJsonObject,

    #[error("profile source is unavailable for profile {0}")]
    MissingProfileSource(String),

    #[error("security policy violation: {0}")]
    SecurityViolation(String),

    #[error("profile validation failed: {0}")]
    ValidationFailed(String),
}

impl CompilerError {
    /// Stable API v1 [`ErrorCode`] classification matching Go `backend.ErrorCode`.
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::UnsupportedInputVersion(_)
            | Self::InvalidJson(_)
            | Self::ExpectedJsonObject
            | Self::MissingProfileSource(_)
            | Self::SecurityViolation(_)
            | Self::ValidationFailed(_) => ErrorCode::ProfileInvalid,
            Self::InvalidGeneration
            | Self::UnsupportedPlanVersion(_)
            | Self::DigestMismatch { .. } => ErrorCode::Failed,
        }
    }
}

/// Backend security policy applied before engine validation and plan sealing.
#[derive(Clone, Copy, Debug, Default)]
pub struct SecurityPolicy;

impl SecurityPolicy {
    /// Looks up a namespaced provider header (`flclashm-<suffix>` takes precedence
    /// over `flclashx-<suffix>`), mirroring Go `profiles.ProviderHeader`.
    pub fn provider_header<'a>(
        headers: &'a BTreeMap<String, String>,
        suffix: &str,
    ) -> Option<&'a str> {
        let modern = format!("flclashm-{suffix}");
        if let Some((_, value)) = headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(&modern))
        {
            return Some(value.as_str());
        }
        let legacy = format!("flclashx-{suffix}");
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(&legacy))
            .map(|(_, value)| value.as_str())
    }

    /// Checks whether provider headers enable a special flag (`onlytun`, `noglobal`,
    /// `androidsecure`), matching Go `profiles.ProviderSpecial`.
    ///
    /// When `flclashm-special` or `flclashx-special` is present (even if empty),
    /// only that combined header is inspected; otherwise standalone legacy flags
    /// (`globalmode=false` for `noglobal`, `<flag>=true` for others) are checked.
    pub fn has_provider_special(headers: &BTreeMap<String, String>, flag: &str) -> bool {
        if let Some(combined) = Self::provider_header(headers, "special") {
            return combined
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case(flag));
        }
        if flag.eq_ignore_ascii_case("noglobal") {
            return Self::provider_header(headers, "globalmode")
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("false"));
        }
        Self::provider_header(headers, flag)
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
    }

    /// Enforces VPN security constraints for the target platform.
    pub fn apply_vpn(
        &self,
        vpn: &mut Map<String, Value>,
        headers: &BTreeMap<String, String>,
        capabilities: &CompileCapabilities,
    ) {
        if capabilities.platform == "android" && Self::has_provider_special(headers, "onlytun") {
            vpn.insert("systemProxy".to_owned(), Value::Bool(false));
        }
    }

    /// Enforces clash patch security constraints (`noglobal`, `androidsecure`).
    pub fn apply_patch(
        &self,
        patch: &mut Map<String, Value>,
        headers: &BTreeMap<String, String>,
        capabilities: &CompileCapabilities,
    ) {
        if Self::has_provider_special(headers, "noglobal")
            && patch
                .get("mode")
                .and_then(Value::as_str)
                .is_some_and(|mode| mode.eq_ignore_ascii_case("global"))
        {
            patch.insert("mode".to_owned(), Value::String("rule".to_owned()));
        }
        if capabilities.platform == "android"
            && Self::has_provider_special(headers, "androidsecure")
        {
            patch.insert("mixed-port".to_owned(), Value::from(0));
        }
    }

    /// Ensures the host application's own package names are bypassed on Android
    /// so backend sockets cannot loop into the TUN interface, mirroring Go `selfBypass`.
    pub fn enforce_self_bypass(
        &self,
        access_control: &mut Map<String, Value>,
        capabilities: &CompileCapabilities,
    ) {
        if capabilities.platform != "android" {
            return;
        }
        let default_self = [
            "com.makriq.flclash".to_owned(),
            "com.makriq.flclash.dev".to_owned(),
        ];
        let self_packages: &[String] = if capabilities.self_packages.is_empty() {
            &default_self
        } else {
            &capabilities.self_packages
        };
        let self_values: Vec<Value> = self_packages.iter().cloned().map(Value::String).collect();

        if access_control.get("enable").and_then(Value::as_bool) != Some(true) {
            access_control.insert("enable".to_owned(), Value::Bool(true));
            access_control.insert(
                "mode".to_owned(),
                Value::String("rejectSelected".to_owned()),
            );
            access_control.insert("rejectList".to_owned(), Value::Array(self_values));
            return;
        }

        if access_control.get("mode").and_then(Value::as_str) == Some("acceptSelected") {
            let accepted: Vec<Value> = access_control
                .get("acceptList")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|item| {
                    item.as_str()
                        .is_none_or(|pkg| !self_packages.iter().any(|s| s == pkg))
                })
                .collect();
            let is_empty = accepted.is_empty();
            access_control.insert("acceptList".to_owned(), Value::Array(accepted));
            if is_empty {
                access_control.insert(
                    "mode".to_owned(),
                    Value::String("rejectSelected".to_owned()),
                );
                access_control.insert("rejectList".to_owned(), Value::Array(self_values));
            }
            return;
        }

        let mut rejected = access_control
            .get("rejectList")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for self_pkg in self_packages {
            if !rejected.iter().any(|item| item.as_str() == Some(self_pkg)) {
                rejected.push(Value::String(self_pkg.clone()));
            }
        }
        if access_control
            .get("mode")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            access_control.insert(
                "mode".to_owned(),
                Value::String("rejectSelected".to_owned()),
            );
        }
        access_control.insert("rejectList".to_owned(), Value::Array(rejected));
    }
}

mod raw_json_payload {
    use serde::ser::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};
    use serde_json::value::RawValue;

    pub fn serialize<S: Serializer>(payload: &str, serializer: S) -> Result<S::Ok, S::Error> {
        let raw = RawValue::from_string(payload.to_owned()).map_err(S::Error::custom)?;
        serde::Serialize::serialize(raw.as_ref(), serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        Ok(raw.get().to_owned())
    }
}

/// On-disk / wire representation of a compiled plan prior to digest verification.
///
/// Matches Go `backend.PlanData`, where `payload` is stored as a raw JSON object
/// rather than an escaped JSON string.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanData {
    pub version: u32,
    pub generation: u64,
    pub digest: String,
    #[serde(with = "raw_json_payload")]
    pub payload: String,
}

/// Sealed, immutable runtime plan shared across coordinator, engine, and persistence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimePlan {
    version: u32,
    generation: u64,
    digest: String,
    payload: String,
    transports: Vec<TransportSpec>,
}

impl RuntimePlan {
    /// Seals a JSON object payload into an immutable [`Arc<RuntimePlan>`].
    ///
    /// Top-level object keys are sorted canonically while preserving nested
    /// dictionary order (matching Go `backend.NewRuntimePlan`). External
    /// `transports` are synchronized with the sealed `nodes` member so the
    /// digest covers them and `restore(plan.to_plan_data())` is lossless.
    pub fn seal(
        generation: u64,
        payload: &Value,
        transports: Vec<TransportSpec>,
    ) -> Result<Arc<Self>, CompilerError> {
        if generation == 0 {
            return Err(CompilerError::InvalidGeneration);
        }
        let Some(source_obj) = payload.as_object() else {
            return Err(CompilerError::ExpectedJsonObject);
        };
        let mut object = source_obj.clone();
        let sealed_transports = if !transports.is_empty() {
            let encoded_nodes = serde_json::to_value(&transports)
                .map_err(|err| CompilerError::InvalidJson(err.to_string()))?;
            object.insert("nodes".to_owned(), encoded_nodes);
            transports
        } else if let Some(existing_nodes) = object.get("nodes") {
            if existing_nodes.is_null() {
                Vec::new()
            } else {
                serde_json::from_value::<Vec<TransportSpec>>(existing_nodes.clone())
                    .map_err(|err| CompilerError::InvalidJson(err.to_string()))?
            }
        } else {
            Vec::new()
        };

        let canonical = canonical_top_level_json(&Value::Object(object))?;
        let digest = sha256_hex(canonical.as_bytes());
        Ok(Arc::new(Self {
            version: PLAN_VERSION,
            generation,
            digest,
            payload: canonical,
            transports: sealed_transports,
        }))
    }

    /// Verifies version, canonical JSON shape, and SHA-256 digest before restoring a plan.
    ///
    /// Accepts digests computed by either Rust `serde_json` or legacy Go `encoding/json`
    /// (which HTML-escapes `<`, `>`, `&`, U+2028, U+2029 and compacts raw JSON members verbatim)
    /// so `StorageVersion = 1` plans written by the Go backend restore losslessly on upgrade.
    pub fn restore(data: PlanData) -> Result<Arc<Self>, CompilerError> {
        if data.version != PLAN_VERSION {
            return Err(CompilerError::UnsupportedPlanVersion(data.version));
        }
        if data.generation == 0 {
            return Err(CompilerError::InvalidGeneration);
        }
        let parsed: Value = serde_json::from_str(&data.payload)
            .map_err(|err| CompilerError::InvalidJson(err.to_string()))?;
        let canonical = canonical_top_level_json(&parsed)?;
        let actual = sha256_hex(canonical.as_bytes());
        let verified_payload = if actual == data.digest {
            canonical
        } else {
            let go_escaped = go_escape_json_string(&canonical);
            if sha256_hex(go_escaped.as_bytes()) == data.digest {
                go_escaped
            } else if let Ok(raw_canonical) = compact_top_level_raw_json(&data.payload)
                && sha256_hex(raw_canonical.as_bytes()) == data.digest
            {
                raw_canonical
            } else {
                return Err(CompilerError::DigestMismatch {
                    expected: data.digest,
                    actual,
                });
            }
        };
        let transports = match parsed.get("nodes") {
            None | Some(Value::Null) => Vec::new(),
            Some(nodes) => serde_json::from_value::<Vec<TransportSpec>>(nodes.clone())
                .map_err(|err| CompilerError::InvalidJson(err.to_string()))?,
        };
        Ok(Arc::new(Self {
            version: data.version,
            generation: data.generation,
            digest: data.digest,
            payload: verified_payload,
            transports,
        }))
    }

    /// Returns the plan schema version.
    pub const fn version(&self) -> u32 {
        self.version
    }

    /// Returns the monotonic runtime generation.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns the hex-encoded SHA-256 digest of the canonical payload.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Returns the canonical serialized JSON payload.
    pub fn payload_json(&self) -> &str {
        &self.payload
    }

    /// Returns the compiled external transport specifications.
    pub fn transports(&self) -> &[TransportSpec] {
        &self.transports
    }

    /// Exports an immutable copy suitable for persistence.
    pub fn to_plan_data(&self) -> PlanData {
        PlanData {
            version: self.version,
            generation: self.generation,
            digest: self.digest.clone(),
            payload: self.payload.clone(),
        }
    }
}

fn canonical_top_level_json(value: &Value) -> Result<String, CompilerError> {
    let Some(object) = value.as_object() else {
        return Err(CompilerError::ExpectedJsonObject);
    };
    let mut keys: Vec<&String> = object.keys().collect();
    keys.sort();

    let mut out = String::from("{");
    for (idx, key) in keys.into_iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let encoded_key = serde_json::to_string(key)
            .map_err(|err| CompilerError::InvalidJson(err.to_string()))?;
        let encoded_val = serde_json::to_string(&object[key])
            .map_err(|err| CompilerError::InvalidJson(err.to_string()))?;
        out.push_str(&encoded_key);
        out.push(':');
        out.push_str(&encoded_val);
    }
    out.push('}');
    Ok(out)
}

/// Applies Go `encoding/json.Marshal` HTML escaping (`<`, `>`, `&`, U+2028, U+2029)
/// so `RuntimePlan::restore` verifies legacy Go-sealed `backend-v1.json` digests.
fn go_escape_json_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '<' => out.push_str(r"\u003c"),
            '>' => out.push_str(r"\u003e"),
            '&' => out.push_str(r"\u0026"),
            '\u{2028}' => out.push_str(r"\u2028"),
            '\u{2029}' => out.push_str(r"\u2029"),
            other => out.push(other),
        }
    }
    out
}

/// Canonicalizes top-level JSON object keys while preserving exact raw member bytes
/// (matching Go `canonicalJSON`'s `json.Compact` over `map[string]json.RawMessage`).
fn compact_top_level_raw_json(raw: &str) -> Result<String, CompilerError> {
    use serde_json::value::RawValue;

    let members: BTreeMap<String, Box<RawValue>> =
        serde_json::from_str(raw).map_err(|err| CompilerError::InvalidJson(err.to_string()))?;
    let mut out = String::with_capacity(raw.len());
    out.push('{');
    for (idx, (key, val)) in members.into_iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let encoded_key = serde_json::to_string(&key)
            .map_err(|err| CompilerError::InvalidJson(err.to_string()))?;
        out.push_str(&go_escape_json_string(&encoded_key));
        out.push(':');
        compact_json_raw_slice(val.get(), &mut out);
    }
    out.push('}');
    Ok(out)
}

fn compact_json_raw_slice(input: &str, out: &mut String) {
    let mut in_string = false;
    let mut escaped = false;
    for ch in input.chars() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
            out.push(ch);
        } else if !matches!(ch, ' ' | '\t' | '\r' | '\n') {
            out.push(ch);
        }
    }
}

/// Pure compiler contract transforming [`CompileInput`] into an immutable [`RuntimePlan`].
pub trait ProfileCompiler: Send + Sync {
    /// Compiles raw profile inputs and settings for `generation` without performing I/O.
    fn compile(
        &self,
        input: &CompileInput,
        generation: u64,
    ) -> Result<Arc<RuntimePlan>, CompilerError>;
}

/// Full pure profile compiler implementing YAML normalization, [`SecurityPolicy`],
/// `selfBypass` / `app-isolation`, proxy chains, QuickJS override scripts, and
/// all 6 external transport compilers.
#[derive(Clone, Debug, Default)]
pub struct DefaultProfileCompiler {
    policy: SecurityPolicy,
    home_dir: String,
    profiles_dir: String,
    installed_packages: Option<Vec<String>>,
    port_offset: i32,
    service_key: Option<[u8; 32]>,
    js_timeout: Option<Duration>,
    remote_lists: BTreeMap<String, String>,
    package_lists: Option<BTreeMap<String, String>>,
    builtin_strategies: Vec<String>,
}

impl DefaultProfileCompiler {
    pub const fn new(policy: SecurityPolicy) -> Self {
        Self {
            policy,
            home_dir: String::new(),
            profiles_dir: String::new(),
            installed_packages: None,
            port_offset: 0,
            service_key: None,
            js_timeout: None,
            remote_lists: BTreeMap::new(),
            package_lists: None,
            builtin_strategies: Vec::new(),
        }
    }

    /// Creates a compiler pre-populated with directories from a [`PlatformHost`].
    pub fn from_host(host: &dyn PlatformHost) -> Self {
        let paths = host.paths();
        Self::new(SecurityPolicy)
            .with_home_dir(paths.data_dir.to_string_lossy().into_owned())
            .with_profiles_dir(paths.profiles_dir.to_string_lossy().into_owned())
    }

    pub fn with_home_dir(mut self, dir: impl Into<String>) -> Self {
        self.home_dir = dir.into();
        self
    }

    pub fn with_profiles_dir(mut self, dir: impl Into<String>) -> Self {
        self.profiles_dir = dir.into();
        self
    }

    pub fn with_installed_packages<I, S>(mut self, packages: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.installed_packages = Some(packages.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_port_offset(mut self, offset: i32) -> Self {
        self.port_offset = offset;
        self
    }

    pub fn with_service_key(mut self, key: [u8; 32]) -> Self {
        self.service_key = Some(key);
        self
    }

    pub fn with_js_timeout(mut self, timeout: Duration) -> Self {
        self.js_timeout = Some(timeout);
        self
    }

    pub fn with_remote_lists(mut self, lists: BTreeMap<String, String>) -> Self {
        self.remote_lists = lists;
        self
    }

    pub fn with_package_lists(mut self, lists: BTreeMap<String, String>) -> Self {
        self.package_lists = Some(lists);
        self
    }

    pub fn with_builtin_strategies(mut self, strategies: Vec<String>) -> Self {
        self.builtin_strategies = strategies;
        self
    }
}

impl ProfileCompiler for DefaultProfileCompiler {
    fn compile(
        &self,
        input: &CompileInput,
        generation: u64,
    ) -> Result<Arc<RuntimePlan>, CompilerError> {
        if input.version != 1 {
            return Err(CompilerError::UnsupportedInputVersion(input.version));
        }

        if let Some(profile) = &input.profile {
            let is_custom = text(profile.metadata.get("type")) == "custom";
            if profile.source_missing && !is_custom {
                return Err(CompilerError::MissingProfileSource(profile.id.clone()));
            }
        }

        let settings = &input.settings;
        let mut patch = default_patch();
        let settings_patch = object_cloned(settings.get("patchClashConfig"));
        merge_patch(&mut patch, &settings_patch, "");

        let android = input.capabilities.platform == "android";
        if android && !owns_setting(settings, "clash.mixed-port") {
            patch.insert("mixed-port".to_owned(), Value::from(0));
        }

        let patch_policy_order = settings_patch
            .get("dns")
            .and_then(Value::as_object)
            .and_then(|dns| dns.get("nameserver-policy"))
            .and_then(Value::as_object)
            .map(|policy| policy.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_else(default_patch_policy_order);

        let app = object_cloned(settings.get("appSetting"));
        let override_network =
            app.get("overrideNetworkSettings").and_then(Value::as_bool) == Some(true);
        let test_url = app
            .get("testUrl")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| "https://www.gstatic.com/generate_204".to_owned());

        let mut config = Map::new();
        let mut metadata = Map::new();
        let mut selected = Map::new();
        let mut profile_id = String::new();
        let mut profile_policy_order: Vec<String> = Vec::new();

        if let Some(profile) = &input.profile {
            profile_id.clone_from(&profile.id);
            if profile_id.is_empty()
                || profile_id.contains(['/', '\\', '\0'])
                || profile_id == "."
                || profile_id == ".."
            {
                return Err(CompilerError::ValidationFailed(
                    "invalid profile id".to_owned(),
                ));
            }
            if text(profile.metadata.get("type")) == "custom" {
                config = custom_config(input, &self.profiles_dir)?;
            } else {
                let (parsed_cfg, order) = parse_profile(&profile.text)?;
                config = parsed_cfg;
                profile_policy_order = order;
            }
            metadata = profile.metadata.clone();
            selected = object_cloned(metadata.get("selectedMap"));
        }

        let script = authored_script(input)?;
        if !script.is_empty() {
            if config.get("proxy-providers").is_none_or(Value::is_null) {
                config.insert("proxy-providers".to_owned(), Value::Object(Map::new()));
            }
            config = evaluate_profile_script(&script, &config, self.js_timeout)?;
        }

        if input.profile.is_some() {
            let chains = authored_proxy_chains(input.authoring.as_ref(), &profile_id)?;
            apply_authored_proxy_chains(&mut config, &chains)?;
        }

        if !override_network {
            for key in [
                "ipv6",
                "allow-lan",
                "mixed-port",
                "find-process-mode",
                "tcp-concurrent",
                "unified-delay",
                "log-level",
                "keep-alive-interval",
                "external-controller",
            ] {
                if let Some(value) = config.get(key)
                    && !owns_setting(settings, &format!("clash.{key}"))
                    && valid_provider_hint(key, value)
                {
                    let coerced = match key {
                        "mixed-port" | "keep-alive-interval" => {
                            Value::from(number_f64(Some(value)).unwrap_or(0.0) as i64)
                        }
                        "find-process-mode" => {
                            Value::String(text(Some(value)).to_ascii_lowercase())
                        }
                        "log-level" | "external-controller" => {
                            Value::String(text(Some(value)).trim().to_owned())
                        }
                        _ => value.clone(),
                    };
                    patch.insert(key.to_owned(), coerced);
                }
            }

            let config_tun = object_cloned(config.get("tun"));
            let stack = text(config_tun.get("stack")).to_ascii_lowercase();
            if !owns_setting(settings, "clash.tun.stack")
                && matches!(stack.as_str(), "gvisor" | "system" | "mixed")
            {
                let mut patch_tun = object_cloned(patch.get("tun"));
                patch_tun.insert("stack".to_owned(), Value::String(stack));
                patch.insert("tun".to_owned(), Value::Object(patch_tun));
            }
        }

        let provider_headers = extract_provider_headers(&metadata);
        self.policy
            .apply_patch(&mut patch, &provider_headers, &input.capabilities);

        let mut diagnostics: Vec<String> = Vec::new();
        let mut app_isolation = resolve_app_isolation(
            &mut config,
            &mut patch,
            settings,
            override_network,
            &input.capabilities.platform,
        )?;

        let mut tun = object_cloned(patch.get("tun"));
        let network_props = object_cloned(settings.get("networkProps"));
        if text(network_props.get("routeMode")) == "bypassPrivate" {
            tun.insert(
                "route-address".to_owned(),
                Value::Array(bypass_private_routes()),
            );
        }
        let routes_empty = list_cloned(tun.get("route-address")).is_empty();
        tun.insert("auto-route".to_owned(), Value::Bool(routes_empty));
        patch.insert("tun".to_owned(), Value::Object(tun.clone()));

        let mut profile_access: Option<Map<String, Value>> = None;
        if android {
            if owns_setting(settings, ACCESS_CONTROL_SETTING_KEY) {
                strip_package_rules(&mut config);
            } else {
                profile_access = split_packages(
                    &mut config,
                    &profile_id,
                    self.installed_packages.as_deref(),
                    self.package_lists.as_ref(),
                    &mut diagnostics,
                )?;
            }
        }

        let user_doh = effective_user_doh(&config, &metadata, settings);
        let ext_opts = ExternalCompileOptions {
            port_offset: self.port_offset,
            service_key: self.service_key,
            remote_lists: &self.remote_lists,
            builtin_strategies: &self.builtin_strategies,
        };
        let nodes = compile_external_nodes(&mut config, &patch, &user_doh, &ext_opts)?;

        config.insert("interface-name".to_owned(), Value::String(String::new()));
        if android && !text(config.get("external-ui")).is_empty() {
            diagnostics
                .push("Android ignored unsupported local profile path `external-ui`.".to_owned());
        }
        if android || text(config.get("external-ui")).is_empty() {
            config.insert(
                "external-ui".to_owned(),
                Value::String(join_posix_path(&[&self.home_dir, "zashboard"])),
            );
        }
        if config.get("external-ui-url").is_none_or(Value::is_null) {
            config.insert("external-ui-url".to_owned(), Value::String(String::new()));
        }

        if override_network
            || owns_setting(settings, "clash.authentication")
            || !config.contains_key("authentication")
        {
            let auth = object_cloned(network_props.get("authentication"));
            let mut auth_entries = Vec::new();
            if auth.get("enable").and_then(Value::as_bool) == Some(true) {
                let username = text(auth.get("username"));
                if !username.is_empty() {
                    let password = text(auth.get("password"));
                    auth_entries.push(Value::String(format!("{username}:{password}")));
                }
            }
            config.insert("authentication".to_owned(), Value::Array(auth_entries));
        }

        let secret = text(config.get("secret")).trim().to_owned();
        config.insert("secret".to_owned(), Value::String(secret));

        for key in [
            "external-controller",
            "tcp-concurrent",
            "unified-delay",
            "log-level",
            "keep-alive-interval",
            "port",
            "socks-port",
            "redir-port",
            "tproxy-port",
            "mode",
            "find-process-mode",
            "allow-lan",
            "ipv6",
            "mixed-port",
            "geodata-loader",
            "global-ua",
        ] {
            if let Some(v) = patch.get(key) {
                config.insert(key.to_owned(), v.clone());
            }
        }

        let mut actual_tun = object_cloned(config.get("tun"));
        for (k, v) in &tun {
            actual_tun.insert(k.clone(), v.clone());
        }
        config.insert("tun".to_owned(), Value::Object(actual_tun));

        apply_owned_settings(&mut config, &patch, settings);

        for (section, kind) in [("proxy-providers", "proxies"), ("rule-providers", "rules")] {
            if let Some(providers) = config.get_mut(section).and_then(Value::as_object_mut) {
                for provider_val in providers.values_mut() {
                    if let Some(provider) = provider_val.as_object_mut()
                        && text(provider.get("type")) == "http"
                        && let Some(address) = provider.get("url").and_then(Value::as_str)
                    {
                        let sandboxed = join_posix_path(&[
                            &self.profiles_dir,
                            "providers",
                            &profile_id,
                            kind,
                            &md5_hex(address.as_bytes()),
                        ]);
                        provider.insert("path".to_owned(), Value::String(sandboxed));
                    }
                }
            }
        }

        let mut profile_section = object_cloned(config.get("profile"));
        profile_section.insert("store-selected".to_owned(), Value::Bool(false));
        config.insert("profile".to_owned(), Value::Object(profile_section));

        let mut geo = object_cloned(patch.get("geox-url"));
        merge_objects(&mut geo, &object_cloned(config.get("geox-url")));
        config.insert("geox-url".to_owned(), Value::Object(geo));

        let mut hosts = object_cloned(config.get("hosts"));
        for (name, val) in object_cloned(patch.get("hosts")) {
            hosts.insert(name, split_values(text(Some(&val))));
        }
        config.insert("hosts".to_owned(), Value::Object(hosts));

        let mut dns = object_cloned(config.get("dns"));
        let dns_enabled = dns.get("enable").and_then(Value::as_bool) == Some(true);
        let mut policy_order = profile_policy_order.clone();
        let has_shared_dns_keys = settings_patch.contains_key("dns-override-keys");
        let meta_overrides = object_cloned(metadata.get("overrides"));
        let has_profile_dns_keys = meta_overrides.contains_key("dns-override-keys");
        let is_custom = text(metadata.get("type")) == "custom";

        if (settings.get("overrideDns").and_then(Value::as_bool) == Some(true)
            && !has_shared_dns_keys
            && !has_profile_dns_keys)
            || !dns_enabled
        {
            if is_custom && !dns_enabled {
                let fallback_dns = json!({
                    "enable": true,
                    "enhanced-mode": "fake-ip",
                    "nameserver": [
                        "https://dns.google/dns-query",
                        "https://cloudflare-dns.com/dns-query"
                    ]
                });
                dns = merge_section(
                    &dns,
                    fallback_dns.as_object().expect("static json object"),
                    "dns",
                );
            } else {
                dns = object_cloned(patch.get("dns"));
            }
            if !dns_enabled && !is_custom {
                let mut servers = list_cloned(dns.get("nameserver"));
                servers.push(Value::String("system://".to_owned()));
                dns.insert("nameserver".to_owned(), Value::Array(servers));
            }
            let mut policy = object_cloned(dns.get("nameserver-policy"));
            for val in policy.values_mut() {
                *val = split_values(text(Some(val)));
            }
            dns.insert("nameserver-policy".to_owned(), Value::Object(policy));
            policy_order = patch_policy_order.clone();
        }
        config.insert("dns".to_owned(), Value::Object(dns));

        let policy_changed = apply_key_overrides(
            &mut config,
            settings,
            &metadata,
            &input.capabilities.platform,
        )?;
        let mut dns = object_cloned(config.get("dns"));
        if policy_changed {
            let profile_selected_policy = override_keys(&meta_overrides, "dns")
                .ok()
                .flatten()
                .is_some_and(|keys| keys.iter().any(|k| k == "nameserver-policy"));
            if profile_selected_policy {
                policy_order = meta_overrides
                    .get("dns")
                    .and_then(Value::as_object)
                    .and_then(|d| d.get("nameserver-policy"))
                    .and_then(Value::as_object)
                    .map(|p| p.keys().cloned().collect())
                    .unwrap_or_default();
            } else {
                policy_order = patch_policy_order;
            }
        }

        if network_props
            .get("appendSystemDns")
            .and_then(Value::as_bool)
            == Some(true)
        {
            let mut servers = list_cloned(dns.get("nameserver"));
            if !servers.iter().any(|s| s.as_str() == Some("system://")) {
                servers.push(Value::String("system://".to_owned()));
            }
            dns.insert("nameserver".to_owned(), Value::Array(servers));
        }

        if let Some(policy) = dns.get("nameserver-policy").and_then(Value::as_object) {
            let ordered = ordered_object(policy, &policy_order);
            dns.insert("nameserver-policy".to_owned(), Value::Object(ordered));
        }
        config.insert("dns".to_owned(), Value::Object(dns));

        if let Some(sniff) = config
            .get_mut("sniffer")
            .and_then(Value::as_object_mut)
            .and_then(|s| s.get_mut("sniff"))
            .and_then(Value::as_object_mut)
        {
            for entry in sniff.values_mut() {
                if let Some(ports) = entry
                    .as_object_mut()
                    .and_then(|obj| obj.get_mut("ports"))
                    .and_then(Value::as_array_mut)
                {
                    for port in ports.iter_mut() {
                        *port = Value::String(sprint_value(port));
                    }
                }
            }
        }

        let mut rules = authored_rules(&config, input, &script)?;
        if input.profile.is_some() {
            config.insert("rules".to_owned(), Value::Array(rules.clone()));
            inject_rule_providers(&mut config, input, &self.profiles_dir)?;
        }
        config.shift_remove("rules");

        let override_data = object_cloned(metadata.get("overrideData"));
        if override_data.get("enable").and_then(Value::as_bool) == Some(true)
            && script.is_empty()
            && !is_custom
        {
            let rule = object_cloned(override_data.get("rule"));
            let key = if text(rule.get("type")) == "override" {
                rules.clear();
                "overrideRules"
            } else {
                "addedRules"
            };
            let mut extra = Vec::new();
            for item in list_cloned(rule.get(key)) {
                let val = text(object_cloned(Some(&item)).get("value")).to_owned();
                extra.push(Value::String(val));
            }
            extra.extend(rules);
            rules = extra;
        }
        config.insert("rules".to_owned(), Value::Array(rules));

        let mut vpn = object_cloned(settings.get("vpnProps"));
        vpn.entry("enable".to_owned()).or_insert(Value::Bool(true));
        vpn.entry("ipv6".to_owned()).or_insert(Value::Bool(true));

        let mut access = profile_access
            .clone()
            .unwrap_or_else(|| object_cloned(vpn.get("accessControl")));
        if android && text(access.get("mode")).is_empty() {
            let has_accept = !list_cloned(access.get("acceptList")).is_empty();
            let has_reject = !list_cloned(access.get("rejectList")).is_empty();
            let inferred = if has_accept && !has_reject {
                "acceptSelected"
            } else {
                "rejectSelected"
            };
            access.insert("mode".to_owned(), Value::String(inferred.to_owned()));
        }
        let has_app_rules = has_explicit_app_access_rules(&access, profile_access.as_ref());
        self.policy
            .enforce_self_bypass(&mut access, &input.capabilities);
        vpn.insert("accessControl".to_owned(), Value::Object(access));
        self.policy
            .apply_vpn(&mut vpn, &provider_headers, &input.capabilities);

        let profile_name = match text(metadata.get("label")) {
            "" => profile_id.clone(),
            label => label.to_owned(),
        };
        let bypass_domain = network_props
            .get("bypassDomain")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| Value::Array(default_bypass_domains()));

        let mut core_state = Map::new();
        core_state.insert("vpn-props".to_owned(), Value::Object(vpn.clone()));
        core_state.insert(
            "current-profile-name".to_owned(),
            Value::String(profile_name),
        );
        core_state.insert("bypass-domain".to_owned(), bypass_domain);
        if android {
            app_isolation.insert("profileId".to_owned(), Value::String(profile_id.clone()));
            app_isolation.insert("hasAppRules".to_owned(), Value::Bool(has_app_rules));
            core_state.insert("app-isolation".to_owned(), Value::Object(app_isolation));
        }

        if let Some(ref mut pa) = profile_access {
            self.policy.enforce_self_bypass(pa, &input.capabilities);
            let mut actual = object_cloned(config.get("tun"));
            if text(pa.get("mode")) == "acceptSelected" {
                let accept = pa
                    .get("acceptList")
                    .cloned()
                    .unwrap_or_else(|| Value::Array(Vec::new()));
                actual.insert("include-package".to_owned(), accept);
                actual.shift_remove("exclude-package");
            } else {
                let reject = pa
                    .get("rejectList")
                    .cloned()
                    .unwrap_or_else(|| Value::Array(Vec::new()));
                actual.insert("exclude-package".to_owned(), reject);
                actual.shift_remove("include-package");
            }
            config.insert("tun".to_owned(), Value::Object(actual));
        }

        for val in selected.values() {
            if !val.is_string() {
                return Err(CompilerError::ValidationFailed(
                    "profile selections must contain proxy names".to_owned(),
                ));
            }
        }

        let close_on_select = app
            .get("closeConnections")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let exclude_ssids = extract_exclude_ssids(settings.get("excludeSSIDs"));
        let suspend_rules = extract_suspend_rules(settings.get("networkRules"));

        let mut prepared = Map::new();
        prepared.insert("profileId".to_owned(), Value::String(profile_id));
        prepared.insert("config".to_owned(), Value::Object(config));
        prepared.insert("selected-map".to_owned(), Value::Object(selected));
        prepared.insert("test-url".to_owned(), Value::String(test_url));
        prepared.insert("nodes".to_owned(), Value::Array(Vec::new()));
        prepared.insert("coreState".to_owned(), Value::Object(core_state));
        prepared.insert("patch".to_owned(), Value::Object(patch));
        prepared.insert("vpn".to_owned(), Value::Object(vpn));
        prepared.insert(
            "diagnostics".to_owned(),
            Value::Array(diagnostics.into_iter().map(Value::String).collect()),
        );
        if let Some(pa) = profile_access {
            prepared.insert("profileAccessControl".to_owned(), Value::Object(pa));
        }
        prepared.insert(
            "closeConnectionsOnSelect".to_owned(),
            Value::Bool(close_on_select),
        );
        if !exclude_ssids.is_empty() {
            prepared.insert(
                "excludeSSIDs".to_owned(),
                Value::Array(exclude_ssids.into_iter().map(Value::String).collect()),
            );
        }
        if !suspend_rules.is_empty() {
            prepared.insert("suspendRules".to_owned(), Value::Array(suspend_rules));
        }
        prepared.insert(
            "securityVersion".to_owned(),
            Value::from(RUNTIME_SECURITY_VERSION),
        );

        RuntimePlan::seal(generation, &Value::Object(prepared), nodes)
    }
}

fn extract_provider_headers(metadata: &Map<String, Value>) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    if let Some(raw) = metadata.get("providerHeaders").and_then(Value::as_object) {
        for (k, v) in raw {
            if let Some(s) = v.as_str() {
                headers.insert(k.clone(), s.to_owned());
            }
        }
    }
    headers
}

fn valid_provider_hint(key: &str, value: &Value) -> bool {
    match key {
        "ipv6" | "allow-lan" | "tcp-concurrent" | "unified-delay" => value.is_boolean(),
        "mixed-port" | "keep-alive-interval" => number_f64(Some(value)).is_some(),
        "find-process-mode" => matches!(
            text(Some(value)).to_ascii_lowercase().as_str(),
            "always" | "strict" | "off"
        ),
        _ => !text(Some(value)).trim().is_empty(),
    }
}

fn apply_owned_settings(
    config: &mut Map<String, Value>,
    patch: &Map<String, Value>,
    settings: &Map<String, Value>,
) {
    let owned = list_cloned(
        settings
            .get("appSetting")
            .and_then(Value::as_object)
            .and_then(|app| app.get("ownedSettings")),
    );
    for value in owned {
        let key = text(Some(&value));
        let Some(rest) = key.strip_prefix("clash.") else {
            continue;
        };
        if key == "clash.authentication" {
            continue;
        }
        let parts: Vec<&str> = rest.split('.').collect();
        let mut cursor: Option<&Value> = None;
        let mut current_map = patch;
        let mut found = true;
        for (idx, part) in parts.iter().enumerate() {
            let Some(val) = current_map.get(*part) else {
                found = false;
                break;
            };
            if idx < parts.len() - 1 {
                let Some(next) = val.as_object() else {
                    found = false;
                    break;
                };
                current_map = next;
            } else {
                cursor = Some(val);
            }
        }
        if !found {
            continue;
        }
        let Some(val) = cursor.cloned() else {
            continue;
        };
        set_nested_path(config, &parts, val);
    }
}

fn set_nested_path(target: &mut Map<String, Value>, parts: &[&str], value: Value) {
    if parts.is_empty() {
        return;
    }
    if parts.len() == 1 {
        target.insert(parts[0].to_owned(), value);
        return;
    }
    let key = parts[0].to_owned();
    let child = target
        .entry(key)
        .or_insert_with(|| Value::Object(Map::new()));
    if !child.is_object() {
        *child = Value::Object(Map::new());
    }
    if let Some(child_map) = child.as_object_mut() {
        set_nested_path(child_map, &parts[1..], value);
    }
}

fn extract_exclude_ssids(raw: Option<&Value>) -> Vec<String> {
    let Some(values) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in values {
        let ssid = text(Some(entry));
        if ssid.is_empty() || !seen.insert(ssid) {
            continue;
        }
        out.push(ssid.to_owned());
    }
    out
}

fn extract_suspend_rules(raw: Option<&Value>) -> Vec<Value> {
    let Some(values) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in values {
        let item = object_cloned(Some(entry));
        if item.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        if !text(item.get("action"))
            .trim()
            .eq_ignore_ascii_case("suspend")
        {
            continue;
        }
        let mut transport = text(item.get("transport")).trim().to_ascii_lowercase();
        let ssid = text(item.get("ssid")).to_owned();
        if transport.is_empty() {
            transport = if !ssid.is_empty() {
                "wifi".to_owned()
            } else {
                "any".to_owned()
            };
        }
        let mut rule = Map::new();
        if !transport.is_empty() {
            rule.insert("transport".to_owned(), Value::String(transport));
        }
        if !ssid.is_empty() {
            rule.insert("ssid".to_owned(), Value::String(ssid));
        }
        out.push(Value::Object(rule));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use flclashm_platform::test_support::MockPlatformHost;
    use serde_json::{Map, Value, json};

    use super::{
        CompileCapabilities, CompileInput, CompilerError, DefaultProfileCompiler, PLAN_VERSION,
        PlanData, ProfileCompiler, RawProfile, RuntimePlan, SecurityPolicy, TransportKind,
        TransportSpec, sha256_hex,
    };

    #[test]
    fn runtime_plan_seals_canonically_and_verifies_digest_on_restore() {
        let mut obj_a = Map::new();
        obj_a.insert("z".to_owned(), json!(1));
        obj_a.insert("a".to_owned(), json!({"second": 2, "first": 1}));

        let mut obj_b = Map::new();
        obj_b.insert("a".to_owned(), json!({"second": 2, "first": 1}));
        obj_b.insert("z".to_owned(), json!(1));

        let plan_a = RuntimePlan::seal(1, &Value::Object(obj_a), Vec::new()).unwrap();
        let plan_b = RuntimePlan::seal(1, &Value::Object(obj_b), Vec::new()).unwrap();
        assert_eq!(plan_a.digest(), plan_b.digest());
        assert_eq!(plan_a.payload_json(), plan_b.payload_json());

        let restored = RuntimePlan::restore(plan_a.to_plan_data()).unwrap();
        assert_eq!(restored.digest(), plan_a.digest());

        let mut tampered = plan_a.to_plan_data();
        tampered.payload = r#"{"a":{},"z":2}"#.to_owned();
        let err = RuntimePlan::restore(tampered).expect_err("tampered payload must fail");
        assert!(matches!(err, CompilerError::DigestMismatch { .. }));
    }

    #[test]
    fn default_compiler_applies_security_policy_for_android() {
        let host = MockPlatformHost::new("/tmp/compiler-test");
        let mut metadata = Map::new();
        metadata.insert(
            "providerHeaders".to_owned(),
            json!({ "flclashm-special": "noglobal, androidsecure, onlytun" }),
        );
        let mut settings = Map::new();
        settings.insert(
            "patchClashConfig".to_owned(),
            json!({ "mode": "global", "mixed-port": 7890 }),
        );
        settings.insert("vpnProps".to_owned(), json!({ "systemProxy": true }));

        let input = CompileInput {
            version: 1,
            catalog_revision: 1,
            profile: Some(RawProfile {
                id: "p1".to_owned(),
                revision: 1,
                text: "rules: ['MATCH,DIRECT']".to_owned(),
                metadata,
                source_missing: false,
            }),
            profiles: BTreeMap::new(),
            settings,
            authoring: None,
            capabilities: CompileCapabilities::from_host(&host),
        };

        let compiler = DefaultProfileCompiler::new(SecurityPolicy);
        let plan = compiler.compile(&input, 2).expect("compile succeeds");
        let parsed: Value = serde_json::from_str(plan.payload_json()).unwrap();
        assert_eq!(parsed["patch"]["mode"], "rule");
        assert_eq!(parsed["patch"]["mixed-port"], 0);
        assert_eq!(parsed["vpn"]["systemProxy"], false);
        assert_eq!(parsed["vpn"]["accessControl"]["enable"], true);
        assert_eq!(parsed["vpn"]["accessControl"]["mode"], "rejectSelected");
        assert_eq!(
            parsed["vpn"]["accessControl"]["rejectList"],
            json!(["com.makriq.flclash"])
        );
    }

    #[test]
    fn provider_special_matches_go_precedence_and_legacy_headers() {
        let mut combined_override = BTreeMap::new();
        combined_override.insert("flclashm-special".to_owned(), "".to_owned());
        combined_override.insert("flclashx-special".to_owned(), "noglobal".to_owned());
        combined_override.insert("flclashm-globalmode".to_owned(), "false".to_owned());
        assert!(!SecurityPolicy::has_provider_special(
            &combined_override,
            "noglobal"
        ));

        let mut legacy_x = BTreeMap::new();
        legacy_x.insert("flclashx-special".to_owned(), "onlytun,noglobal".to_owned());
        assert!(SecurityPolicy::has_provider_special(&legacy_x, "onlytun"));
        assert!(SecurityPolicy::has_provider_special(&legacy_x, "noglobal"));
        assert!(!SecurityPolicy::has_provider_special(
            &legacy_x,
            "androidsecure"
        ));

        let mut standalone = BTreeMap::new();
        standalone.insert("flclashm-globalmode".to_owned(), "false".to_owned());
        standalone.insert("flclashx-androidsecure".to_owned(), "true".to_owned());
        assert!(SecurityPolicy::has_provider_special(
            &standalone,
            "noglobal"
        ));
        assert!(SecurityPolicy::has_provider_special(
            &standalone,
            "androidsecure"
        ));
        assert!(!SecurityPolicy::has_provider_special(
            &standalone,
            "onlytun"
        ));
    }

    #[test]
    fn self_bypass_switches_empty_accept_selected_to_reject_selected() {
        let caps = CompileCapabilities {
            platform: "android".to_owned(),
            self_packages: vec!["com.makriq.flclash.rust".to_owned()],
        };
        let mut access = Map::new();
        access.insert("enable".to_owned(), json!(true));
        access.insert("mode".to_owned(), json!("acceptSelected"));
        access.insert("acceptList".to_owned(), json!(["com.makriq.flclash.rust"]));

        SecurityPolicy.enforce_self_bypass(&mut access, &caps);
        assert_eq!(access["mode"], "rejectSelected");
        assert_eq!(access["rejectList"], json!(["com.makriq.flclash.rust"]));
    }

    #[test]
    fn plan_data_serializes_payload_as_json_object_and_seals_transports() {
        let spec = TransportSpec {
            node_id: "byedpi-1".to_owned(),
            kind: TransportKind::Byedpi,
            name: "ByeDPI".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: 35601,
            udp: true,
            always_on: true,
            files: BTreeMap::new(),
            metadata: BTreeMap::new(),
        };
        let plan = RuntimePlan::seal(3, &json!({"profileId": "p1"}), vec![spec.clone()]).unwrap();
        let data = plan.to_plan_data();
        let wire: Value = serde_json::to_value(&data).unwrap();
        assert!(
            wire["payload"].is_object(),
            "PlanData.payload must serialize as a JSON object matching Go backend.PlanData"
        );
        let decoded: super::PlanData = serde_json::from_value(wire).unwrap();
        let restored = RuntimePlan::restore(decoded).unwrap();
        assert_eq!(restored.transports(), &[spec]);
    }

    #[test]
    fn js_sandbox_enforces_timeout_and_blocks_infinite_loops() {
        let mut settings = Map::new();
        settings.insert(
            "scriptProps".to_owned(),
            json!({
                "currentId": "loop",
                "scripts": [{
                    "id": "loop",
                    "content": "function main(config) { while (true) {} return config; }"
                }]
            }),
        );
        let input = CompileInput {
            version: 1,
            profile: Some(RawProfile {
                id: "p-loop".to_owned(),
                text: "rules: ['MATCH,DIRECT']\n".to_owned(),
                ..RawProfile::default()
            }),
            settings,
            ..CompileInput::default()
        };
        let compiler =
            DefaultProfileCompiler::new(SecurityPolicy).with_js_timeout(Duration::from_millis(50));
        let err = compiler
            .compile(&input, 1)
            .expect_err("infinite JS loop must be interrupted");
        assert_eq!(err.error_code(), flclashm_api::ErrorCode::ProfileInvalid);
        assert!(
            err.to_string().contains("timed out"),
            "expected timeout message, got: {err}"
        );
    }

    #[test]
    fn byedpi_non_ascii_short_option_returns_error_without_panic() {
        let input = CompileInput {
            version: 1,
            profile: Some(RawProfile {
                id: "p-utf8-cli".to_owned(),
                text: "proxies:\n  - {name: DPI, type: byedpi, strategy: '-я'}\nrules: ['MATCH,DPI']\n"
                    .to_owned(),
                ..RawProfile::default()
            }),
            ..CompileInput::default()
        };
        let err = DefaultProfileCompiler::new(SecurityPolicy)
            .compile(&input, 1)
            .expect_err("non-ASCII short option must fail cleanly without panic");
        assert_eq!(err.error_code(), flclashm_api::ErrorCode::ProfileInvalid);
    }

    #[test]
    fn yaml_deep_nesting_and_alias_byte_amplification_are_rejected() {
        let compiler = DefaultProfileCompiler::new(SecurityPolicy);

        // Deep nesting past MAX_YAML_DEPTH must fail cleanly in AST construction, not stack-overflow.
        let deep = format!("a: {}{}\n", "[".repeat(200), "]".repeat(200));
        let deep_input = CompileInput {
            version: 1,
            profile: Some(RawProfile {
                id: "p-deep".to_owned(),
                text: deep,
                ..RawProfile::default()
            }),
            ..CompileInput::default()
        };
        let err = compiler
            .compile(&deep_input, 1)
            .expect_err("deep YAML nesting must be rejected");
        assert_eq!(err.error_code(), flclashm_api::ErrorCode::ProfileInvalid);

        // Large scalar referenced repeatedly through aliases must trip MAX_ALIAS_BYTES.
        let chunk = "x".repeat(64 * 1024);
        let mut bomb = format!("base: &b \"{chunk}\"\nlist:\n");
        for _ in 0..600 {
            bomb.push_str("  - *b\n");
        }
        let bomb_input = CompileInput {
            version: 1,
            profile: Some(RawProfile {
                id: "p-bomb".to_owned(),
                text: bomb,
                ..RawProfile::default()
            }),
            ..CompileInput::default()
        };
        let err = compiler
            .compile(&bomb_input, 1)
            .expect_err("YAML alias byte amplification must be rejected");
        assert_eq!(err.error_code(), flclashm_api::ErrorCode::ProfileInvalid);

        // Strict hex/octal scalar parsing must reject signed digits like `0x+1` and `0o+7`.
        let signed_radix = CompileInput {
            version: 1,
            profile: Some(RawProfile {
                id: "p-radix".to_owned(),
                text: "a: 0x+1\nb: 0o+7\nc: 0x10\nd: 0o10\nrules: ['MATCH,DIRECT']\n".to_owned(),
                ..RawProfile::default()
            }),
            ..CompileInput::default()
        };
        let plan = compiler
            .compile(&signed_radix, 1)
            .expect("compile succeeds");
        let parsed: Value = serde_json::from_str(plan.payload_json()).unwrap();
        assert_eq!(parsed["config"]["a"], json!("0x+1"));
        assert_eq!(parsed["config"]["b"], json!("0o+7"));
        assert_eq!(parsed["config"]["c"], json!(16));
        assert_eq!(parsed["config"]["d"], json!(8));
    }

    #[test]
    fn short_id_unquoted_leading_zeros_survive_yaml_parsing() {
        let input = CompileInput {
            version: 1,
            profile: Some(RawProfile {
                id: "p-short-id".to_owned(),
                text: "proxies:\n  - name: R\n    type: vless\n    server: example.com\n    port: 443\n    reality-opts:\n      short-id: 0123\nrules: ['MATCH,DIRECT']\n".to_owned(),
                ..RawProfile::default()
            }),
            ..CompileInput::default()
        };
        let compiler = DefaultProfileCompiler::new(SecurityPolicy);
        let plan = compiler.compile(&input, 1).expect("compile succeeds");
        let parsed: Value = serde_json::from_str(plan.payload_json()).unwrap();
        assert_eq!(
            parsed["config"]["proxies"][0]["reality-opts"]["short-id"],
            json!("0123")
        );
    }

    #[test]
    fn port_offset_shifts_external_transport_range_and_rejects_overflow() {
        let input = CompileInput {
            version: 1,
            profile: Some(RawProfile {
                id: "p-offset".to_owned(),
                text: "proxies:\n  - {name: Soar, type: soar, zone: t.example.com, pubkey: 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=', resolvers: ['1.1.1.1']}\nrules: ['MATCH,Soar']\n".to_owned(),
                ..RawProfile::default()
            }),
            ..CompileInput::default()
        };
        let compiler = DefaultProfileCompiler::new(SecurityPolicy).with_port_offset(28_000);
        let plan = compiler.compile(&input, 1).expect("max valid offset");
        let port = plan.transports()[0].port;
        assert!((64_800..=65_055).contains(&port), "unexpected port {port}");

        let invalid = DefaultProfileCompiler::new(SecurityPolicy).with_port_offset(28_001);
        let err = invalid
            .compile(&input, 1)
            .expect_err("offset > 28000 must fail");
        assert_eq!(err.error_code(), flclashm_api::ErrorCode::ProfileInvalid);
    }

    #[test]
    fn byedpi_sni_with_unicode_whitespace_is_rejected() {
        let input = CompileInput {
            version: 1,
            profile: Some(RawProfile {
                id: "p-byedpi-sni".to_owned(),
                text: "proxies:\n  - name: DPI\n    type: byedpi\n    sni: \"example.org\u{2003}--ip=0.0.0.0\"\nrules: ['MATCH,DPI']\n"
                    .to_owned(),
                ..RawProfile::default()
            }),
            ..CompileInput::default()
        };
        let err = DefaultProfileCompiler::new(SecurityPolicy)
            .compile(&input, 1)
            .expect_err("Unicode whitespace in ByeDPI sni must be rejected");
        assert_eq!(err.error_code(), flclashm_api::ErrorCode::ProfileInvalid);
    }

    #[test]
    fn restore_accepts_go_html_escaped_plan_digest_and_null_transport_maps() {
        // Simulate a Go-persisted `PlanData` whose payload contains `<`, `>`, `&`, U+2028
        // (escaped by Go `encoding/json.Marshal`) and a `NodePlan` with null `files`/`metadata`.
        let go_canonical = concat!(
            r#"{"config":{"mode":"rule","proxies":[{"name":"US \u0026 EU \u003c1\u003e","type":"direct"}],"#,
            r#""test-url":"https://example.com/check?a=1\u0026b=2"},"#,
            r#""nodes":[{"nodeId":"byedpi-abc","type":"byedpi","name":"DPI","host":"127.0.0.1","#,
            r#""port":35601,"udp":true,"files":null,"metadata":null}]}"#
        );
        let go_digest = sha256_hex(go_canonical.as_bytes());
        let restored = RuntimePlan::restore(PlanData {
            version: PLAN_VERSION,
            generation: 3,
            digest: go_digest.clone(),
            payload: go_canonical.to_owned(),
        })
        .expect("Go HTML-escaped plan with null NodePlan maps must restore cleanly");
        assert_eq!(restored.digest(), go_digest);
        assert_eq!(restored.transports().len(), 1);
        assert!(restored.transports()[0].files.is_empty());
        assert!(restored.transports()[0].metadata.is_empty());

        // Round-tripping through `to_plan_data()` -> `restore()` must stay valid.
        let roundtripped = RuntimePlan::restore(restored.to_plan_data())
            .expect("round-tripped Go plan must preserve digest validity");
        assert_eq!(roundtripped.digest(), go_digest);

        // Tampering with a single byte must still be rejected with DigestMismatch.
        let mut tampered = restored.to_plan_data();
        tampered.payload = tampered.payload.replace("rule", "global");
        let err = RuntimePlan::restore(tampered).expect_err("tampered payload must fail");
        assert!(matches!(err, CompilerError::DigestMismatch { .. }));
    }
}
