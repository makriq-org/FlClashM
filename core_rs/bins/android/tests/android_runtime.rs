//! Host integration tests for `flclashm-android` (`AndroidBackendRuntime`) on Linux without JNI.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use flclashm::{
    ALLOWED_BACKEND_PACKAGES, AndroidBackendRuntime, AndroidPlatformBroker, EventSinkHub,
    backend_node_port_offset, valid_backend_host,
};
use flclashm_api::API_VERSION;
use flclashm_compiler::RuntimePlan;
use flclashm_service::{load_node_service_key, sha256_hex};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct MockKotlinHost {
    event_seqs: Arc<Mutex<Vec<u64>>>,
    vpn_running: Arc<AtomicBool>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl MockKotlinHost {
    fn attach(runtime: &Arc<AndroidBackendRuntime>, home: PathBuf) -> Self {
        let vpn_running = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(Mutex::new(Vec::new()));

        let rt_weak = Arc::downgrade(runtime);
        let vpn_flag = Arc::clone(&vpn_running);
        let calls_log = Arc::clone(&calls);
        let event_seqs = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&event_seqs);

        runtime.set_event_listener(Some(Arc::new(move |raw: &str| {
            let Ok(envelope) = serde_json::from_str::<Value>(raw) else {
                return;
            };
            let Some(msg) = envelope.get("data") else {
                return;
            };
            if msg["type"] == "backend" {
                recorded
                    .lock()
                    .unwrap()
                    .push(msg["data"]["seq"].as_u64().unwrap());
                return;
            }
            if msg.get("type").and_then(Value::as_str) != Some("backendPlatform") {
                return;
            }
            let Some(req) = msg.get("data") else {
                return;
            };
            let id = req
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let method = req
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let input = req.get("input").cloned().unwrap_or(Value::Null);
            calls_log.lock().unwrap().push(method.clone());

            if method == "request.cancel" {
                return;
            }

            let Some(rt) = rt_weak.upgrade() else {
                return;
            };
            let home_dir = home.clone();
            let vpn = Arc::clone(&vpn_flag);
            let rt_handle = rt.tokio_handle();
            rt_handle.spawn(async move {
                let response = match method.as_str() {
                    "permission.vpn"
                    | "service.hold"
                    | "service.release"
                    | "vpn.awake"
                    | "network.available"
                    | "network.refresh"
                    | "notification.subscription" => json!({ "id": id, "value": true }),
                    "vpn.start" => {
                        vpn.store(true, Ordering::SeqCst);
                        json!({ "id": id, "value": true })
                    }
                    "vpn.stop" => {
                        vpn.store(false, Ordering::SeqCst);
                        json!({ "id": id, "value": true })
                    }
                    "vpn.observe" => {
                        let st = if vpn.load(Ordering::SeqCst) {
                            "running"
                        } else {
                            "stopped"
                        };
                        json!({ "id": id, "value": { "state": st } })
                    }
                    "network.dns" => json!({ "id": id, "value": ["8.8.8.8"] }),
                    "network.scope" => json!({ "id": id, "value": "wifi:test" }),
                    "packages.list" => json!({
                        "id": id,
                        "value": ["com.android.settings", "com.makriq.flclash"]
                    }),
                    "device.headers" => json!({
                        "id": id,
                        "value": { "x-hwid": "host-test-01", "x-device-os": "Android" }
                    }),
                    "engine.validate" => {
                        let path = input.get("path").and_then(Value::as_str).unwrap_or("");
                        let val_req = json!({
                            "id": format!("val-{id}"),
                            "method": "backend.validate",
                            "data": {
                                "home": home_dir.to_string_lossy(),
                                "path": path,
                            }
                        });
                        let reply_str = rt.dispatch_action(&val_req.to_string()).await;
                        let reply: Value = serde_json::from_str(&reply_str).unwrap_or(Value::Null);
                        let issue = reply
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or("validation bridge error");
                        if issue.is_empty() {
                            json!({ "id": id, "value": true })
                        } else {
                            json!({ "id": id, "error": issue })
                        }
                    }
                    other => json!({ "id": id, "error": format!("unsupported: {other}") }),
                };

                let complete_action = json!({
                    "id": format!("complete-{id}"),
                    "method": "backend.platform.complete",
                    "data": response,
                });
                let _ = rt.dispatch_action(&complete_action.to_string()).await;
            });
        })));

        Self {
            vpn_running,
            calls,
            event_seqs,
        }
    }
}

fn invoke(rt: &AndroidBackendRuntime, method: &str, data: Value) -> Value {
    let raw = json!({
        "id": format!("act-{method}"),
        "method": method,
        "data": data,
    })
    .to_string();
    let reply_raw = rt.dispatch_action_blocking(&raw);
    let reply: Value = serde_json::from_str(&reply_raw).expect("valid action result json");
    assert_eq!(reply["code"], 0, "action `{method}` failed: {reply}");
    reply["data"].clone()
}

fn backend_query(rt: &AndroidBackendRuntime, op_id: &str, method: &str, params: Value) -> Value {
    let env = invoke(
        rt,
        "backend",
        json!({
            "apiVersion": API_VERSION,
            "operationId": op_id,
            "method": method,
            "params": params,
        }),
    );
    assert!(
        env.get("error").is_none() || env["error"].is_null(),
        "backend `{method}` error: {env}"
    );
    env["result"].clone()
}

fn backend_command_settled(
    rt: &AndroidBackendRuntime,
    op_id: &str,
    method: &str,
    params: Value,
) -> Value {
    let initial = backend_query(rt, op_id, method, params);
    let mut receipt = wait_receipt(rt, initial);
    if let Some(rt_op_id) = receipt
        .get("runtimeOperationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    {
        let rt_initial = backend_query(
            rt,
            &format!("get-{rt_op_id}"),
            "operation.get",
            json!({ "operationId": rt_op_id }),
        );
        receipt = wait_receipt(rt, rt_initial);
    }
    receipt
}

fn wait_receipt(rt: &AndroidBackendRuntime, mut current: Value) -> Value {
    let op_id = current["operationId"]
        .as_str()
        .expect("operationId")
        .to_owned();
    for step in 0..200 {
        if current["status"].as_str() != Some("accepted") {
            return current;
        }
        std::thread::sleep(Duration::from_millis(25));
        current = backend_query(
            rt,
            &format!("poll-{op_id}-{step}"),
            "operation.get",
            json!({ "operationId": op_id }),
        );
    }
    panic!("operation `{op_id}` did not settle: {current}");
}

#[test]
fn host_validation_and_port_offsets_match_android_flavors() {
    assert!(valid_backend_host(
        "/data/user/0/com.makriq.flclash/files",
        "com.makriq.flclash"
    ));
    assert!(valid_backend_host(
        "/data/user/0/com.makriq.flclash.rust.dev/files",
        "com.makriq.flclash.rust.dev"
    ));
    assert!(!valid_backend_host("relative/path", "com.makriq.flclash"));
    assert!(!valid_backend_host("/tmp/home", "com.evil.spoof"));

    assert_eq!(backend_node_port_offset("com.makriq.flclash"), 0);
    assert_eq!(backend_node_port_offset("com.makriq.flclash.dev"), 4096);
    assert_eq!(backend_node_port_offset("com.makriq.flclash.rust"), 16384);
    assert_eq!(
        backend_node_port_offset("com.makriq.flclash.rust.dev"),
        19456
    );
    assert_eq!(ALLOWED_BACKEND_PACKAGES.len(), 8);
}

