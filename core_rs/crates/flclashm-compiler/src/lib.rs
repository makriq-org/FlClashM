//! Pure profile compiler, security policy, and immutable [`RuntimePlan`] sealing.
//!
//! This crate has no network or filesystem dependencies: it transforms raw
//! profiles, settings, and platform capabilities into a sealed, digest-verified
//! [`RuntimePlan`] shared across backend boundaries via [`Arc`].

use std::collections::BTreeMap;
use std::sync::Arc;

use flclashm_api::PLAN_VERSION;
use flclashm_platform::PlatformHost;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use thiserror::Error;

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
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

fn is_false(value: &bool) -> bool {
    !*value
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

/// Backend security policy applied before engine validation and plan sealing.
#[derive(Clone, Copy, Debug, Default)]
pub struct SecurityPolicy;

impl SecurityPolicy {
    /// Checks whether a provider header list enables a special flag (e.g. `onlytun`, `noglobal`, `androidsecure`).
    pub fn has_provider_special(headers: &BTreeMap<String, String>, flag: &str) -> bool {
        let needle = flag.to_ascii_lowercase();
        headers.iter().any(|(key, value)| {
            key.eq_ignore_ascii_case("x-flclash-special")
                && value
                    .split([',', ';', ' '])
                    .any(|token| token.trim().eq_ignore_ascii_case(&needle))
        })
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
            && patch.get("mode").and_then(Value::as_str) == Some("global")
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
    /// so backend sockets cannot loop into the TUN interface.
    pub fn enforce_self_bypass(
        &self,
        access_control: &mut Map<String, Value>,
        capabilities: &CompileCapabilities,
    ) {
        if capabilities.platform != "android" || capabilities.self_packages.is_empty() {
            return;
        }
        let is_accept_mode =
            access_control.get("mode").and_then(Value::as_str) == Some("acceptSelected");
        let list_key = if is_accept_mode {
            "acceptList"
        } else {
            "rejectList"
        };
        let entry = access_control
            .entry(list_key.to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(list) = entry {
            if is_accept_mode {
                list.retain(|item| {
                    item.as_str()
                        .is_none_or(|pkg| !capabilities.self_packages.iter().any(|s| s == pkg))
                });
            } else {
                for self_pkg in &capabilities.self_packages {
                    if !list.iter().any(|item| item.as_str() == Some(self_pkg)) {
                        list.push(Value::String(self_pkg.clone()));
                    }
                }
            }
        }
    }
}

/// On-disk / wire representation of a compiled plan prior to digest verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanData {
    pub version: u32,
    pub generation: u64,
    pub digest: String,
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
    /// dictionary order (matching Go `backend.NewRuntimePlan`).
    pub fn seal(
        generation: u64,
        payload: &Value,
        transports: Vec<TransportSpec>,
    ) -> Result<Arc<Self>, CompilerError> {
        if generation == 0 {
            return Err(CompilerError::InvalidGeneration);
        }
        let canonical = canonical_top_level_json(payload)?;
        let digest = sha256_hex(canonical.as_bytes());
        Ok(Arc::new(Self {
            version: PLAN_VERSION,
            generation,
            digest,
            payload: canonical,
            transports,
        }))
    }

    /// Verifies version, canonical JSON shape, and SHA-256 digest before restoring a plan.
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
        if actual != data.digest {
            return Err(CompilerError::DigestMismatch {
                expected: data.digest,
                actual,
            });
        }
        let transports = parsed
            .get("nodes")
            .cloned()
            .map(serde_json::from_value::<Vec<TransportSpec>>)
            .transpose()
            .map_err(|err| CompilerError::InvalidJson(err.to_string()))?
            .unwrap_or_default();
        Ok(Arc::new(Self {
            version: data.version,
            generation: data.generation,
            digest: actual,
            payload: canonical,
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

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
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

/// Pure compiler contract transforming [`CompileInput`] into an immutable [`RuntimePlan`].
pub trait ProfileCompiler: Send + Sync {
    /// Compiles raw profile inputs and settings for `generation` without performing I/O.
    fn compile(
        &self,
        input: &CompileInput,
        generation: u64,
    ) -> Result<Arc<RuntimePlan>, CompilerError>;
}

/// Baseline pure compiler enforcing input version, missing-source checks, and [`SecurityPolicy`].
#[derive(Clone, Debug, Default)]
pub struct DefaultProfileCompiler {
    policy: SecurityPolicy,
}

impl DefaultProfileCompiler {
    pub const fn new(policy: SecurityPolicy) -> Self {
        Self { policy }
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

        let mut profile_id = String::new();
        let mut provider_headers = BTreeMap::new();
        if let Some(profile) = &input.profile {
            let is_custom = profile
                .metadata
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind == "custom");
            if profile.source_missing && !is_custom {
                return Err(CompilerError::MissingProfileSource(profile.id.clone()));
            }
            profile_id.clone_from(&profile.id);
            if let Some(headers) = profile
                .metadata
                .get("providerHeaders")
                .and_then(Value::as_object)
            {
                for (k, v) in headers {
                    if let Some(s) = v.as_str() {
                        provider_headers.insert(k.clone(), s.to_owned());
                    }
                }
            }
        }

        let mut patch = input
            .settings
            .get("patchClashConfig")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        self.policy
            .apply_patch(&mut patch, &provider_headers, &input.capabilities);

        let mut vpn = input
            .settings
            .get("vpnProps")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        self.policy
            .apply_vpn(&mut vpn, &provider_headers, &input.capabilities);

        let mut access_control = vpn
            .get("accessControl")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        self.policy
            .enforce_self_bypass(&mut access_control, &input.capabilities);
        if !access_control.is_empty() {
            vpn.insert("accessControl".to_owned(), Value::Object(access_control));
        }

        let mut prepared = Map::new();
        prepared.insert("profileId".to_owned(), Value::String(profile_id));
        prepared.insert("config".to_owned(), Value::Object(patch.clone()));
        prepared.insert("patch".to_owned(), Value::Object(patch));
        prepared.insert("vpn".to_owned(), Value::Object(vpn));
        prepared.insert("nodes".to_owned(), Value::Array(Vec::new()));
        prepared.insert(
            "securityVersion".to_owned(),
            Value::from(RUNTIME_SECURITY_VERSION),
        );

        RuntimePlan::seal(generation, &Value::Object(prepared), Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use flclashm_platform::test_support::MockPlatformHost;
    use serde_json::{Map, Value, json};

    use super::{
        CompileCapabilities, CompileInput, CompilerError, DefaultProfileCompiler, ProfileCompiler,
        RawProfile, RuntimePlan, SecurityPolicy, TransportKind, TransportSpec,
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
            json!({ "X-FlClash-Special": "noglobal,androidsecure,onlytun" }),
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
        assert_eq!(
            parsed["vpn"]["accessControl"]["rejectList"],
            json!(["com.makriq.flclash"])
        );
    }

    #[test]
    fn all_six_external_transports_have_wire_and_display_names() {
        assert_eq!(TransportKind::ALL.len(), 6);
        for kind in TransportKind::ALL {
            assert!(!kind.as_str().is_empty());
            assert!(!kind.display_name().is_empty());
            let spec = TransportSpec {
                node_id: format!("node-{}", kind.as_str()),
                kind,
                name: kind.display_name().to_owned(),
                host: "127.0.0.1".to_owned(),
                port: 1080,
                udp: true,
                always_on: false,
                files: BTreeMap::new(),
                metadata: BTreeMap::new(),
            };
            let encoded = serde_json::to_string(&spec).unwrap();
            let decoded: TransportSpec = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, spec);
        }
    }
}
