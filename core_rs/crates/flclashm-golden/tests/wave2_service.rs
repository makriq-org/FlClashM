//! Wave 2 Golden Service Suite integration tests (`flclashm-service`).
//!
//! Runs every fixture in `spec/golden/service/**` against the real `flclashm-service`
//! crate backed by `FileStore` (`STORAGE_VERSION = 1`), matching the exact contract
//! of `core/backend/service/golden_service_test.go`, without `#[ignore]`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use flclashm_api::{API_VERSION, ErrorCode, Receipt, ReceiptStatus, ResponseEnvelope};
use flclashm_compiler::{DefaultProfileCompiler, SecurityPolicy};
use flclashm_golden::{GoldenSuite, OkCheck, ServiceFixture, ServiceSeed};
use flclashm_platform::test_support::MockPlatformHost;
use flclashm_service::{
    BackendService, FileStore, FixedClock, HttpClient, HttpError, HttpRequest, HttpResponse,
    LegacySourceReader, ServiceOptions, SubscriptionNotice, SubscriptionNotifier,
    build_zip_from_entries, list_zip_entries,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

// ============================================================================
// Test helpers: temp dir, stub HTTP, notice collector, base64
// ============================================================================

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "flclashm-golden-{prefix}-{}-{nanos}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create golden temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct StubHttpClient {
    status: u16,
    body: Vec<u8>,
    calls: AtomicUsize,
}