#[test]
fn platform_broker_supports_completion_and_cancellation() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let sent = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sent_clone = Arc::clone(&sent);

    let events = Arc::new(EventSinkHub::new());
    events.set_listener(Some(Arc::new(move |raw: &str| {
        if let Ok(v) = serde_json::from_str::<Value>(raw) {
            sent_clone.lock().unwrap().push(v);
        }
    })));
    let broker = Arc::new(AndroidPlatformBroker::new(events));

    rt.block_on(async {
        // 1. Successful completion
        let b1 = Arc::clone(&broker);
        let s1 = Arc::clone(&sent);
        let completer = tokio::spawn(async move {
            loop {
                let maybe_id = s1.lock().unwrap().iter().find_map(|v| {
                    let req = v.get("data")?.get("data")?;
                    (req.get("method")?.as_str() == Some("permission.vpn"))
                        .then(|| req.get("id")?.as_str().map(str::to_owned))
                        .flatten()
                });
                if let Some(id) = maybe_id {
                    assert!(b1.complete(&json!({ "id": id, "value": true })));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let ans = broker
            .call("permission.vpn", Value::Null, Duration::from_secs(2), None)
            .await
            .expect("permission.vpn reply");
        assert_eq!(ans, Value::Bool(true));
        completer.await.unwrap();

        // 2. Cancellation emits `request.cancel`
        let cancel = CancellationToken::new();
        let c_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            c_trigger.cancel();
        });
        let err = broker
            .call(
                "vpn.start",
                json!({ "generation": 1 }),
                Duration::from_secs(5),
                Some(cancel),
            )
            .await
            .expect_err("cancelled call must fail");
        assert!(err.contains("cancelled"));

        let saw_cancel = sent.lock().unwrap().iter().any(|v| {
            v.get("data")
                .and_then(|d| d.get("data"))
                .and_then(|d| d.get("method"))
                .and_then(Value::as_str)
                == Some("request.cancel")
        });
        assert!(
            saw_cancel,
            "broker must emit request.cancel on cancellation"
        );
    });
}

#[test]
fn full_lifecycle_open_profile_runtime_validate_live_patch_and_reset() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().to_path_buf();
    let runtime = Arc::new(AndroidBackendRuntime::new());
    let mock_host = MockKotlinHost::attach(&runtime, home.clone());

    // Standalone `backend.validate` works before `backend.open` (simulating `:validator` process).
    let val_dir = home.join("backend").join("validation");
    fs::create_dir_all(&val_dir).unwrap();
    let good_file = val_dir.join("config-good.json");
    fs::write(
        &good_file,
        br#"{"dns":{"enable":false},"rules":["MATCH,DIRECT"]}"#,
    )
    .unwrap();
    let good_issue = invoke(
        &runtime,
        "backend.validate",
        json!({ "home": home.to_string_lossy(), "path": good_file.to_string_lossy() }),
    );
    assert_eq!(good_issue, Value::String(String::new()));

    let bad_file = val_dir.join("config-bad.json");
    fs::write(
        &bad_file,
        br#"{"dns":{"enable":false},"rules":["MATCH,missing-outbound"]}"#,
    )
    .unwrap();
    let bad_issue = invoke(
        &runtime,
        "backend.validate",
        json!({ "home": home.to_string_lossy(), "path": bad_file.to_string_lossy() }),
    );
    assert!(
        bad_issue
            .as_str()
            .unwrap_or("")
            .contains("missing-outbound"),
        "expected missing-outbound error, got {bad_issue}"
    );

    // Path traversal outside `<home>/backend/validation/config-*` must be rejected.
    let outside = home.join("other.json");
    fs::write(&outside, b"{}").unwrap();
    let traversal = invoke(
        &runtime,
        "backend.validate",
        json!({ "home": home.to_string_lossy(), "path": outside.to_string_lossy() }),
    );
    assert_eq!(
        traversal,
        Value::String("invalid validation path".to_owned())
    );

    // Open full backend
    let opened = invoke(
        &runtime,
        "backend.open",
        json!({
            "home": home.to_string_lossy(),
            "sdk": 35,
            "abi": "x86_64",
            "package": "com.makriq.flclash.rust.dev",
            "executables": {},
            "legacy": {},
            "legacyRunning": false,
            "timeZone": "UTC",
            "utcOffset": 0,
            "userAgent": "FlClashM/test",
            "certificates": [],
        }),
    );
    assert_eq!(opened, Value::Bool(true));
    assert_eq!(
        invoke(&runtime, "getIsInit", Value::Null),
        Value::Bool(true)
    );

    // Patch settings for VPN enabled (without mixed-port) and offline DNS disabled
    let patch_receipt = backend_command_settled(
        &runtime,
        "op-settings-1",
        "settings.patch",
        json!({
            "patch": {
                "appSetting": { "testUrl": "" },
                "vpnProps": { "enable": true, "ipv6": false },
                "patchClashConfig": {
                    "dns": {
                        "enable": false,
                        "nameserver-policy": {},
                        "fallback-filter": { "geoip": false, "geosite": [] }
                    }
                }
            }
        }),
    );
    assert_eq!(patch_receipt["status"], "succeeded");

    // Upload and import a profile with emoji in label (verifying UTF-8 preservation)
    let yaml_source = "ipv6: false\ndns: {enable: false}\nrules: ['MATCH,DIRECT']\n";
    let token = backend_query(&runtime, "blob-1", "blob.create", json!({}))["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = backend_query(
        &runtime,
        "blob-2",
        "blob.append",
        json!({
            "token": token,
            "offset": 0,
            "data": BASE64_STANDARD.encode(yaml_source.as_bytes()),
        }),
    );
    let import_receipt = backend_command_settled(
        &runtime,
        "op-import-1",
        "profile.import.file",
        json!({
            "token": token,
            "metadata": { "id": "p-emoji", "label": "Профиль 🚀" },
            "select": true,
        }),
    );
    assert_eq!(import_receipt["status"], "succeeded");
    assert_eq!(runtime.get_current_profile_name(), "Профиль 🚀");

    // Verify invalid YAML error starts with `yaml:` (E2E contract)
    let bad_tok = backend_query(&runtime, "blob-bad-1", "blob.create", json!({}))["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = backend_query(
        &runtime,
        "blob-bad-2",
        "blob.append",
        json!({
            "token": bad_tok,
            "offset": 0,
            "data": BASE64_STANDARD.encode(b"proxies: [unterminated"),
        }),
    );
    let bad_import = backend_command_settled(
        &runtime,
        "op-import-bad",
        "profile.import.file",
        json!({
            "token": bad_tok,
            "metadata": { "id": "p-bad", "label": "Bad" },
            "select": false,
        }),
    );
    assert_eq!(bad_import["status"], "failed");
    assert!(
        bad_import["error"]
            .as_str()
            .unwrap_or("")
            .starts_with("yaml:"),
        "invalid YAML must start with `yaml:`, got: {bad_import}"
    );

    // Start runtime -> invokes service.hold, permission.vpn, engine.validate, vpn.start, vpn.observe, vpn.awake, service.release
    let start_receipt = backend_command_settled(&runtime, "op-start-1", "runtime.start", json!({}));
    assert_eq!(start_receipt["status"], "succeeded", "{start_receipt}");
    assert!(mock_host.vpn_running.load(Ordering::SeqCst));

    let snap_after_start = backend_query(&runtime, "snap-1", "snapshot", json!({}));
    assert_eq!(snap_after_start["runtime"]["observed"]["state"], "running");
    let started_at = snap_after_start["runtime"]["startedAt"].as_i64().unwrap();
    let gen_before = snap_after_start["runtime"]["appliedGeneration"]
        .as_u64()
        .unwrap();

    // Live mode patch must NOT restart the VPN (`startedAt` stays identical!)
    let live_patch = backend_command_settled(
        &runtime,
        "op-mode-direct",
        "settings.patch",
        json!({ "patch": { "patchClashConfig": { "mode": "direct" } } }),
    );
    assert_eq!(live_patch["status"], "succeeded", "{live_patch}");
    let snap_after_mode = backend_query(&runtime, "snap-2", "snapshot", json!({}));
    assert!(
        snap_after_mode["runtime"]["appliedGeneration"]
            .as_u64()
            .unwrap()
            > gen_before
    );
    assert_eq!(
        snap_after_mode["runtime"]["startedAt"].as_i64().unwrap(),
        started_at,
        "live mode change must not restart the VPN"
    );
    let view = backend_query(&runtime, "view-1", "runtime.view", json!({}));
    assert_eq!(view["config"]["mode"], "direct");

    // Getters & diagnostics
    let vpn_opts: Value = serde_json::from_str(&runtime.get_android_vpn_options()).unwrap();
    assert_eq!(vpn_opts["enable"], true);
    assert_eq!(vpn_opts["dnsServerAddress"], "172.19.0.2");
    assert_eq!(vpn_opts["ipv4Address"], "172.19.0.1/30");

    let traffic: Value = serde_json::from_str(&runtime.get_traffic()).unwrap();
    assert!(traffic.get("up").is_some() && traffic.get("down").is_some());
    let total: Value = serde_json::from_str(&runtime.get_total_traffic()).unwrap();
    assert!(total.get("up").is_some() && total.get("down").is_some());

    let rt_snap = invoke(&runtime, "getRuntimeSnapshot", Value::Null);
    assert_eq!(rt_snap["running"], true);
    let rules = rt_snap["config"]["rule"].as_array().unwrap();
    assert_eq!(rules.last().and_then(Value::as_str), Some("MATCH,DIRECT"));

    let filters = invoke(&runtime, "validateFilters", json!(["^foo.*$", "[invalid"]));
    assert_eq!(filters[0], "");
    assert!(!filters[1].as_str().unwrap_or("").is_empty());

    // Stop and data.reset
    let stop_receipt = backend_command_settled(&runtime, "op-stop-1", "runtime.stop", json!({}));
    assert_eq!(stop_receipt["status"], "succeeded");
    assert!(!mock_host.vpn_running.load(Ordering::SeqCst));

    let reset_receipt = backend_command_settled(&runtime, "op-reset-1", "data.reset", json!({}));
    assert_eq!(reset_receipt["status"], "succeeded");

    let called_methods = mock_host.calls.lock().unwrap().clone();
    for expected in [
        "service.hold",
        "service.release",
        "permission.vpn",
        "engine.validate",
        "vpn.start",
        "vpn.stop",
        "vpn.observe",
    ] {
        assert!(
            called_methods.iter().any(|m| m == expected),
            "missing expected platform call `{expected}` in {called_methods:?}"
        );
    }

    let _ = invoke(&runtime, "shutdown", Value::Null);
}

#[test]
fn migrates_existing_go_storage_v1_and_legacy_preferences_without_loss() {
    // Part A: Existing Go StorageVersion=1 directory (profiles.json, backend-v1.json,
    // application-v1.json, sources/<sha256>.yaml, node-service.key).
    let dir_v1 = TempDir::new().unwrap();
    let home_v1 = dir_v1.path().to_path_buf();
    let backend_dir = home_v1.join("backend");
    let sources_dir = backend_dir.join("sources");
    fs::create_dir_all(&sources_dir).unwrap();

    let fixed_key = [0x42u8; 32];
    fs::write(backend_dir.join("node-service.key"), fixed_key).unwrap();

    let profile_text = "proxies:\n  - {name: DirectNode, type: direct}\nproxy-groups:\n  - {name: Proxy, type: select, proxies: [DirectNode, DIRECT]}\nrules:\n  - MATCH,Proxy\n";
    let digest = sha256_hex(profile_text.as_bytes());
    fs::write(sources_dir.join(format!("{digest}.yaml")), profile_text).unwrap();

    let go_profiles_json = json!({
        "version": 1,
        "revision": 7,
        "migrated": true,
        "settings": {
            "currentProfileId": "go-prof-1",
            "patchClashConfig": { "mode": "rule", "mixed-port": 7890 },
            "themeProps": { "themeMode": "dark", "pureBlack": true }
        },
        "profiles": [
            {
                "sourceMissing": false,
                "revision": 7,
                "digest": digest,
                "metadata": {
                    "id": "go-prof-1",
                    "label": "Go Migrated 🌐",
                    "type": "file",
                    "selectedMap": { "Proxy": "DirectNode" }
                }
            }
        ]
    });
    fs::write(
        backend_dir.join("profiles.json"),
        serde_json::to_vec_pretty(&go_profiles_json).unwrap(),
    )
    .unwrap();

    let sealed = RuntimePlan::seal(
        5,
        &json!({
            "config": { "mode": "rule", "rules": ["MATCH,DIRECT"] },
            "selected-map": { "Proxy": "DirectNode" },
            "coreState": { "current-profile-name": "Go Migrated 🌐", "vpn-props": { "enable": true } },
            "nodes": []
        }),
        Vec::new(),
    )
    .unwrap();
    let go_runtime_json = json!({
        "version": 1,
        "generation": 5,
        "sequence": 12,
        "desired": { "running": false, "input": { "version": 1, "settings": {} } },
        "applied": {
            "plan": sealed.to_plan_data(),
            "input": { "version": 1, "settings": {} },
            "running": false,
            "nodes": {}
        },
        "receipts": []
    });
    fs::write(
        backend_dir.join("backend-v1.json"),
        serde_json::to_vec_pretty(&go_runtime_json).unwrap(),
    )
    .unwrap();

    let go_app_json = json!({
        "version": 1,
        "noticesMigrated": true,
        "subscriptionNotices": { "go-prof-1": 1900000000 },
        "bootstrapComplete": true,
        "legacyResume": false,
        "legacyTimeZone": "Europe/Moscow",
        "legacyUtcOffset": 10800,
        "receipts": []
    });
    fs::write(
        backend_dir.join("application-v1.json"),
        serde_json::to_vec_pretty(&go_app_json).unwrap(),
    )
    .unwrap();

    let rt_v1 = Arc::new(AndroidBackendRuntime::new());
    let _host_v1 = MockKotlinHost::attach(&rt_v1, home_v1.clone());
    let opened = invoke(
        &rt_v1,
        "backend.open",
        json!({
            "home": home_v1.to_string_lossy(),
            "sdk": 35,
            "abi": "arm64-v8a",
            "package": "com.makriq.flclash",
            "executables": {},
            "legacy": {},
            "legacyRunning": false,
            "timeZone": "UTC",
            "utcOffset": 0,
            "userAgent": "FlClashM/migration-test",
            "certificates": [],
            "validateViaHost": false,
        }),
    );
    assert_eq!(opened, Value::Bool(true));

    // node-service.key must remain untouched
    assert_eq!(load_node_service_key(&backend_dir).unwrap(), fixed_key);

    let snap = backend_query(&rt_v1, "m-snap", "snapshot", json!({}));
    assert_eq!(snap["catalog"]["revision"], 7);
    assert_eq!(snap["catalog"]["settings"]["currentProfileId"], "go-prof-1");
    assert_eq!(snap["catalog"]["settings"]["themeProps"]["pureBlack"], true);
    assert_eq!(snap["runtime"]["generation"], 5);
    assert_eq!(snap["runtime"]["appliedGeneration"], 5);

    let prof = backend_query(
        &rt_v1,
        "m-prof",
        "profile.get",
        json!({ "profileId": "go-prof-1" }),
    );
    assert_eq!(prof["source"], profile_text);
    assert_eq!(prof["metadata"]["label"], "Go Migrated 🌐");
    assert_eq!(prof["metadata"]["selectedMap"]["Proxy"], "DirectNode");

    let _ = invoke(&rt_v1, "shutdown", Value::Null);

    // Part B: Fresh Rust backend migrating legacy FlutterSharedPreferences + profiles/<id>.yaml
    let dir_legacy = TempDir::new().unwrap();
    let home_legacy = dir_legacy.path().to_path_buf();
    let legacy_profiles_dir = home_legacy.join("profiles");
    fs::create_dir_all(&legacy_profiles_dir).unwrap();
    let legacy_yaml = "dns: {enable: false}\nrules: ['MATCH,DIRECT']\n";
    fs::write(legacy_profiles_dir.join("legacy-1.yaml"), legacy_yaml).unwrap();

    let legacy_prefs = json!({
        "currentProfileId": "legacy-1",
        "profiles": [
            {
                "id": "legacy-1",
                "label": "Legacy SharedPrefs",
                "selectedMap": { "Select": "DIRECT" }
            }
        ],
        "patchClashConfig": { "mode": "direct" },
        "themeProps": { "themeMode": "light", "pureBlack": false }
    });

    let rt_legacy = Arc::new(AndroidBackendRuntime::new());
    let _host_legacy = MockKotlinHost::attach(&rt_legacy, home_legacy.clone());
    let opened_legacy = invoke(
        &rt_legacy,
        "backend.open",
        json!({
            "home": home_legacy.to_string_lossy(),
            "sdk": 29,
            "abi": "x86_64",
            "package": "com.makriq.flclash",
            "executables": {},
            "legacy": legacy_prefs,
            "legacyRunning": false,
            "timeZone": "UTC",
            "utcOffset": 0,
            "userAgent": "FlClashM/legacy-test",
            "certificates": [],
            "validateViaHost": false,
        }),
    );
    assert_eq!(opened_legacy, Value::Bool(true));

    let legacy_snap = backend_query(&rt_legacy, "l-snap", "snapshot", json!({}));
    assert_eq!(legacy_snap["catalog"]["migrated"], true);
    assert_eq!(
        legacy_snap["catalog"]["settings"]["currentProfileId"],
        "legacy-1"
    );
    assert_eq!(
        legacy_snap["catalog"]["settings"]["patchClashConfig"]["mode"],
        "direct"
    );
    let legacy_prof = backend_query(
        &rt_legacy,
        "l-prof",
        "profile.get",
        json!({ "profileId": "legacy-1" }),
    );
    assert_eq!(legacy_prof["source"], legacy_yaml);
    assert_eq!(legacy_prof["metadata"]["label"], "Legacy SharedPrefs");
    assert_eq!(legacy_prof["metadata"]["selectedMap"]["Select"], "DIRECT");

    let _ = invoke(&rt_legacy, "shutdown", Value::Null);
}