impl StubHttpClient {
    fn new(status: u16, body: String) -> Self {
        Self {
            status,
            body: body.into_bytes(),
            calls: AtomicUsize::new(0),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl HttpClient for StubHttpClient {
    fn get(&self, _request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(HttpResponse {
            status: self.status,
            headers: BTreeMap::new(),
            body: self.body.clone(),
        })
    }
}

#[derive(Default)]
struct RecordingNotifier {
    notices: Mutex<Vec<SubscriptionNotice>>,
}

impl RecordingNotifier {
    fn count(&self) -> usize {
        self.notices.lock().expect("lock notices").len()
    }

    fn first(&self) -> Option<SubscriptionNotice> {
        self.notices.lock().expect("lock notices").first().cloned()
    }
}

impl SubscriptionNotifier for RecordingNotifier {
    fn notify_subscription(&self, notice: &SubscriptionNotice) -> Result<bool, String> {
        self.notices
            .lock()
            .expect("lock notices")
            .push(notice.clone());
        Ok(true)
    }
}

fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_decode(input: &str) -> Vec<u8> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.chunks(4) {
        if chunk.len() < 4 {
            break;
        }
        let c0 = val(chunk[0]).expect("valid b64 c0");
        let c1 = val(chunk[1]).expect("valid b64 c1");
        out.push((c0 << 2) | (c1 >> 4));
        if chunk[2] != b'=' {
            let c2 = val(chunk[2]).expect("valid b64 c2");
            out.push((c1 << 4) | (c2 >> 2));
            if chunk[3] != b'=' {
                let c3 = val(chunk[3]).expect("valid b64 c3");
                out.push((c2 << 6) | c3);
            }
        }
    }
    out
}

// ============================================================================
// Step schema (mirroring core/backend/service/golden_service_test.go)
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServiceAction {
    action: String,
    #[serde(default)]
    operation_id: String,
    #[serde(default)]
    method: String,
    #[serde(default)]
    params: Option<Map<String, Value>>,
    #[serde(default)]
    await_domain: bool,
    #[serde(default)]
    await_runtime: bool,
    #[serde(default)]
    await_linked_runtime: bool,
    #[serde(default)]
    capture_revision_as: String,
    #[serde(default)]
    capture_blob_as: String,
    #[serde(default)]
    expect_ok: Option<OkCheck>,
    #[serde(default)]
    expect_error: Option<ErrorCheckSpec>,
    #[serde(default)]
    expect_receipt: Option<ReceiptCheck>,
    #[serde(default)]
    expect: Map<String, Value>,
    #[serde(default)]
    expect_count: Option<usize>,
    #[serde(default)]
    first_notice: Option<Map<String, Value>>,
    #[serde(default)]
    seconds: i64,
    #[serde(default)]
    at_rfc3339: String,
    #[serde(default)]
    blob_ref: String,
    #[serde(default)]
    expect_entries: Vec<String>,
    #[serde(default)]
    replace: bool,
    #[serde(default)]
    expect_profile_source: Option<ProfileSourceExpect>,
    #[serde(default)]
    expect_setting_contains: Option<SettingContainsExpect>,
    #[serde(default)]
    entries: BTreeMap<String, String>,
    #[serde(default)]
    expect_status: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ErrorCheckSpec {
    #[serde(default)]
    code: String,
    #[serde(default)]
    error_code: String,
    #[serde(default)]
    message_contains: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReceiptCheck {
    #[serde(default)]
    status: String,
    #[serde(default)]
    error_code: String,
    #[serde(default)]
    profile_id: String,
    #[serde(default)]
    has_runtime_operation_id: Option<bool>,
    #[serde(default)]
    has_blob: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProfileSourceExpect {
    profile_id: String,
    source: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingContainsExpect {
    key: String,
    substring: String,
}

// ============================================================================
// Service builders & API helpers
// ============================================================================

fn open_service(
    dir: &Path,
    clock: Arc<FixedClock>,
    http_stub: Option<Arc<StubHttpClient>>,
    notifier: Arc<RecordingNotifier>,
    seed: Option<&ServiceSeed>,
) -> BackendService {
    let backend_dir = dir.join("backend");
    let store = Arc::new(FileStore::open(&backend_dir).expect("open FileStore"));
    let host = Arc::new(MockPlatformHost::new(dir));
    let compiler = Arc::new(DefaultProfileCompiler::new(SecurityPolicy));

    let mut opts = ServiceOptions::new("inst-golden-service", host, compiler, store);
    opts.clock = Some(clock);
    if let Some(http) = http_stub {
        opts.http_client = Some(http);
    }
    opts.notifier = Some(notifier);

    if let Some(seed) = seed
        && let Some(legacy_settings) = &seed.legacy_settings
    {
        let encoded = serde_json::to_vec(legacy_settings).expect("encode legacySettings");
        opts.legacy_settings = Some(encoded);
        let legacy_sources = seed.legacy_sources.clone();
        let reader: LegacySourceReader =
            Arc::new(move |id: &str| Ok(legacy_sources.get(id).cloned()));
        opts.read_legacy_source = Some(reader);
    }

    BackendService::open_with_options(opts).expect("open BackendService")
}

fn seed_backend_dir(dir: &Path, seed: &ServiceSeed) {
    let backend_dir = dir.join("backend");
    fs::create_dir_all(&backend_dir).expect("create backend dir");

    if let Some(profiles_json) = &seed.profiles_json {
        let bytes = serde_json::to_vec(profiles_json).expect("encode profilesJson");
        fs::write(backend_dir.join("profiles.json"), bytes).expect("write profiles.json");
    }
    if !seed.sources.is_empty() {
        let sources_dir = backend_dir.join("sources");
        fs::create_dir_all(&sources_dir).expect("create sources dir");
        for (hash, content) in &seed.sources {
            fs::write(sources_dir.join(format!("{hash}.yaml")), content.as_bytes())
                .expect("write source yaml");
        }
    }
    if let Some(app_v1) = &seed.application_v1_json {
        let bytes = serde_json::to_vec(app_v1).expect("encode applicationV1Json");
        fs::write(backend_dir.join("application-v1.json"), bytes)
            .expect("write application-v1.json");
    }
    if let Some(backend_v1) = &seed.backend_v1_json {
        let bytes = serde_json::to_vec(backend_v1).expect("encode backendV1Json");
        fs::write(backend_dir.join("backend-v1.json"), bytes).expect("write backend-v1.json");
    }
}

fn call_api(service: &BackendService, operation_id: &str, method: &str, params: Value) -> Value {
    let req = json!({
        "apiVersion": API_VERSION,
        "operationId": operation_id,
        "method": method,
        "params": params,
    });
    let raw_req = serde_json::to_vec(&req).expect("marshal request");
    let raw_resp = service.handle_raw(&raw_req);
    serde_json::from_slice(&raw_resp).expect("decode response envelope")
}

fn read_blob_via_api(service: &BackendService, token: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut offset = 0u64;
    let mut seq = 0u64;
    loop {
        seq += 1;
        let resp = call_api(
            service,
            &format!("read-blob-{seq}"),
            "blob.read",
            json!({
                "token": token,
                "offset": offset,
                "limit": 65536,
            }),
        );
        assert!(resp.get("error").is_none(), "blob.read failed: {resp}");
        let result = resp.get("result").expect("blob.read result");
        let chunk_b64 = result.get("data").and_then(Value::as_str).unwrap_or("");
        let chunk = b64_decode(chunk_b64);
        offset += chunk.len() as u64;
        out.extend_from_slice(&chunk);
        if result.get("eof").and_then(Value::as_bool).unwrap_or(true) {
            break;
        }
    }
    out
}

fn upload_blob_via_api(service: &BackendService, data: &[u8]) -> String {
    let create = call_api(service, "blob-create", "blob.create", json!({}));
    assert!(
        create.get("error").is_none(),
        "blob.create failed: {create}"
    );
    let token = create["result"]["token"]
        .as_str()
        .expect("blob token")
        .to_owned();

    let mut offset = 0u64;
    for (idx, chunk) in data.chunks(65536).enumerate() {
        let resp = call_api(
            service,
            &format!("blob-append-{idx}"),
            "blob.append",
            json!({
                "token": token,
                "offset": offset,
                "data": b64_encode(chunk),
            }),
        );
        assert!(resp.get("error").is_none(), "blob.append failed: {resp}");
        offset += chunk.len() as u64;
    }
    token
}

fn walk_dot_path<'a>(obj: &'a Value, dot_path: &str) -> Option<&'a Value> {
    let mut cur = obj;
    for seg in dot_path.split('.') {
        cur = cur.as_object()?.get(seg)?;
    }
    Some(cur)
}

fn assert_api_response(
    fixture_id: &str,
    step_idx: usize,
    raw: &[u8],
    expect_ok: Option<&OkCheck>,
    expect_err: Option<&ErrorCheckSpec>,
) {
    let env: ResponseEnvelope = serde_json::from_slice(raw).unwrap_or_else(|err| {
        panic!(
            "{fixture_id} step {step_idx}: decode response: {err} ({})",
            String::from_utf8_lossy(raw)
        )
    });

    if let Some(err_check) = expect_err {
        let api_err = env.error.unwrap_or_else(|| {
            panic!(
                "{fixture_id} step {step_idx}: expected error, got ok: {}",
                String::from_utf8_lossy(raw)
            )
        });
        if !err_check.code.is_empty() {
            let got_code = serde_json::to_value(api_err.code).expect("serialize code");
            assert_eq!(
                got_code.as_str().unwrap_or(""),
                err_check.code,
                "{fixture_id} step {step_idx}: error.code mismatch"
            );
        }
        if !err_check.error_code.is_empty() {
            let got_inner = api_err
                .error_code
                .map(|ec| {
                    serde_json::to_value(ec)
                        .expect("serialize error_code")
                        .as_str()
                        .unwrap_or("")
                        .to_owned()
                })
                .unwrap_or_default();
            assert_eq!(
                got_inner, err_check.error_code,
                "{fixture_id} step {step_idx}: error.errorCode mismatch"
            );
        }
        if !err_check.message_contains.is_empty() {
            assert!(
                api_err.message.contains(&err_check.message_contains),
                "{fixture_id} step {step_idx}: error.message `{}` missing `{}`",
                api_err.message,
                err_check.message_contains
            );
        }
        return;
    }

    assert!(
        env.error.is_none(),
        "{fixture_id} step {step_idx}: unexpected API error: {:?}",
        env.error
    );

    let Some(ok_check) = expect_ok else {
        return;
    };
    let result = env.result.unwrap_or(Value::Null);

    if let Some(exact) = &ok_check.exact {
        assert_eq!(
            &result, exact,
            "{fixture_id} step {step_idx}: exact result mismatch"
        );
    }
    let needs_object = ok_check.is_object
        || !ok_check.required_keys.is_empty()
        || !ok_check.field_equals.is_empty()
        || !ok_check.path_equals.is_empty()
        || !ok_check.status_one_of.is_empty()
        || ok_check.error_contains.is_some()
        || ok_check.collection_count.is_some();
    if needs_object {
        let obj = result.as_object().unwrap_or_else(|| {
            panic!("{fixture_id} step {step_idx}: expected object result, got {result}")
        });
        for key in &ok_check.required_keys {
            assert!(
                obj.contains_key(key),
                "{fixture_id} step {step_idx}: result missing required key `{key}`"
            );
        }
        for (key, want) in &ok_check.field_equals {
            assert_eq!(
                obj.get(key),
                Some(want),
                "{fixture_id} step {step_idx}: result[{key}] mismatch (full={result})"
            );
        }
        for (dot_path, want) in &ok_check.path_equals {
            assert_eq!(
                walk_dot_path(&result, dot_path),
                Some(want),
                "{fixture_id} step {step_idx}: result.{dot_path} mismatch (full={result})"
            );
        }
        if !ok_check.status_one_of.is_empty() {
            let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
            assert!(
                ok_check.status_one_of.iter().any(|s| s == status),
                "{fixture_id} step {step_idx}: status `{status}` not in {:?}",
                ok_check.status_one_of
            );
        }
        if let Some(needle) = &ok_check.error_contains {
            let err_text = obj.get("error").and_then(Value::as_str).unwrap_or("");
            assert!(
                err_text.contains(needle),
                "{fixture_id} step {step_idx}: result.error `{err_text}` missing `{needle}`"
            );
        }
        if let Some(want_count) = ok_check.collection_count {
            let cols = obj
                .get("collections")
                .and_then(Value::as_object)
                .map(Map::len)
                .unwrap_or(0);
            assert_eq!(
                cols, want_count,
                "{fixture_id} step {step_idx}: collections count mismatch"
            );
        }
    }
}

fn receipt_status_str(status: ReceiptStatus) -> &'static str {
    match status {
        ReceiptStatus::Accepted => "accepted",
        ReceiptStatus::Succeeded => "succeeded",
        ReceiptStatus::Failed => "failed",
        ReceiptStatus::Cancelled => "cancelled",
        ReceiptStatus::Interrupted => "interrupted",
    }
}

fn error_code_str(code: Option<ErrorCode>) -> String {
    code.and_then(|ec| {
        serde_json::to_value(ec)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
    })
    .unwrap_or_default()
}

fn assert_receipt(
    fixture_id: &str,
    step_idx: usize,
    receipt: &Receipt,
    check: Option<&ReceiptCheck>,
) {
    let Some(check) = check else {
        return;
    };
    if !check.status.is_empty() {
        assert_eq!(
            receipt_status_str(receipt.status),
            check.status,
            "{fixture_id} step {step_idx}: receipt.status mismatch (receipt={receipt:?})"
        );
    }
    if !check.error_code.is_empty() {
        assert_eq!(
            error_code_str(receipt.error_code),
            check.error_code,
            "{fixture_id} step {step_idx}: receipt.errorCode mismatch (receipt={receipt:?})"
        );
    }
    if !check.profile_id.is_empty() {
        assert_eq!(
            receipt.profile_id.as_deref().unwrap_or(""),
            check.profile_id,
            "{fixture_id} step {step_idx}: receipt.profileId mismatch"
        );
    }
    if let Some(want_rt) = check.has_runtime_operation_id {
        let got_rt = receipt
            .runtime_operation_id
            .as_deref()
            .is_some_and(|s| !s.is_empty());
        assert_eq!(
            got_rt, want_rt,
            "{fixture_id} step {step_idx}: hasRuntimeOperationId mismatch (receipt={receipt:?})"
        );
    }
    if let Some(want_blob) = check.has_blob {
        assert_eq!(
            receipt.blob.is_some(),
            want_blob,
            "{fixture_id} step {step_idx}: hasBlob mismatch"
        );
    }
}

// ============================================================================
// Fixture runner
// ============================================================================

fn run_service_fixture(fixture: &ServiceFixture) {
    let temp = TempDirGuard::new(&fixture.id);

    let default_clock = FixedClock::from_rfc3339("2026-11-01T00:00:00Z").expect("default clock");
    let clock = Arc::new(
        fixture
            .seed
            .as_ref()
            .and_then(|s| s.now_rfc3339.as_deref())
            .map(|raw| FixedClock::from_rfc3339(raw).expect("parse seed.nowRfc3339"))
            .unwrap_or(default_clock),
    );

    let http_stub = fixture
        .seed
        .as_ref()
        .and_then(|s| s.http_stub.as_ref())
        .map(|stub| {
            let status = stub.get("status").and_then(Value::as_u64).unwrap_or(200) as u16;
            let body = stub
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            Arc::new(StubHttpClient::new(status, body))
        });

    let notifier = Arc::new(RecordingNotifier::default());

    if let Some(seed) = &fixture.seed {
        seed_backend_dir(temp.path(), seed);
    }

    let mut service = open_service(
        temp.path(),
        Arc::clone(&clock),
        http_stub.clone(),
        Arc::clone(&notifier),
        fixture.seed.as_ref(),
    );

    let mut revisions: BTreeMap<String, u64> = BTreeMap::new();
    let mut blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    for (idx, raw_step) in fixture.steps.iter().enumerate() {
        let step: ServiceAction = serde_json::from_value(raw_step.clone()).unwrap_or_else(|err| {
            panic!("{} step {idx}: decode step: {err} ({raw_step})", fixture.id)
        });

        match step.action.as_str() {
            "request" => {
                let mut params = step.params.clone().unwrap_or_default();
                if let Some(ref_name) = params
                    .remove("expectedRevisionRef")
                    .and_then(|v| v.as_str().map(str::to_owned))
                {
                    let rev = revisions.get(&ref_name).copied().unwrap_or_else(|| {
                        panic!(
                            "{} step {idx}: unknown expectedRevisionRef `{ref_name}`",
                            fixture.id
                        )
                    });
                    params.insert("expectedRevision".to_owned(), json!(rev));
                }

                let mut wire = Map::new();
                wire.insert("apiVersion".to_owned(), json!(API_VERSION));
                wire.insert("operationId".to_owned(), json!(step.operation_id));
                wire.insert("method".to_owned(), json!(step.method));
                if step.params.is_some() {
                    wire.insert("params".to_owned(), Value::Object(params));
                }

                let raw_req = serde_json::to_vec(&Value::Object(wire)).expect("marshal request");
                let raw_resp = service.handle_raw(&raw_req);

                if let Some(expect_err) = &step.expect_error {
                    assert_api_response(&fixture.id, idx, &raw_resp, None, Some(expect_err));
                    continue;
                }
                if let Some(expect_ok) = &step.expect_ok {
                    assert_api_response(&fixture.id, idx, &raw_resp, Some(expect_ok), None);
                }

                if !step.capture_revision_as.is_empty() && !step.await_domain {
                    let resp_val: Value =
                        serde_json::from_slice(&raw_resp).expect("decode response for revision");
                    let rev = resp_val["result"]["revision"].as_u64().unwrap_or_else(|| {
                        panic!(
                            "{} step {idx}: missing result.revision in {resp_val}",
                            fixture.id
                        )
                    });
                    revisions.insert(step.capture_revision_as.clone(), rev);
                }

                if step.await_domain {
                    let receipt =
                        service
                            .await_operation(&step.operation_id)
                            .unwrap_or_else(|err| {
                                panic!(
                                    "{} step {idx}: await_operation({}): {err}",
                                    fixture.id, step.operation_id
                                )
                            });
                    assert_receipt(&fixture.id, idx, &receipt, step.expect_receipt.as_ref());
                    if !step.capture_revision_as.is_empty() {
                        revisions.insert(
                            step.capture_revision_as.clone(),
                            receipt.revision.unwrap_or(0),
                        );
                    }
                    if !step.capture_blob_as.is_empty() {
                        let blob = receipt.blob.as_ref().unwrap_or_else(|| {
                            panic!("{} step {idx}: expected blob on receipt", fixture.id)
                        });
                        let bytes = read_blob_via_api(&service, &blob.token);
                        blobs.insert(step.capture_blob_as.clone(), bytes);
                    }
                    if step.await_linked_runtime
                        && let Some(rt_op) = receipt.runtime_operation_id.as_deref()
                        && !rt_op.is_empty()
                    {
                        let rt_receipt = service.await_runtime(rt_op).unwrap_or_else(|err| {
                            panic!("{} step {idx}: await_runtime({rt_op}): {err}", fixture.id)
                        });
                        assert_eq!(
                            rt_receipt.status,
                            ReceiptStatus::Succeeded,
                            "{} step {idx}: linked runtime op failed: {rt_receipt:?}",
                            fixture.id
                        );
                    }
                }

                if step.await_runtime {
                    let receipt = service
                        .await_runtime(&step.operation_id)
                        .unwrap_or_else(|err| {
                            panic!(
                                "{} step {idx}: await_runtime({}): {err}",
                                fixture.id, step.operation_id
                            )
                        });
                    assert_receipt(&fixture.id, idx, &receipt, step.expect_receipt.as_ref());
                }
            }

            "assertSnapshot" => {
                let snap = service.snapshot().expect("snapshot");
                if let Some(want) = step.expect.get("catalogRevision").and_then(Value::as_u64) {
                    assert_eq!(
                        snap.catalog.revision, want,
                        "{} step {idx}: catalogRevision mismatch",
                        fixture.id
                    );
                }
                if let Some(want) = step.expect.get("appliedGeneration").and_then(Value::as_u64) {
                    assert_eq!(
                        snap.runtime.applied_generation, want,
                        "{} step {idx}: appliedGeneration mismatch",
                        fixture.id
                    );
                }
                if let Some(want) = step.expect.get("appliedRunning").and_then(Value::as_bool) {
                    assert_eq!(
                        snap.runtime.applied_running, want,
                        "{} step {idx}: appliedRunning mismatch",
                        fixture.id
                    );
                }
                if let Some(want) = step.expect.get("desiredRunning").and_then(Value::as_bool) {
                    assert_eq!(
                        snap.runtime.desired_running, want,
                        "{} step {idx}: desiredRunning mismatch",
                        fixture.id
                    );
                }
                if let Some(want_ids) = step.expect.get("profileIds").and_then(Value::as_array) {
                    let got_ids: Vec<Value> = snap
                        .catalog
                        .profiles
                        .iter()
                        .map(|p| p.metadata.get("id").cloned().unwrap_or(Value::Null))
                        .collect();
                    assert_eq!(
                        &got_ids, want_ids,
                        "{} step {idx}: profileIds mismatch",
                        fixture.id
                    );
                }
                if let Some(want_cur) = step.expect.get("currentProfileId").and_then(Value::as_str)
                {
                    let got_cur = snap
                        .catalog
                        .settings
                        .get("currentProfileId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    assert_eq!(
                        got_cur, want_cur,
                        "{} step {idx}: currentProfileId mismatch",
                        fixture.id
                    );
                }
            }

            "assertPresentation" => {
                service.retain_applied_settings();
                let pres = service.presentation().expect("presentation");
                if let Some(want) = step.expect.get("hasActiveProfile").and_then(Value::as_bool) {
                    assert_eq!(
                        pres.has_active_profile, want,
                        "{} step {idx}: hasActiveProfile mismatch",
                        fixture.id
                    );
                }
                if let Some(want) = step.expect.get("mode").and_then(Value::as_str) {
                    assert_eq!(
                        pres.mode, want,
                        "{} step {idx}: mode mismatch (pres={pres:?})",
                        fixture.id
                    );
                }
                if let Some(want) = step
                    .expect
                    .get("globalModeEnabled")
                    .and_then(Value::as_bool)
                {
                    assert_eq!(
                        pres.global_mode_enabled, want,
                        "{} step {idx}: globalModeEnabled mismatch",
                        fixture.id
                    );
                }
                if let Some(want) = step.expect.get("themeMode").and_then(Value::as_str) {
                    assert_eq!(
                        pres.theme_mode.as_deref().unwrap_or(""),
                        want,
                        "{} step {idx}: themeMode mismatch",
                        fixture.id
                    );
                }
                if let Some(want) = step.expect.get("pureBlack").and_then(Value::as_bool) {
                    assert_eq!(
                        pres.pure_black, want,
                        "{} step {idx}: pureBlack mismatch",
                        fixture.id
                    );
                }
                if let Some(want) = step.expect.get("notificationTitle").and_then(Value::as_str) {
                    assert_eq!(
                        pres.notification_title, want,
                        "{} step {idx}: notificationTitle mismatch (pres={pres:?})",
                        fixture.id
                    );
                }
            }

            "assertHttpCalls" => {
                if let Some(want) = step.expect_count {
                    let stub = http_stub
                        .as_ref()
                        .expect("httpStub required for assertHttpCalls");
                    assert_eq!(
                        stub.call_count(),
                        want,
                        "{} step {idx}: HTTP call count mismatch",
                        fixture.id
                    );
                }
            }

            "advanceSeconds" => {
                clock.advance_seconds(step.seconds);
            }

            "checkNotices" => {
                service
                    .check_notices_rfc3339(&step.at_rfc3339)
                    .unwrap_or_else(|err| {
                        panic!(
                            "{} step {idx}: check_notices({}): {err}",
                            fixture.id, step.at_rfc3339
                        )
                    });
            }

            "assertNotices" => {
                if let Some(want) = step.expect_count {
                    assert_eq!(
                        notifier.count(),
                        want,
                        "{} step {idx}: notices count mismatch",
                        fixture.id
                    );
                }
                if let Some(first_expect) = &step.first_notice {
                    let first = notifier.first().unwrap_or_else(|| {
                        panic!("{} step {idx}: expected at least 1 notice", fixture.id)
                    });
                    if let Some(want) = first_expect.get("title").and_then(Value::as_str) {
                        assert_eq!(
                            first.title, want,
                            "{} step {idx}: notice.title mismatch",
                            fixture.id
                        );
                    }
                    if let Some(want) = first_expect.get("days").and_then(Value::as_i64) {
                        assert_eq!(
                            first.days as i64, want,
                            "{} step {idx}: notice.days mismatch",
                            fixture.id
                        );
                    }
                    if let Some(want) = first_expect.get("locale").and_then(Value::as_str) {
                        assert_eq!(
                            first.locale, want,
                            "{} step {idx}: notice.locale mismatch",
                            fixture.id
                        );
                    }
                    if let Some(want) = first_expect.get("supportUrl").and_then(Value::as_str) {
                        assert_eq!(
                            first.support_url, want,
                            "{} step {idx}: notice.supportUrl mismatch",
                            fixture.id
                        );
                    }
                }
            }

            "reopen" => {
                service.close();
                service = open_service(
                    temp.path(),
                    Arc::clone(&clock),
                    http_stub.clone(),
                    Arc::clone(&notifier),
                    fixture.seed.as_ref(),
                );
            }

            "inspectBlobZip" => {
                let data = blobs.get(&step.blob_ref).unwrap_or_else(|| {
                    panic!(
                        "{} step {idx}: missing captured blob `{}`",
                        fixture.id, step.blob_ref
                    )
                });
                let entries = list_zip_entries(data).unwrap_or_else(|err| {
                    panic!("{} step {idx}: list_zip_entries: {err:?}", fixture.id)
                });
                for want in &step.expect_entries {
                    assert!(
                        entries.iter().any(|e| e == want),
                        "{} step {idx}: zip missing `{want}` (have: {entries:?})",
                        fixture.id
                    );
                }
            }

            "restoreBackupIntoFreshApp" => {
                let data = blobs.get(&step.blob_ref).unwrap_or_else(|| {
                    panic!(
                        "{} step {idx}: missing captured blob `{}`",
                        fixture.id, step.blob_ref
                    )
                });
                let fresh_dir = TempDirGuard::new("fresh-restore");
                let fresh = open_service(
                    fresh_dir.path(),
                    Arc::new(
                        FixedClock::from_rfc3339("2026-11-01T00:00:00Z").expect("fresh clock"),
                    ),
                    None,
                    Arc::new(RecordingNotifier::default()),
                    None,
                );
                let token = upload_blob_via_api(&fresh, data);
                let resp = call_api(
                    &fresh,
                    "restore-fresh",
                    "backup.restore",
                    json!({ "token": token, "replace": step.replace }),
                );
                assert!(resp.get("error").is_none(), "backup.restore failed: {resp}");
                let receipt = fresh
                    .await_operation("restore-fresh")
                    .expect("await restore-fresh");
                assert_eq!(
                    receipt.status,
                    ReceiptStatus::Succeeded,
                    "{} step {idx}: restore-fresh failed: {receipt:?}",
                    fixture.id
                );

                if let Some(expect_src) = &step.expect_profile_source {
                    let get_resp = call_api(
                        &fresh,
                        "get-restored-profile",
                        "profile.get",
                        json!({ "profileId": expect_src.profile_id }),
                    );
                    assert!(
                        get_resp.get("error").is_none(),
                        "{} step {idx}: profile.get failed: {get_resp}",
                        fixture.id
                    );
                    assert_eq!(
                        get_resp["result"]["source"].as_str(),
                        Some(expect_src.source.as_str()),
                        "{} step {idx}: restored profile source mismatch",
                        fixture.id
                    );
                }

                if let Some(expect_setting) = &step.expect_setting_contains {
                    let snap = fresh.snapshot().expect("fresh snapshot");
                    let raw = snap
                        .catalog
                        .settings
                        .get(&expect_setting.key)
                        .map(|v| serde_json::to_string(v).expect("serialize setting"))
                        .unwrap_or_default();
                    assert!(
                        raw.contains(&expect_setting.substring),
                        "{} step {idx}: restored setting `{}` = `{raw}` missing `{}`",
                        fixture.id,
                        expect_setting.key,
                        expect_setting.substring
                    );
                }
                fresh.close();
            }

            "rejectUnsafeZipRestore" => {
                let zip_bytes =
                    build_zip_from_entries(&step.entries).expect("build unsafe zip archive");
                let target_dir = TempDirGuard::new("unsafe-restore");
                let target = open_service(
                    target_dir.path(),
                    Arc::new(
                        FixedClock::from_rfc3339("2026-11-01T00:00:00Z").expect("target clock"),
                    ),
                    None,
                    Arc::new(RecordingNotifier::default()),
                    None,
                );
                let token = upload_blob_via_api(&target, &zip_bytes);
                let rev_before = target.snapshot().expect("snapshot before").catalog.revision;
                let resp = call_api(
                    &target,
                    "unsafe-restore",
                    "backup.restore",
                    json!({ "token": token, "replace": true }),
                );
                assert!(
                    resp.get("error").is_none(),
                    "{} step {idx}: unsafe restore submit error: {resp}",
                    fixture.id
                );
                let receipt = target
                    .await_operation("unsafe-restore")
                    .expect("await unsafe-restore");
                assert_eq!(
                    receipt_status_str(receipt.status),
                    step.expect_status,
                    "{} step {idx}: unsafe zip status mismatch (receipt={receipt:?})",
                    fixture.id
                );
                assert_eq!(
                    target.snapshot().expect("snapshot after").catalog.revision,
                    rev_before,
                    "{} step {idx}: unsafe zip mutated catalog revision",
                    fixture.id
                );
                target.close();
            }

            other => panic!("{} step {idx}: unknown action `{other}`", fixture.id),
        }
    }

    service.close();
}

// ============================================================================
// Tests (NO #[ignore]!)
// ============================================================================

#[test]
fn wave2_golden_service_suite_all_scenarios() {
    let suite = GoldenSuite::from_workspace().expect("discover and validate spec/golden/");
    assert!(
        suite.service.len() >= 7,
        "expected at least 7 service golden fixtures, found {}",
        suite.service.len()
    );
    for fixture in &suite.service {
        run_service_fixture(fixture);
    }
}

#[test]
fn wave2_golden_service_preserves_large_64bit_numeric_ids_across_reopen() {
    let temp = TempDirGuard::new("large-64bit-ids");
    let clock = Arc::new(FixedClock::from_rfc3339("2026-11-01T00:00:00Z").expect("clock"));
    let notifier = Arc::new(RecordingNotifier::default());
    let service = open_service(
        temp.path(),
        Arc::clone(&clock),
        None,
        Arc::clone(&notifier),
        None,
    );

    let snap = call_api(&service, "snap-0", "authoring.snapshot", json!({}));
    assert!(snap.get("error").is_none(), "snapshot failed: {snap}");
    let rev = snap["result"]["revision"].as_u64().expect("revision");

    let replace = call_api(
        &service,
        "replace-64bit",
        "authoring.replace",
        json!({
            "expectedRevision": rev,
            "collections": {
                "customProxies": [
                    {
                        "id": 9007199254740993_i64,
                        "definition": {
                            "name": "BigIntProxy",
                            "type": "socks5",
                            "server": "example.com",
                            "port": 1080
                        }
                    }
                ]
            }
        }),
    );
    assert!(replace.get("error").is_none(), "replace failed: {replace}");
    let receipt = service
        .await_operation("replace-64bit")
        .expect("await replace-64bit");
    assert_eq!(receipt.status, ReceiptStatus::Succeeded);
    service.close();

    // Reopen from disk (`FileStore`, StorageVersion = 1) and verify exact 64-bit integer ID.
    let reopened = open_service(temp.path(), clock, None, notifier, None);
    let raw_req = serde_json::to_vec(&json!({
        "apiVersion": API_VERSION,
        "operationId": "snap-after-reopen",
        "method": "authoring.snapshot",
        "params": {}
    }))
    .expect("marshal");
    let raw_resp = reopened.handle_raw(&raw_req);
    let raw_text = String::from_utf8(raw_resp).expect("utf8 response");
    assert!(
        raw_text.contains("9007199254740993"),
        "expected exact 64-bit ID 9007199254740993 after FileStore reopen, got: {raw_text}"
    );
    reopened.close();
}