#[test]
fn legacy_go_package_list_cache_and_compile_cancellation() {
    use flclashm::compiler::AndroidProfileCompiler;
    use flclashm_compiler::{CompilerError, md5_hex};
    use flclashm_coordinator::AsyncPlanCompiler;
    use flclashm_service::RustlsHttpClient;

    let dir = TempDir::new().unwrap();
    let home = dir.path().to_path_buf();
    let profiles_dir = home.join("profiles");

    // 1. Pre-populate legacy Go package-list cache at profiles/providers/<id>/packages/<md5(url)>
    let pkg_url = "http://127.0.0.1:9/offline-packages.txt";
    let go_pkg_dir = profiles_dir
        .join("providers")
        .join("p-go-cache")
        .join("packages");
    fs::create_dir_all(&go_pkg_dir).unwrap();
    fs::write(
        go_pkg_dir.join(md5_hex(pkg_url.as_bytes())),
        "com.example.cached\n",
    )
    .unwrap();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let events = Arc::new(EventSinkHub::new());
    let broker = Arc::new(AndroidPlatformBroker::new(Arc::clone(&events)));

    // Respond to packages.list with installed packages so compilation completes.
    let broker_for_ev = Arc::clone(&broker);
    let rt_handle = rt.handle().clone();
    events.set_listener(Some(Arc::new(move |raw: &str| {
        let Ok(env) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let Some(req) = env.get("data").and_then(|d| d.get("data")) else {
            return;
        };
        if req.get("method").and_then(Value::as_str) == Some("packages.list")
            && let Some(id) = req.get("id").and_then(Value::as_str)
        {
            let b = Arc::clone(&broker_for_ev);
            let id = id.to_owned();
            rt_handle.spawn(async move {
                b.complete(&json!({ "id": id, "value": ["com.example.cached"] }));
            });
        }
    })));

    let compiler = AndroidProfileCompiler::new(
        home.clone(),
        profiles_dir.clone(),
        vec!["com.makriq.flclash".to_owned()],
        0,
        [0x5au8; 32],
        "FlClashM/test".to_owned(),
        Arc::new(RustlsHttpClient::new()),
        Arc::clone(&broker),
        rt.handle().clone(),
        false,
    );

    let input = json!({
        "version": 1,
        "capabilities": {
            "platform": "android",
            "homeDir": home.to_string_lossy(),
            "profilesDir": profiles_dir.to_string_lossy(),
            "selfPackages": ["com.makriq.flclash"]
        },
        "profile": {
            "id": "p-go-cache",
            "text": format!(
                "dns: {{enable: false}}\ntun:\n  exclude-package-url:\n    - {pkg_url}\nrules:\n  - MATCH,DIRECT\n"
            ),
            "metadata": { "id": "p-go-cache", "label": "Cached" }
        },
        "settings": {}
    });
    let compiled = rt
        .block_on(compiler.compile_plan(&input, 1, CancellationToken::new()))
        .expect("compile must hit legacy Go package-list cache without network");
    assert!(
        compiled.payload_json().contains("com.example.cached"),
        "compiled config must contain package from legacy Go cache, got: {}",
        compiled.payload_json()
    );

    // 2. Cancellation must abort a blocked packages.list broker call promptly.
    events.set_listener(Some(Arc::new(|_: &str| {})));
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let start = std::time::Instant::now();
    let input_wildcard = json!({
        "version": 1,
        "capabilities": {
            "platform": "android",
            "homeDir": home.to_string_lossy(),
            "profilesDir": profiles_dir.to_string_lossy(),
            "selfPackages": ["com.makriq.flclash"]
        },
        "profile": {
            "id": "p-cancel",
            "text": "dns: {enable: false}\ntun:\n  exclude-package:\n    - com.example.*\nrules:\n  - MATCH,DIRECT\n",
            "metadata": { "id": "p-cancel", "label": "Cancel" }
        },
        "settings": {}
    });
    let cancelled = rt.block_on(async {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            cancel_trigger.cancel();
        });
        compiler.compile_plan(&input_wildcard, 2, cancel).await
    });
    assert!(
        matches!(cancelled, Err(CompilerError::ValidationFailed(ref msg)) if msg.contains("cancelled")),
        "expected cancelled compile error, got: {cancelled:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "cancellation must interrupt compilation promptly, elapsed={:?}",
        start.elapsed()
    );
}

#[test]
fn app_isolation_reports_factual_runtime_status() {
    use flclashm::runtime::build_app_isolation_options;

    let compiled = json!({
        "profileId": "p1",
        "mode": "strict",
        "source": "profile",
        "hasAppRules": true,
    });

    // Stopped TUN -> inactive
    let stopped = build_app_isolation_options(Some(&compiled), 35, false);
    assert_eq!(stopped["mode"], "strict");
    assert_eq!(stopped["source"], "profile");
    assert_eq!(stopped["profileId"], "p1");
    assert_eq!(stopped["hasAppRules"], true);
    assert_eq!(stopped["capability"], "android");
    assert_eq!(stopped["status"], "inactive");
    assert!(stopped.get("detail").is_none());

    // Running TUN on API 35 -> unavailable until Concord host policy hook exists
    let running_35 = build_app_isolation_options(Some(&compiled), 35, true);
    assert_eq!(running_35["status"], "unavailable");
    assert_eq!(running_35["capability"], "android");
    assert!(
        running_35["detail"]
            .as_str()
            .unwrap_or("")
            .contains("Concord host policy hook")
    );

    // Running TUN on API 28 -> limited (procfs)
    let running_28 = build_app_isolation_options(Some(&compiled), 28, true);
    assert_eq!(running_28["status"], "limited");
    assert_eq!(running_28["capability"], "procfs");
    assert!(
        running_28["detail"]
            .as_str()
            .unwrap_or("")
            .contains("/proc/net")
    );

    // Mode off -> off even while TUN active
    let off_compiled = json!({ "mode": "off", "source": "user" });
    let running_off = build_app_isolation_options(Some(&off_compiled), 35, true);
    assert_eq!(running_off["status"], "off");
    assert!(running_off.get("detail").is_none());

    // Unknown SDK (<= 0) -> unavailable
    let no_cap = build_app_isolation_options(Some(&compiled), 0, false);
    assert_eq!(no_cap["capability"], "none");
    assert_eq!(no_cap["status"], "unavailable");
}

#[test]
fn tunnel_http_request_routes_through_concord_streams_to_file_and_cleans_up_on_overflow() {
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, TcpListener};

    let dir = TempDir::new().unwrap();
    let home = dir.path().to_path_buf();
    let runtime = Arc::new(AndroidBackendRuntime::new());
    let _host = MockKotlinHost::attach(&runtime, home.clone());

    assert_eq!(
        invoke(
            &runtime,
            "backend.open",
            json!({
                "home": home.to_string_lossy(),
                "sdk": 35,
                "abi": "x86_64",
                "package": "com.makriq.flclash.rust.dev",
                "executables": {},
                "legacy": {},
                "legacyRunning": false,
                "timeZone": "UTC",
                "utcOffset": 0,
                "userAgent": "FlClashM/tunnel-test",
                "certificates": [],
                "validateViaHost": false,
            }),
        ),
        Value::Bool(true)
    );

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();

    // 1. While Concord is stopped, tunnelHTTPRequest must refuse rather than silently bypass tunnel.
    let stopped_resp = invoke(
        &runtime,
        "tunnelHTTPRequest",
        Value::String(
            json!({
                "url": format!("http://{addr}/hello"),
                "timeout-millis": 5000,
                "max-response-len": 4096,
            })
            .to_string(),
        ),
    );
    assert!(
        stopped_resp["error"]
            .as_str()
            .unwrap_or("")
            .contains("concord loopback tunnel listener"),
        "stopped engine must reject tunnelHTTPRequest instead of dialing direct: {stopped_resp}"
    );

    // Start Concord with a direct-match profile (mixed-port 0 so private internal SOCKS5 is used).
    let patch = backend_command_settled(
        &runtime,
        "t-patch",
        "settings.patch",
        json!({
            "patch": {
                "vpnProps": { "enable": true, "ipv6": false },
                "patchClashConfig": {
                    "mixed-port": 0,
                    "dns": {
                        "enable": false,
                        "nameserver-policy": {},
                        "fallback-filter": { "geoip": false, "geosite": [] }
                    }
                }
            }
        }),
    );
    assert_eq!(patch["status"], "succeeded");
    let tok = backend_query(&runtime, "t-blob-1", "blob.create", json!({}))["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = backend_query(
        &runtime,
        "t-blob-2",
        "blob.append",
        json!({
            "token": tok,
            "offset": 0,
            "data": BASE64_STANDARD.encode(b"dns: {enable: false}\nrules: ['MATCH,DIRECT']\n"),
        }),
    );
    let imp = backend_command_settled(
        &runtime,
        "t-imp",
        "profile.import.file",
        json!({
            "token": tok,
            "metadata": { "id": "p-tun", "label": "TunnelTest" },
            "select": true,
        }),
    );
    assert_eq!(imp["status"], "succeeded");
    let started = backend_command_settled(&runtime, "t-start", "runtime.start", json!({}));
    assert_eq!(started["status"], "succeeded");

    // Verify getAndroidVpnOptions includes factual appIsolation (inactive because TUN fd not attached).
    let vpn_opts: Value = serde_json::from_str(&runtime.get_android_vpn_options()).unwrap();
    assert_eq!(vpn_opts["appIsolation"]["status"], "inactive");
    assert_eq!(vpn_opts["appIsolation"]["capability"], "android");

    let server = std::thread::spawn(move || {
        for _ in 0..3 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            if req.starts_with("GET /redir ") {
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/payload\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            } else if req.starts_with("GET /payload ") {
                let body = b"streamed-via-concord-socks5";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(body);
            } else {
                let body = vec![b'X'; 2048];
                let resp =
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes());
                let chunk = format!("{:x}\r\n", body.len());
                let _ = stream.write_all(chunk.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.write_all(b"\r\n0\r\n\r\n");
            }
        }
    });

    // 2. Stream through Concord internal SOCKS5 to target-path with redirect & final-url.
    let target_ok = home.join("download-ok.bin");
    let ok_resp = invoke(
        &runtime,
        "tunnelHTTPRequest",
        Value::String(
            json!({
                "url": format!("http://{addr}/redir"),
                "timeout-millis": 10_000,
                "max-response-len": 4096,
                "target-path": target_ok.to_string_lossy(),
            })
            .to_string(),
        ),
    );
    assert!(
        ok_resp.get("error").is_none(),
        "unexpected error: {ok_resp}"
    );
    assert_eq!(ok_resp["status-code"], 200);
    assert_eq!(ok_resp["final-url"], format!("http://{addr}/payload"));
    assert_eq!(ok_resp["written-len"], 27);
    assert_eq!(
        fs::read(&target_ok).unwrap(),
        b"streamed-via-concord-socks5"
    );

    // 3. Overflowing target-path must return error AND delete partial file on disk.
    let target_overflow = home.join("download-overflow.bin");
    let overflow_resp = invoke(
        &runtime,
        "tunnelHTTPRequest",
        Value::String(
            json!({
                "url": format!("http://{addr}/big"),
                "timeout-millis": 10_000,
                "max-response-len": 256,
                "target-path": target_overflow.to_string_lossy(),
            })
            .to_string(),
        ),
    );
    assert!(
        overflow_resp["error"]
            .as_str()
            .is_some_and(|e| !e.is_empty()),
        "expected overflow error, got: {overflow_resp}"
    );
    assert!(
        !target_overflow.exists(),
        "partial file at target-path must be deleted on size overflow"
    );

    let _ = server.join();
    let _ = invoke(&runtime, "shutdown", Value::Null);
}

#[test]
fn package_list_http_cancellation_background_refresh_and_broker_drop_cleanup() {
    use std::io::{Read as _, Write as _};
    use std::net::{Ipv4Addr, TcpListener};

    use flclashm::compiler::AndroidProfileCompiler;
    use flclashm_compiler::{CompilerError, md5_hex};
    use flclashm_coordinator::AsyncPlanCompiler;
    use flclashm_service::RustlsHttpClient;

    let dir = TempDir::new().unwrap();
    let home = dir.path().to_path_buf();
    let profiles_dir = home.join("profiles");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let events = Arc::new(EventSinkHub::new());
    let broker = Arc::new(AndroidPlatformBroker::new(Arc::clone(&events)));

    // 1. Verify PendingGuard removes pending entry and emits request.cancel on external future drop.
    let cancel_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let cancel_events_clone = Arc::clone(&cancel_events);
    events.set_listener(Some(Arc::new(move |raw: &str| {
        if let Ok(env) = serde_json::from_str::<Value>(raw)
            && let Some(req) = env.get("data").and_then(|d| d.get("data"))
            && req.get("method").and_then(Value::as_str) == Some("request.cancel")
            && let Some(id) = req.get("id").and_then(Value::as_str)
        {
            cancel_events_clone.lock().unwrap().push(id.to_owned());
        }
    })));
    let timed_out = rt.block_on(async {
        tokio::time::timeout(
            Duration::from_millis(50),
            broker.call("service.release", json!({}), Duration::from_secs(60), None),
        )
        .await
    });
    assert!(timed_out.is_err());
    assert_eq!(
        cancel_events.lock().unwrap().len(),
        1,
        "dropping broker future externally must still emit request.cancel"
    );

    // 2. Active HTTP package-list download must be interrupted promptly on cancellation.
    let stall_ln = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let stall_addr = stall_ln.local_addr().unwrap();
    stall_ln.set_nonblocking(true).unwrap();
    let server_saw_eof = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let eof_flag = Arc::clone(&server_saw_eof);
    let (req_tx, req_rx) = std::sync::mpsc::channel::<()>();
    let stall_srv = std::thread::spawn(move || {
        let accept_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut accepted = None;
        while std::time::Instant::now() < accept_deadline {
            match stall_ln.accept() {
                Ok((stream, _)) => {
                    accepted = Some(stream);
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        if let Some(mut stream) = accepted {
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut buf = [0u8; 512];
            if stream.read(&mut buf).is_ok_and(|n| n > 0) {
                let _ = req_tx.send(());
            }
            let mut sink = [0u8; 64];
            loop {
                match stream.read(&mut sink) {
                    Ok(0) => {
                        eof_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        break;
                    }
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
        }
    });

    let broker_for_ev = Arc::clone(&broker);
    let rt_handle = rt.handle().clone();
    events.set_listener(Some(Arc::new(move |raw: &str| {
        let Ok(env) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let Some(req) = env.get("data").and_then(|d| d.get("data")) else {
            return;
        };
        if req.get("method").and_then(Value::as_str) == Some("packages.list")
            && let Some(id) = req.get("id").and_then(Value::as_str)
        {
            let b = Arc::clone(&broker_for_ev);
            let id = id.to_owned();
            rt_handle.spawn(async move {
                b.complete(&json!({ "id": id, "value": ["com.example.old", "com.example.new"] }));
            });
        }
    })));

    let compiler = AndroidProfileCompiler::new(
        home.clone(),
        profiles_dir.clone(),
        vec!["com.makriq.flclash".to_owned()],
        0,
        [0x5au8; 32],
        "FlClashM/test".to_owned(),
        Arc::new(RustlsHttpClient::new()),
        Arc::clone(&broker),
        rt.handle().clone(),
        false,
    );

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let stall_input = json!({
        "version": 1,
        "capabilities": {
            "platform": "android",
            "homeDir": home.to_string_lossy(),
            "profilesDir": profiles_dir.to_string_lossy(),
            "selfPackages": ["com.makriq.flclash"]
        },
        "profile": {
            "id": "p-http-cancel",
            "text": format!("dns: {{enable: false}}\ntun:\n  exclude-package-url:\n    - http://{stall_addr}/slow.txt\nrules:\n  - MATCH,DIRECT\n"),
            "metadata": { "id": "p-http-cancel", "label": "Slow" }
        },
        "settings": {}
    });
    let start = std::time::Instant::now();
    let cancelled = rt.block_on(async {
        tokio::task::spawn_blocking(move || {
            let _ = req_rx.recv_timeout(Duration::from_secs(5));
            cancel_trigger.cancel();
        });
        compiler.compile_plan(&stall_input, 1, cancel).await
    });
    assert!(
        matches!(cancelled, Err(CompilerError::ValidationFailed(ref msg)) if msg.contains("cancelled")),
        "expected cancelled HTTP compile error, got: {cancelled:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "HTTP download cancellation must finish promptly, elapsed={:?}",
        start.elapsed()
    );
    stall_srv.join().unwrap();
    assert!(
        server_saw_eof.load(std::sync::atomic::Ordering::SeqCst),
        "cancelling compile_plan must close the underlying HTTP socket cleanly (EOF, not timeout)"
    );

    // 3. Cached Go package-list returns immediately AND schedules background refresh updating the file.
    let refresh_ln = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let refresh_addr = refresh_ln.local_addr().unwrap();
    let refresh_url = format!("http://{refresh_addr}/pkgs.txt");
    let go_pkg_path = profiles_dir
        .join("providers")
        .join("p-refresh")
        .join("packages")
        .join(md5_hex(refresh_url.as_bytes()));
    fs::create_dir_all(go_pkg_path.parent().unwrap()).unwrap();
    fs::write(&go_pkg_path, "com.example.old\n").unwrap();

    let refresh_srv = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = refresh_ln.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let body = b"com.example.new\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(body);
        }
    });

    let refresh_input = json!({
        "version": 1,
        "capabilities": {
            "platform": "android",
            "homeDir": home.to_string_lossy(),
            "profilesDir": profiles_dir.to_string_lossy(),
            "selfPackages": ["com.makriq.flclash"]
        },
        "profile": {
            "id": "p-refresh",
            "text": format!("dns: {{enable: false}}\ntun:\n  exclude-package-url:\n    - {refresh_url}\nrules:\n  - MATCH,DIRECT\n"),
            "metadata": { "id": "p-refresh", "label": "Refresh" }
        },
        "settings": {}
    });
    let compiled = rt
        .block_on(compiler.compile_plan(&refresh_input, 2, CancellationToken::new()))
        .expect("cached compile must succeed immediately");
    assert!(compiled.payload_json().contains("com.example.old"));
    let _ = refresh_srv.join();
    // Wait briefly for atomic rename to complete in background worker.
    for _ in 0..40 {
        if fs::read_to_string(&go_pkg_path)
            .unwrap_or_default()
            .contains("com.example.new")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        fs::read_to_string(&go_pkg_path).unwrap().trim(),
        "com.example.new",
        "background refresh must update the cached Go package-list file on disk"
    );

    // 4. Package-list fetched during temporary validation is reused across profile IDs
    // without a second HTTP download during runtime start.
    let once_ln = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let once_addr = once_ln.local_addr().unwrap();
    let once_url = format!("http://{once_addr}/once.txt");
    let once_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let once_hits_srv = Arc::clone(&once_hits);
    once_ln.set_nonblocking(true).unwrap();
    let once_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let once_stop_srv = Arc::clone(&once_stop);
    let once_srv = std::thread::spawn(move || {
        while !once_stop_srv.load(std::sync::atomic::Ordering::SeqCst) {
            match once_ln.accept() {
                Ok((mut stream, _)) => {
                    once_hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let body = b"com.example.new\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.write_all(body);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    for (gen_no, pid) in [(3u64, "validation"), (4u64, "fixture")] {
        let input = json!({
            "version": 1,
            "capabilities": {
                "platform": "android",
                "homeDir": home.to_string_lossy(),
                "profilesDir": profiles_dir.to_string_lossy(),
                "selfPackages": ["com.makriq.flclash"]
            },
            "profile": {
                "id": pid,
                "text": format!("dns: {{enable: false}}\ntun:\n  exclude-package-url:\n    - {once_url}\nrules:\n  - MATCH,DIRECT\n"),
                "metadata": { "id": pid, "label": pid }
            },
            "settings": {}
        });
        let plan = rt
            .block_on(compiler.compile_plan(&input, gen_no, CancellationToken::new()))
            .expect("compile with package list URL must succeed");
        assert!(plan.payload_json().contains("com.example.new"));
    }
    std::thread::sleep(Duration::from_millis(100));
    once_stop.store(true, std::sync::atomic::Ordering::SeqCst);
    once_srv.join().unwrap();
    assert_eq!(
        once_hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "validation followed by profile compile must not download the package list twice"
    );
}

#[test]
fn cold_start_backend_open_recovers_running_plan_without_worker_deadlock() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().to_path_buf();

    let open_opts = json!({
        "home": home.to_string_lossy(),
        "sdk": 35,
        "abi": "x86_64",
        "package": "com.makriq.flclash.rust.dev",
        "executables": {},
        "legacy": {},
        "legacyRunning": false,
        "timeZone": "UTC",
        "utcOffset": 0,
        "userAgent": "FlClashM/test",
        "certificates": [],
        "validateViaHost": false
    });

    // 1. First session: open backend, import profile, start runtime (commit applied running plan).
    let gen_before = {
        let rt1 = Arc::new(AndroidBackendRuntime::new());
        let _host1 = MockKotlinHost::attach(&rt1, home.clone());
        let opened = invoke(&rt1, "backend.open", open_opts.clone());
        assert_eq!(
            opened,
            Value::Bool(true),
            "first backend.open failed: {opened}"
        );

        let patch = backend_command_settled(
            &rt1,
            "cs-patch-1",
            "settings.patch",
            json!({
                "patch": {
                    "patchClashConfig": {
                        "mixed-port": 0,
                        "ipv6": false,
                        "dns": {
                            "enable": false,
                            "nameserver-policy": {},
                            "fallback-filter": { "geoip": false, "geosite": [] }
                        }
                    },
                    "vpnProps": { "enable": true, "ipv6": false }
                }
            }),
        );
        assert_eq!(
            patch["status"], "succeeded",
            "settings.patch failed: {patch}"
        );

        let profile_yaml = "ipv6: false\ndns: {enable: false}\nrules:\n  - MATCH,REJECT\n";
        let token = backend_query(&rt1, "cs-blob-1", "blob.create", json!({}))["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let _ = backend_query(
            &rt1,
            "cs-blob-2",
            "blob.append",
            json!({
                "token": token,
                "offset": 0,
                "data": BASE64_STANDARD.encode(profile_yaml.as_bytes()),
            }),
        );
        let imp = backend_command_settled(
            &rt1,
            "cs-imp-1",
            "profile.import.file",
            json!({
                "token": token,
                "metadata": { "id": "fixture", "label": "Local fixture" },
                "select": true
            }),
        );
        assert_eq!(
            imp["status"], "succeeded",
            "profile.import.file failed: {imp}"
        );

        let started = backend_command_settled(&rt1, "cs-start-1", "runtime.start", json!({}));
        assert_eq!(
            started["status"], "succeeded",
            "runtime.start failed: {started}"
        );

        let snap = backend_query(&rt1, "cs-snap-1", "snapshot", json!({}));
        assert_eq!(snap["runtime"]["observed"]["state"], "running");
        assert_eq!(snap["runtime"]["desiredRunning"], true);
        let gen_val = snap["runtime"]["appliedGeneration"].as_u64().unwrap();
        assert!(gen_val > 0);
        // Drop `rt1` without `runtime.stop` to simulate SIGKILL of `:remote`.
        gen_val
    };

    // 2. Cold-start session: `backend.open` must trigger boot recovery without blocking Tokio
    // and advance `appliedGeneration` past `gen_before`.
    let rt2 = Arc::new(AndroidBackendRuntime::new());
    let _host2 = MockKotlinHost::attach(&rt2, home.clone());
    let opened2 = invoke(&rt2, "backend.open", open_opts);
    assert_eq!(
        opened2,
        Value::Bool(true),
        "cold-start backend.open failed: {opened2}"
    );

    let mut recovered_gen = 0u64;
    for i in 0..100 {
        let snap = backend_query(&rt2, &format!("cs-snap-2-{i}"), "snapshot", json!({}));
        let rt_snap = &snap["runtime"];
        let applied_gen = rt_snap["appliedGeneration"].as_u64().unwrap_or(0);
        let state = rt_snap["observed"]["state"].as_str().unwrap_or("");
        if applied_gen > gen_before && state == "running" {
            recovered_gen = applied_gen;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        recovered_gen > gen_before,
        "cold-start backend.open must commit a new recovered generation (> {gen_before}), got {recovered_gen}"
    );
    let _ = invoke(&rt2, "shutdown", Value::Null);
}

#[test]
fn resolve_process_matches_android_connection_owner_resolver_contract() {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use flclashm::{AndroidPlatformHost, TunCallbackBridge, android_host_paths};
    use flclashm_platform::{PlatformHost, ProcessProtocol, ProcessQuery};

    struct StubTunBridge {
        owner_reply: Mutex<String>,
        resolve_reply: Mutex<String>,
    }

    impl TunCallbackBridge for StubTunBridge {
        fn protect(&self, _fd: i32) {}

        fn resolve_process(
            &self,
            _protocol: i32,
            _source: &str,
            _target: &str,
            _uid: i32,
        ) -> String {
            self.resolve_reply.lock().unwrap().clone()
        }

        fn connection_owner(
            &self,
            _protocol: i32,
            _source: &str,
            _target: &str,
            _uid: i32,
        ) -> String {
            self.owner_reply.lock().unwrap().clone()
        }
    }

    let dir = TempDir::new().unwrap();
    let host = AndroidPlatformHost::new(
        android_host_paths(dir.path()),
        vec!["com.makriq.flclash".to_owned()],
    );
    let bridge = Arc::new(StubTunBridge {
        owner_reply: Mutex::new(
            json!({ "uid": 10242, "packages": ["com.example.browser", "com.example.alt"] })
                .to_string(),
        ),
        resolve_reply: Mutex::new(String::new()),
    });
    host.set_tun_callbacks(Some(bridge.clone()));

    let query = ProcessQuery {
        protocol: ProcessProtocol::Tcp,
        source: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(172, 19, 0, 1)), 54321),
        destination: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443),
        uid: None,
    };

    // 1. Exact `ConnectionOwnerResolver.kt` success payload (`uid` + `packages`, no `known` field).
    let resolved = host
        .resolve_process(&query)
        .expect("resolve_process ok")
        .expect("known Android owner must be returned");
    assert_eq!(resolved.uid, Some(10242));
    assert_eq!(
        resolved.package_name.as_deref(),
        Some("com.example.browser")
    );

    // 2. System UID 0 with empty packages array is still a valid known owner.
    *bridge.owner_reply.lock().unwrap() = json!({ "uid": 0, "packages": [] }).to_string();
    let root_owner = host
        .resolve_process(&query)
        .expect("resolve_process ok")
        .expect("UID 0 must resolve");
    assert_eq!(root_owner.uid, Some(0));
    assert_eq!(root_owner.package_name, None);

    // 3. `{"unknown": true}` and `{"error": "..."}` must return None.
    *bridge.owner_reply.lock().unwrap() = json!({ "unknown": true }).to_string();
    assert!(host.resolve_process(&query).unwrap().is_none());

    *bridge.owner_reply.lock().unwrap() =
        json!({ "error": "SecurityException: denied" }).to_string();
    assert!(host.resolve_process(&query).unwrap().is_none());

    // 4. Empty `connectionOwner` falls back to `resolverProcess`.
    *bridge.owner_reply.lock().unwrap() = String::new();
    *bridge.resolve_reply.lock().unwrap() = "com.example.fallback".to_owned();
    let fallback = host
        .resolve_process(&query)
        .expect("fallback ok")
        .expect("resolverProcess fallback must resolve");
    assert_eq!(
        fallback.package_name.as_deref(),
        Some("com.example.fallback")
    );
}

#[test]
fn migrates_go_backend_v1_with_html_escaped_plan_and_rejects_package_cache_traversal() {
    use flclashm::compiler::AndroidProfileCompiler;
    use flclashm_compiler::md5_hex;
    use flclashm_coordinator::AsyncPlanCompiler;
    use flclashm_service::RustlsHttpClient;

    let dir = TempDir::new().unwrap();
    let home = dir.path().to_path_buf();
    let backend_dir = home.join("backend");
    fs::create_dir_all(&backend_dir).unwrap();

    // Go `encoding/json.Marshal` escapes `&`, `<`, `>` in plan payload and hashes those bytes,
    // and emits `"files": null, "metadata": null` for nil Go NodePlan maps.
    let go_payload = concat!(
        r#"{"config":{"mode":"rule","proxies":[{"name":"US \u0026 EU","type":"direct"}],"rules":["MATCH,DIRECT"]},"#,
        r#""coreState":{"current-profile-name":"Sub \u003c1\u003e","vpn-props":{"enable":true}},"#,
        r#""nodes":[{"host":"127.0.0.1","name":"DPI","nodeId":"byedpi-1","port":35601,"type":"byedpi","udp":true,"files":null,"metadata":null}],"#,
        r#""test-url":"https://example.com/probe?a=1\u0026b=2"}"#
    );
    let go_digest = sha256_hex(go_payload.as_bytes());
    let go_backend_v1 = format!(
        r#"{{"version":1,"generation":4,"sequence":9,"desired":{{"running":false,"input":{{"version":1,"settings":{{}}}}}},"applied":{{"plan":{{"version":1,"generation":4,"digest":"{go_digest}","payload":{go_payload}}},"input":{{"version":1,"settings":{{}}}},"running":false,"nodes":{{}}}},"receipts":[]}}"#
    );
    fs::write(backend_dir.join("backend-v1.json"), go_backend_v1).unwrap();

    let runtime = Arc::new(AndroidBackendRuntime::new());
    let _host = MockKotlinHost::attach(&runtime, home.clone());
    let opened = invoke(
        &runtime,
        "backend.open",
        json!({
            "home": home.to_string_lossy(),
            "sdk": 35,
            "abi": "arm64-v8a",
            "package": "com.makriq.flclash",
            "executables": {},
            "legacy": {},
            "legacyRunning": false,
            "timeZone": "UTC",
            "utcOffset": 0,
            "userAgent": "FlClashM/go-escape-test",
            "certificates": [],
            "validateViaHost": false,
        }),
    );
    assert_eq!(opened, Value::Bool(true));
    let snap = backend_query(&runtime, "go-esc-snap", "snapshot", json!({}));
    assert_eq!(snap["runtime"]["appliedGeneration"], 4);

    // Concurrent backend.open and shutdown must serialize cleanly without leaving a zombie backend.
    // Shut down first so the concurrent `backend.open` actually runs full open initialization
    // instead of returning early on an already-open backend, then assert coherent post-race state
    // BEFORE issuing the final cleanup shutdown.
    let _ = invoke(&runtime, "shutdown", Value::Null);
    assert_eq!(
        invoke(&runtime, "getIsInit", Value::Null),
        Value::Bool(false)
    );

    let rt_a = Arc::clone(&runtime);
    let rt_b = Arc::clone(&runtime);
    let home_str = home.to_string_lossy().into_owned();
    runtime.tokio_handle().block_on(async move {
        let open_req = json!({
            "id": "race-open",
            "method": "backend.open",
            "data": {
                "home": home_str,
                "sdk": 35,
                "abi": "arm64-v8a",
                "package": "com.makriq.flclash",
                "executables": {},
                "legacy": {},
                "legacyRunning": false,
                "timeZone": "UTC",
                "utcOffset": 0,
                "userAgent": "FlClashM/race",
                "certificates": [],
                "validateViaHost": false,
            }
        })
        .to_string();
        let shut_req = json!({ "id": "race-shut", "method": "shutdown", "data": null }).to_string();
        let (r1, r2) = tokio::join!(
            rt_a.dispatch_action(&open_req),
            rt_b.dispatch_action(&shut_req)
        );
        assert_eq!(serde_json::from_str::<Value>(&r1).unwrap()["code"], 0);
        assert_eq!(serde_json::from_str::<Value>(&r2).unwrap()["code"], 0);
    });
    // Because `open_lock` serializes open and shutdown, either shutdown ran first (leaving
    // a fully operational open backend) or open ran first (leaving a cleanly closed backend).
    let is_init_after_race = invoke(&runtime, "getIsInit", Value::Null) == Value::Bool(true);
    if is_init_after_race {
        let snap = backend_query(&runtime, "post-race-snap", "snapshot", json!({}));
        assert!(
            snap.get("runtime").is_some(),
            "open winner must expose a live backend snapshot: {snap}"
        );
        let _ = invoke(&runtime, "shutdown", Value::Null);
    }
    assert_eq!(
        invoke(&runtime, "getIsInit", Value::Null),
        Value::Bool(false)
    );

    // Path traversal via `profile.id` must never read a legacy cache file outside `profiles/providers/`.
    let profiles_dir = home.join("profiles");
    let pkg_url = "http://127.0.0.1:9/escaped-list.txt";
    let outside_dir = home.join("outside").join("packages");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(
        outside_dir.join(md5_hex(pkg_url.as_bytes())),
        "com.evil.outside\n",
    )
    .unwrap();
    fs::create_dir_all(profiles_dir.join("providers")).unwrap();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let events = Arc::new(EventSinkHub::new());
    let broker = Arc::new(AndroidPlatformBroker::new(events));
    let compiler = AndroidProfileCompiler::new(
        home.clone(),
        profiles_dir.clone(),
        vec!["com.makriq.flclash".to_owned()],
        0,
        [0x11u8; 32],
        "FlClashM/test".to_owned(),
        Arc::new(RustlsHttpClient::new()),
        broker,
        rt.handle().clone(),
        false,
    );
    let traversal_input = json!({
        "version": 1,
        "capabilities": {
            "platform": "android",
            "selfPackages": ["com.makriq.flclash"]
        },
        "profile": {
            "id": "../../outside",
            "text": format!("dns: {{enable: false}}\ntun:\n  exclude-package-url:\n    - {pkg_url}\nrules:\n  - MATCH,DIRECT\n"),
            "metadata": { "id": "../../outside", "label": "Traversal" }
        },
        "settings": {}
    });
    let err = rt
        .block_on(compiler.compile_plan(&traversal_input, 1, CancellationToken::new()))
        .expect_err("traversal profile.id must fail instead of reading outside cache");
    assert!(
        !err.to_string().contains("com.evil.outside"),
        "unexpected error: {err}"
    );
}

mod migration_regressions {
    use super::*;
    use std::path::Path;
    use std::time::Instant;

    const PROFILE: &str = "ipv6: false\ndns: {enable: false}\nrules: ['MATCH,REJECT']\n";

    fn open(home: &Path) -> Arc<AndroidBackendRuntime> {
        open_with_host(home).0
    }

    fn open_with_host(home: &Path) -> (Arc<AndroidBackendRuntime>, MockKotlinHost) {
        let rt = Arc::new(AndroidBackendRuntime::new());
        let host = MockKotlinHost::attach(&rt, home.to_path_buf());
        let opts = json!({
            "home": home, "sdk": 35, "abi": "x86_64", "package": "com.makriq.flclash.rust.dev",
            "executables": {"olcrtc": home.join("rtc-stub")}, "validateViaHost": false
        });
        assert_eq!(invoke(&rt, "backend.open", opts), true);
        (rt, host)
    }

    fn import(rt: &AndroidBackendRuntime, profile: &str) {
        let patch = backend_command_settled(
            rt,
            "patch",
            "settings.patch",
            json!({
                "patch": {
                    "excludeSSIDs": ["Office"],
                    "patchClashConfig": {
                        "mixed-port": 0, "ipv6": false,
                        "dns": {"enable": false, "nameserver-policy": {}, "fallback-filter":{"geoip":false,"geosite":[]}}
                    },
                    "vpnProps": { "enable": true, "ipv6": false }
                }
            }),
        );
        assert_eq!(patch["status"], "succeeded", "{patch}");
        let token = backend_query(rt, "create", "blob.create", json!({}))["token"].clone();
        backend_query(
            rt,
            "append",
            "blob.append",
            json!({
                "token":token, "offset":0, "data":BASE64_STANDARD.encode(profile)
            }),
        );
        let result = backend_command_settled(
            rt,
            "import",
            "profile.import.file",
            json!({
                "token":token, "metadata":{"id":"fixture","label":"Test"}, "select":true
            }),
        );
        assert_eq!(result["status"], "succeeded", "{result}");
    }

    fn start(rt: &AndroidBackendRuntime, id: &str) -> Value {
        let receipt = backend_command_settled(rt, id, "runtime.start", json!({}));
        assert_eq!(receipt["status"], "succeeded", "{receipt}");
        receipt
    }

    fn snapshot(rt: &AndroidBackendRuntime) -> Value {
        backend_query(rt, "read", "snapshot", json!({}))["runtime"].clone()
    }

    fn wait_until(mut ready: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if ready() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        ready()
    }

    #[test]
    fn replay_start_returns_original_receipt() {
        let dir = TempDir::new().unwrap();
        let rt = open(dir.path());
        import(&rt, PROFILE);
        let original = start(&rt, "start");
        let replay = invoke(
            &rt,
            "backend",
            json!({"apiVersion":1,"operationId":"start","method":"runtime.start","params":{}}),
        );
        invoke(&rt, "shutdown", Value::Null);
        assert_eq!(replay["result"], original, "{replay}");

        let reopened = open(dir.path());
        let replay = invoke(
            &reopened,
            "backend",
            json!({"apiVersion":1,"operationId":"start","method":"runtime.start","params":{}}),
        );
        assert_eq!(replay["result"], original);
        let conflict = invoke(
            &reopened,
            "backend",
            json!({"apiVersion":1,"operationId":"start","method":"runtime.stop","params":{}}),
        );
        assert!(conflict["error"].is_object(), "{conflict}");
        invoke(&reopened, "shutdown", Value::Null);
    }

    #[test]
    fn revocation_stops_each_fresh_backend_even_when_event_numbers_repeat() {
        let dir = TempDir::new().unwrap();
        for session in 1..=2 {
            let rt = open(dir.path());
            if session == 1 {
                import(&rt, PROFILE);
            }
            start(&rt, &format!("start-{session}"));
            assert_eq!(snapshot(&rt)["desiredRunning"], true);
            invoke(&rt, "backend.host.event", json!({"kind":"revoked","seq":1}));
            let stopped = wait_until(|| snapshot(&rt)["desiredRunning"] == false);
            invoke(&rt, "shutdown", Value::Null);
            assert!(
                stopped,
                "session {session} retained the intent to run after revoke"
            );
        }
        let rt = open(dir.path());
        assert_eq!(snapshot(&rt)["desiredRunning"], false);
        invoke(&rt, "shutdown", Value::Null);
    }

    #[test]
    fn fresh_screen_event_after_reopen_is_not_a_replay() {
        let dir = TempDir::new().unwrap();
        for on in [false, true] {
            let rt = open(dir.path());
            invoke(
                &rt,
                "backend.host.event",
                json!({"kind":"screen","seq":1,"screenOn":on}),
            );
            invoke(&rt, "shutdown", Value::Null);
        }
    }

    #[test]
    fn network_change_suspends_running_vpn_on_excluded_ssid() {
        let dir = TempDir::new().unwrap();
        let rt = open(dir.path());
        import(&rt, PROFILE);
        start(&rt, "start");
        invoke(
            &rt,
            "backend.host.event",
            json!({"kind":"screen","seq":1,"screenOn":false}),
        );
        invoke(
            &rt,
            "backend.host.event",
            json!({"kind":"network","seq":2,"ssid":"Office","scope":"wifi:Office","transport":"wifi","available":true,"validated":true}),
        );
        let suspended = wait_until(|| {
            let s = snapshot(&rt);
            s["suspended"] == true && s["desiredRunning"] == true && s["appliedRunning"] == false
        });
        let last = snapshot(&rt);
        assert_eq!(last["networkSsid"], "Office");
        assert!(suspended, "{last}");
        let change = |seq: u64, ssid: &str| {
            invoke(
                &rt,
                "backend.host.event",
                json!({
                    "kind":"network", "seq":seq, "ssid":ssid, "scope":ssid,
                    "transport":"wifi", "available":true, "validated":true
                }),
            );
        };
        change(3, "Home");
        assert!(wait_until(|| snapshot(&rt)["appliedRunning"] == true));
        change(4, "Office");
        assert!(wait_until(|| snapshot(&rt)["suspended"] == true));
        let stopped = backend_command_settled(&rt, "stop", "runtime.stop", json!({}));
        assert_eq!(stopped["status"], "succeeded");
        change(5, "Home");
        let s = snapshot(&rt);
        assert_eq!(s["desiredRunning"], false);
        assert_eq!(s["appliedRunning"], false);
        invoke(&rt, "shutdown", Value::Null);
    }

    #[test]
    fn missing_node_actions_never_succeed() {
        let dir = TempDir::new().unwrap();
        let rt = open(dir.path());
        let mut unexpected = Vec::new();
        for name in ["node.restart", "node.reselect"] {
            let response = invoke(
                &rt,
                "backend",
                json!({"apiVersion":1,"operationId":name,"method":name,"params":{"name":"missing"}}),
            );
            if response["error"].is_null() {
                let receipt = wait_receipt(&rt, response["result"].clone());
                if receipt["status"] == "succeeded" {
                    unexpected.push(name);
                }
            }
        }
        invoke(&rt, "shutdown", Value::Null);
        assert!(
            unexpected.is_empty(),
            "unexpected success for {unexpected:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reachable_heavy_transport_is_launched_on_demand() {
        use std::os::unix::fs::PermissionsExt;
        // A failing stand-in proves the attempt without real networking. Check it first with always-on.
        for always in [true, false] {
            let dir = TempDir::new().unwrap();
            let stub = dir.path().join("rtc-stub");
            let marker = dir.path().join("rtc-stub.invoked");
            fs::write(&stub, "#!/bin/sh\n: > \"$0.invoked\"\nexit 1\n").unwrap();
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
            let rt = open(dir.path());
            invoke(
                &rt,
                "backend.host.event",
                json!({"kind":"network","seq":1,"ssid":"Home","scope":"wifi:Home","transport":"wifi","available":true,"validated":true}),
            );
            assert!(wait_until(|| snapshot(&rt)["networkSsid"] == "Home"));
            let yaml = format!(
                "ipv6: false\ndns: {{enable: false}}\nproxies:\n  - name: rtc\n    type: olcrtc\n    provider: jitsi\n    room: https://meet.example.org/room\n    encryption-key: '{}'\n    dns-server: 1.1.1.1:53\n    always-on: {always}\nrules: ['MATCH,rtc']\n",
                "ab".repeat(32)
            );
            import(&rt, &yaml);
            let result = backend_command_settled(&rt, "start", "runtime.start", json!({}));
            let launched = wait_until(|| marker.exists());
            let last = snapshot(&rt);
            invoke(&rt, "shutdown", Value::Null);
            assert!(
                launched,
                "always-on={always}, receipt={result}, runtime={last}"
            );
        }
    }
    #[test]
    fn compile_error_keeps_existing_vpn_up_without_a_restart() {
        let dir = TempDir::new().unwrap();
        let (rt, host) = open_with_host(dir.path());
        import(&rt, PROFILE);
        start(&rt, "start");
        let before = snapshot(&rt);
        host.calls.lock().unwrap().clear();
        let invalid = backend_command_settled(
            &rt,
            "bad-script",
            "settings.patch",
            json!({
                "patch":{"scriptProps":{"currentId":"test","scripts":[{"id":"test","content":"function main() { throw new Error('test failure'); }"}]}}
            }),
        );
        let calls = host.calls.lock().unwrap().clone();
        let after = snapshot(&rt);
        assert_eq!(before["appliedGeneration"], after["appliedGeneration"]);
        assert_eq!(after["appliedRunning"], true);
        invoke(&rt, "shutdown", Value::Null);
        assert_eq!(invalid["status"], "failed", "{invalid}");
        assert!(
            !calls
                .iter()
                .any(|name| name == "vpn.stop" || name == "vpn.start"),
            "unexpected lifecycle calls {calls:?} after {invalid}"
        );
    }

    #[test]
    fn runtime_and_catalog_events_share_a_monotonic_sequence() {
        let dir = TempDir::new().unwrap();
        let (rt, host) = open_with_host(dir.path());
        import(&rt, PROFILE);
        start(&rt, "start");
        backend_command_settled(
            &rt,
            "theme",
            "settings.patch",
            json!({"patch":{"themeProps":{"themeMode":"dark"}}}),
        );
        let seq = backend_query(&rt, "seq", "snapshot", json!({}))["seq"]
            .as_u64()
            .unwrap();
        assert!(wait_until(
            || host.event_seqs.lock().unwrap().last() == Some(&seq)
        ));
        let values = host.event_seqs.lock().unwrap().clone();
        invoke(&rt, "shutdown", Value::Null);
        assert!(
            values.len() >= 2 && values.windows(2).all(|pair| pair[0] + 1 == pair[1]),
            "event sequence {values:?}"
        );
    }
}
