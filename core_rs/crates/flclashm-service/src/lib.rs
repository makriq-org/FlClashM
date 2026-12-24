//! Application service, storage v1 persistence, profile/subscription management,
//! pure profile codec, authoring declarations, backups, and API v1 dispatcher.

pub mod authoring;
pub mod backup;
pub mod codec;
pub mod customization;
pub mod http;
pub mod inspect;
pub mod ip_quality;
pub mod js_eval;
pub mod link_session;
pub mod notifications;
pub mod profiles;
pub mod runtime_delegate;
pub mod service;
pub mod store;
pub mod subscriptions;

pub use authoring::{
    AuthoringError, AuthoringObject, AuthoringSnapshot, COLLECTION_NAMES, Collections,
};
pub use backup::{
    BackupError, BlobReadResponse, BlobStore, build_zip_from_entries, decrypt_backup_archive,
    encrypt_backup_archive, is_safe_archive_name, is_valid_blob_token, list_zip_entries,
};
pub use http::{
    Clock, FixedClock, HttpClient, HttpError, HttpRequest, HttpResponse, RustlsHttpClient,
    SystemClock,
};
pub use inspect::ProfileInspection;
pub use link_session::{DEFAULT_LINK_SESSION_TTL, LinkSessionConfig, LinkSessionManager};
pub use notifications::{SubscriptionNotice, SubscriptionNotifier};
pub use profiles::{ProfileRecord, ProfileRepository, SourceValidator};
pub use runtime_delegate::{LocalRuntimeDelegate, RuntimeDelegate, RuntimeDelegateError};
pub use service::{
    BackendService, LegacySourceReader, NetworkRefresher, ProviderResourceReader,
    ProxyDefinitionReader, ProxyInspector, ServiceError, ServiceOptions,
};
pub use store::{
    ApplicationJournal, AppliedState, BackendStore, CatalogDocument, DesiredState, FileStore,
    InMemoryStore, MAX_CATALOG_BYTES, MAX_JOURNAL_BYTES, MAX_PROFILE_BYTES, MAX_RUNTIME_BYTES,
    NodePersisted, PendingState, RuntimeDocument, StorageError, load_node_service_key, sha256_hex,
};
pub use subscriptions::{DeviceHeadersProvider, SubscriptionError, Subscriptions};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use flclashm_api::{
        API_VERSION, ApplicationCommandMethod, Capabilities, EngineCommand, QueryMethod, Receipt,
        ReceiptStatus, ResponseEnvelope, RuntimeCommandMethod, RuntimeObservation, RuntimeSnapshot,
        RuntimeState, STORAGE_VERSION, Snapshot, TransportErrorCode,
    };
    use flclashm_compiler::{CompileInput, DefaultProfileCompiler, RuntimePlan};
    use flclashm_platform::test_support::MockPlatformHost;
    use serde_json::{Value, json};

    use super::{
        ApplicationJournal, BackendService, BackendStore, CatalogDocument, FileStore,
        InMemoryStore, LinkSessionConfig, RuntimeDelegate, RuntimeDelegateError, RuntimeDocument,
        ServiceOptions, StorageError,
    };

    fn new_service() -> BackendService {
        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-service-test"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(InMemoryStore::new());
        BackendService::open("inst-test", host, compiler, store).expect("open service")
    }

    /// Async-style mock RuntimeDelegate that leaves operations `Accepted` until cancelled.
    struct PendingRuntimeDelegate {
        receipts: Mutex<BTreeMap<String, Receipt>>,
    }

    impl PendingRuntimeDelegate {
        fn new() -> Self {
            Self {
                receipts: Mutex::new(BTreeMap::new()),
            }
        }
    }

    impl RuntimeDelegate for PendingRuntimeDelegate {
        fn snapshot(&self) -> RuntimeSnapshot {
            RuntimeSnapshot {
                instance_id: "inst-pending".to_owned(),
                api_version: API_VERSION,
                seq: 0,
                nodes: Vec::new(),
                nodes_generation: 0,
                generation: 0,
                applied_generation: 0,
                desired_running: false,
                applied_running: false,
                suspended: false,
                network_ssid: None,
                network_transport: None,
                observed: RuntimeObservation {
                    state: RuntimeState::Stopped,
                    message: None,
                    reason: None,
                },
                operation_id: None,
                started_at: None,
            }
        }

        fn applied(&self) -> Option<(Arc<RuntimePlan>, Value)> {
            None
        }

        fn runtime_inputs(&self) -> (Option<Value>, Option<Value>) {
            (None, None)
        }

        fn operation(&self, operation_id: &str) -> Option<Receipt> {
            self.receipts.lock().unwrap().get(operation_id).cloned()
        }

        fn cancel(&self, operation_id: &str) -> bool {
            let mut guard = self.receipts.lock().unwrap();
            let Some(r) = guard.get_mut(operation_id) else {
                return false;
            };
            if r.status != ReceiptStatus::Accepted {
                return false;
            }
            r.status = ReceiptStatus::Cancelled;
            r.error_code = Some(flclashm_api::ErrorCode::Cancelled);
            r.error = Some("operation cancelled".to_owned());
            true
        }

        fn submit_runtime(
            &self,
            operation_id: &str,
            method: &str,
            _input: Option<CompileInput>,
            _expected_generation: Option<u64>,
        ) -> Result<Receipt, RuntimeDelegateError> {
            let mut guard = self.receipts.lock().unwrap();
            if let Some(existing) = guard.get(operation_id) {
                return Ok(existing.clone());
            }
            let r = Receipt::accepted(operation_id, method);
            guard.insert(operation_id.to_owned(), r.clone());
            Ok(r)
        }

        fn submit_engine_command(
            &self,
            operation_id: &str,
            command: EngineCommand,
        ) -> Result<Receipt, RuntimeDelegateError> {
            let mut r = Receipt::accepted(operation_id, command.method);
            r.status = ReceiptStatus::Succeeded;
            self.receipts
                .lock()
                .unwrap()
                .insert(operation_id.to_owned(), r.clone());
            Ok(r)
        }
    }

    #[test]
    fn storage_v1_documents_reject_incompatible_versions() {
        let store = InMemoryStore::new();
        let bad_catalog = CatalogDocument {
            version: STORAGE_VERSION + 1,
            ..CatalogDocument::default()
        };
        assert!(matches!(
            store.save_catalog(&bad_catalog),
            Err(StorageError::UnsupportedVersion(2))
        ));

        let bad_journal = ApplicationJournal {
            version: 0,
            ..ApplicationJournal::default()
        };
        assert!(matches!(
            store.save_journal(&bad_journal),
            Err(StorageError::UnsupportedVersion(0))
        ));

        let bad_runtime = RuntimeDocument {
            version: 99,
            ..RuntimeDocument::default()
        };
        assert!(matches!(
            store.save_runtime(&bad_runtime),
            Err(StorageError::UnsupportedVersion(99))
        ));
    }

    #[test]
    fn dispatcher_handles_capabilities_snapshot_and_all_contract_methods() {
        let service = new_service();

        let cap_raw = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"cap-1","method":"capabilities","params":{}}"#,
        );
        let cap_resp: ResponseEnvelope<Capabilities> = serde_json::from_slice(&cap_raw).unwrap();
        assert_eq!(cap_resp.api_version, API_VERSION);
        assert_eq!(
            cap_resp.result.unwrap(),
            Capabilities::for_platform("android")
        );

        let snap_raw = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"snap-1","method":"snapshot","params":{}}"#,
        );
        let snap_resp: ResponseEnvelope<Snapshot> = serde_json::from_slice(&snap_raw).unwrap();
        assert_eq!(snap_resp.result.unwrap().runtime.instance_id, "inst-test");

        for method in QueryMethod::ALL
            .iter()
            .map(|m| m.as_str())
            .chain(RuntimeCommandMethod::ALL.iter().map(|m| m.as_str()))
            .chain(ApplicationCommandMethod::ALL.iter().map(|m| m.as_str()))
        {
            let payload = serde_json::to_vec(&json!({
                "apiVersion": 1,
                "operationId": format!("op-{method}"),
                "method": method,
                "params": {}
            }))
            .unwrap();
            let raw = service.handle_raw(&payload);
            let resp: ResponseEnvelope<Value> = serde_json::from_slice(&raw).unwrap();
            if let Some(err) = resp.error {
                assert_ne!(err.message, "unsupported application command");
                assert_ne!(err.message, "unsupported runtime command");
            }
        }
    }

    #[test]
    fn dispatcher_rejects_bad_version_unknown_fields_and_closed_service() {
        let service = new_service();

        let bad_version =
            service.handle_raw(br#"{"apiVersion":2,"operationId":"op-1","method":"snapshot"}"#);
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&bad_version).unwrap();
        assert_eq!(
            resp.error.unwrap().code,
            TransportErrorCode::UnsupportedVersion
        );

        let missing_version = service.handle_raw(br#"{"operationId":"op-1","method":"snapshot"}"#);
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&missing_version).unwrap();
        assert_eq!(
            resp.error.unwrap().code,
            TransportErrorCode::UnsupportedVersion
        );

        let unknown_field = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"op-1","method":"snapshot","extra":true}"#,
        );
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&unknown_field).unwrap();
        assert_eq!(resp.error.unwrap().code, TransportErrorCode::InvalidRequest);

        let unknown_param = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"op-get","method":"operation.get","params":{"operationId":"x","extra":1}}"#,
        );
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&unknown_param).unwrap();
        assert_eq!(resp.error.unwrap().code, TransportErrorCode::InvalidRequest);

        service.close();
        let closed =
            service.handle_raw(br#"{"apiVersion":1,"operationId":"op-2","method":"snapshot"}"#);
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&closed).unwrap();
        assert_eq!(resp.error.unwrap().code, TransportErrorCode::BackendClosed);
    }

    #[test]
    fn operation_cancel_transitions_receipt_and_enforces_operation_id_uniqueness() {
        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-cancel-test"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(InMemoryStore::new());
        let mut opts = ServiceOptions::new("inst-cancel", host, compiler, store);
        opts.runtime = Some(Arc::new(PendingRuntimeDelegate::new()));
        let service = BackendService::open_with_options(opts).expect("open service");

        let started = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"rt-1","method":"runtime.stop","params":{}}"#,
        );
        let resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&started).unwrap();
        assert_eq!(resp.result.unwrap().status, ReceiptStatus::Accepted);

        let retry = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"rt-1","method":"runtime.stop","params":{}}"#,
        );
        let resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&retry).unwrap();
        assert_eq!(resp.result.unwrap().operation_id, "rt-1");

        let conflict = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"rt-1","method":"runtime.apply","params":{}}"#,
        );
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&conflict).unwrap();
        assert_eq!(
            resp.error.unwrap().code,
            TransportErrorCode::CommandRejected
        );

        let cross_ns = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"rt-1","method":"settings.patch","params":{}}"#,
        );
        let resp: ResponseEnvelope<Value> = serde_json::from_slice(&cross_ns).unwrap();
        assert_eq!(
            resp.error.unwrap().code,
            TransportErrorCode::CommandRejected
        );

        let cancel_first = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"c-1","method":"operation.cancel","params":{"operationId":"rt-1"}}"#,
        );
        let resp: ResponseEnvelope<bool> = serde_json::from_slice(&cancel_first).unwrap();
        assert_eq!(resp.result, Some(true));

        let cancel_second = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"c-2","method":"operation.cancel","params":{"operationId":"rt-1"}}"#,
        );
        let resp: ResponseEnvelope<bool> = serde_json::from_slice(&cancel_second).unwrap();
        assert_eq!(resp.result, Some(false));

        let fetched = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"g-1","method":"operation.get","params":{"operationId":"rt-1"}}"#,
        );
        let resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&fetched).unwrap();
        let receipt = resp.result.unwrap();
        assert_eq!(receipt.status, ReceiptStatus::Cancelled);
        assert_eq!(receipt.error_code, Some(flclashm_api::ErrorCode::Cancelled));
    }

    #[test]
    fn storage_v1_documents_deserialize_go_backend_and_application_journals() {
        let sealed = RuntimePlan::seal(2, &json!({"profileId": "p1"}), Vec::new()).unwrap();
        let plan_json = serde_json::to_value(sealed.to_plan_data()).unwrap();
        let go_runtime_json = json!({
            "version": 1,
            "generation": 2,
            "sequence": 9,
            "desired": {
                "running": true,
                "input": { "version": 1, "settings": {} }
            },
            "applied": {
                "plan": plan_json,
                "input": { "version": 1, "settings": {} },
                "running": true,
                "nodes": { "byedpi-1": { "awake": true } }
            },
            "pending": {
                "fingerprint": "fp-1",
                "operationId": "op-pending",
                "method": "connect",
                "generation": 2
            },
            "receipts": []
        });
        let runtime_doc: RuntimeDocument = serde_json::from_value(go_runtime_json).unwrap();
        runtime_doc.validate().unwrap();

        let go_app_json = json!({
            "noticesMigrated": true,
            "subscriptionNotices": { "p1": 1765300000 },
            "version": 1,
            "bootstrapComplete": true,
            "legacyResume": false,
            "legacyTimeZone": "UTC",
            "legacyUtcOffset": 0,
            "receipts": []
        });
        let journal: ApplicationJournal = serde_json::from_value(go_app_json).unwrap();
        journal.validate().unwrap();

        let store = Arc::new(InMemoryStore::new());
        store.save_runtime(&runtime_doc).unwrap();
        store.save_journal(&journal).unwrap();
        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-go-compat"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let service = BackendService::open("inst-go", host, compiler, store).unwrap();

        let snap = service.snapshot().unwrap();
        assert_eq!(snap.runtime.applied_generation, 2);
        assert!(snap.runtime.applied_running);

        let fetched = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"g-pending","method":"operation.get","params":{"operationId":"op-pending"}}"#,
        );
        let resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&fetched).unwrap();
        assert_eq!(resp.result.unwrap().status, ReceiptStatus::Interrupted);
    }

    #[test]
    fn presentation_projects_theme_and_noglobal_policy() {
        let store = Arc::new(InMemoryStore::new());
        let mut catalog = CatalogDocument::default();
        catalog
            .settings
            .insert("currentProfileId".to_owned(), json!("p1"));
        catalog
            .settings
            .insert("patchClashConfig".to_owned(), json!({"mode": "global"}));
        catalog.settings.insert(
            "themeProps".to_owned(),
            json!({"themeMode": "dark", "pureBlack": true}),
        );
        let mut meta = serde_json::Map::new();
        meta.insert("id".to_owned(), json!("p1"));
        meta.insert(
            "providerHeaders".to_owned(),
            json!({"flclashm-special": "noglobal"}),
        );
        catalog.profiles.push(flclashm_api::CatalogProfile {
            source_missing: false,
            metadata: meta,
            revision: 1,
            digest: None,
        });
        catalog.revision = 1;
        catalog.migrated = true;
        store.save_catalog(&catalog).unwrap();

        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-pres"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let service = BackendService::open("inst-pres", host, compiler, store).unwrap();
        let pres = service.presentation().unwrap();
        assert!(pres.has_active_profile);
        assert!(!pres.global_mode_enabled);
        assert_eq!(pres.mode, "rule");
        assert_eq!(pres.theme_mode.as_deref(), Some("dark"));
        assert!(pres.pure_black);
    }

    #[test]
    fn loopback_subscription_download_parses_headers_and_userinfo() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback server");
        let addr = listener.local_addr().unwrap();
        let server_handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req_buf = [0u8; 2048];
            let n = stream.read(&mut req_buf).unwrap_or(0);
            let req_str = String::from_utf8_lossy(&req_buf[..n]).into_owned();
            let body = "proxies:\n  - {name: LoopNode, type: direct}\nrules:\n  - MATCH,DIRECT\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: text/yaml\r\n\
                 Content-Disposition: attachment; filename=\"LoopSub\"\r\n\
                 Subscription-Userinfo: upload=100; download=200; total=1000; expire=1900000000\r\n\
                 profile-update-interval: 12\r\n\
                 profile-web-page-url: https://panel.example.invalid\r\n\
                 flclashm-special: noglobal\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
            req_str
        });

        let tmp = std::env::temp_dir().join(format!(
            "flclashm-loopback-sub-{}",
            crate::store::random_hex(6).unwrap()
        ));
        let host = Arc::new(MockPlatformHost::new(&tmp));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(FileStore::open(tmp.join("backend")).unwrap());
        let mut opts = ServiceOptions::new("inst-sub", host, compiler, store);
        opts.device_headers = Some(Arc::new(|| {
            let mut h = BTreeMap::new();
            h.insert("x-hwid".to_owned(), "tv-device-01".to_owned());
            Ok(h)
        }));
        let service = BackendService::open_with_options(opts).unwrap();

        let sub_url = format!("http://{addr}/sub.yaml");
        let import_req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "sub-import-1",
            "method": "profile.import.url",
            "params": {
                "metadata": { "id": "sub1", "url": sub_url },
                "select": true
            }
        }))
        .unwrap();
        let resp_raw = service.handle_raw(&import_req);
        let resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&resp_raw).unwrap();
        let receipt = resp.result.expect("import receipt");
        assert_eq!(receipt.status, ReceiptStatus::Succeeded);
        assert_eq!(receipt.profile_id.as_deref(), Some("sub1"));

        let received_req = server_handle.join().unwrap();
        assert!(
            received_req
                .to_ascii_lowercase()
                .contains("x-hwid: tv-device-01")
        );

        let rec = service.profile_source("sub1").unwrap();
        assert_eq!(rec.metadata["label"], "LoopSub");
        assert_eq!(rec.metadata["subscriptionInfo"]["upload"], 100);
        assert_eq!(rec.metadata["subscriptionInfo"]["download"], 200);
        assert_eq!(rec.metadata["subscriptionInfo"]["total"], 1000);
        assert_eq!(rec.metadata["subscriptionInfo"]["expire"], 1_900_000_000);
        assert_eq!(rec.metadata["autoUpdateDuration"], 12i64 * 3_600_000_000);
        assert_eq!(
            rec.metadata["profileWebPageUrl"],
            "https://panel.example.invalid"
        );
        assert_eq!(
            rec.metadata["providerHeaders"]["flclashm-special"],
            "noglobal"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn loopback_link_session_serves_form_accepts_link_and_closes() {
        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-link-session-test"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(InMemoryStore::new());
        let mut opts = ServiceOptions::new("inst-link", host, compiler, store);
        opts.link_session_config = LinkSessionConfig {
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            ttl: Duration::from_secs(30),
        };
        let service = BackendService::open_with_options(opts).unwrap();

        let start_raw = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"ls-1","method":"linkSession.start","params":{}}"#,
        );
        let start_resp: ResponseEnvelope<flclashm_api::LinkSession> =
            serde_json::from_slice(&start_raw).unwrap();
        let session = start_resp.result.expect("link session started");
        assert_eq!(session.session_id.len(), 64);
        assert!(session.url.starts_with("http://127.0.0.1:"));

        let parsed = url::Url::parse(&session.url).unwrap();
        let host_port = format!("{}:{}", parsed.host_str().unwrap(), parsed.port().unwrap());
        let path = parsed.path().to_owned();

        // 1. GET returns HTML form with CSP headers.
        let mut s = TcpStream::connect(&host_port).unwrap();
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut resp_text = String::new();
        s.read_to_string(&mut resp_text).unwrap();
        assert!(resp_text.starts_with("HTTP/1.1 200 OK"));
        assert!(resp_text.contains("Cache-Control: no-store"));
        assert!(resp_text.contains("<form method=\"post\">"));

        // 2. POST submits a vless link.
        let form_body =
            "link=vless%3A%2F%2F11111111-1111-1111-1111-111111111111%40example.com%3A443%23MyNode";
        let mut s = TcpStream::connect(&host_port).unwrap();
        write!(
            s,
            "POST {path} HTTP/1.1\r\nHost: {host_port}\r\nOrigin: http://{host_port}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            form_body.len(),
            form_body
        )
        .unwrap();
        let mut post_resp = String::new();
        s.read_to_string(&mut post_resp).unwrap();
        assert!(post_resp.starts_with("HTTP/1.1 200 OK"));

        // 3. linkSession.get observes the pending link.
        let get_req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "ls-get",
            "method": "linkSession.get",
            "params": { "sessionId": session.session_id }
        }))
        .unwrap();
        let get_raw = service.handle_raw(&get_req);
        let get_resp: ResponseEnvelope<flclashm_api::LinkSession> =
            serde_json::from_slice(&get_raw).unwrap();
        assert_eq!(
            get_resp.result.unwrap().link.as_deref(),
            Some("vless://11111111-1111-1111-1111-111111111111@example.com:443#MyNode")
        );

        // 4. linkSession.stop closes the session and subsequent get fails.
        let stop_req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "ls-stop",
            "method": "linkSession.stop",
            "params": { "sessionId": session.session_id }
        }))
        .unwrap();
        let stop_raw = service.handle_raw(&stop_req);
        let stop_resp: ResponseEnvelope<bool> = serde_json::from_slice(&stop_raw).unwrap();
        assert_eq!(stop_resp.result, Some(true));

        let get_after = service.handle_raw(&get_req);
        let get_after_resp: ResponseEnvelope<Value> = serde_json::from_slice(&get_after).unwrap();
        assert!(get_after_resp.error.is_some());
    }

    #[test]
    fn codec_roundtrips_mrs_and_share_links_and_encrypted_backup() {
        // MRS domain + IPCIDR round-trip.
        let (info, mrs_opt) =
            crate::codec::compile_rules(b"example.com\n+.google.com\n", false).unwrap();
        assert_eq!(info.behavior, "domain");
        let mrs = mrs_opt.expect("compiled mrs");
        let dumped = crate::codec::dump_rules(&mrs).unwrap();
        let dumped_text = String::from_utf8(dumped).unwrap();
        assert!(dumped_text.contains("example.com"));
        assert!(dumped_text.contains("google.com"));

        let (ip_info, ip_mrs_opt) =
            crate::codec::compile_rules(b"1.1.1.0/24\n8.8.8.8/32\n", false).unwrap();
        assert_eq!(ip_info.behavior, "ipcidr");
        let ip_dumped =
            String::from_utf8(crate::codec::dump_rules(&ip_mrs_opt.unwrap()).unwrap()).unwrap();
        assert!(ip_dumped.contains("1.1.1.0/24"));
        assert!(ip_dumped.contains("8.8.8.8/32"));

        // Share links decode/encode across major protocols.
        let links = [
            "vless://11111111-1111-1111-1111-111111111111@example.com:443?security=tls&sni=example.com#VLESS",
            "trojan://secret@example.com:443?sni=example.com#Trojan",
            "hysteria2://pass@example.com:443?sni=example.com#Hy2",
            "tuic://11111111-1111-1111-1111-111111111111:pass@example.com:443?sni=example.com#Tuic",
            "anytls://pass@example.com:443?sni=example.com#AnyTLS",
            "wireguard://privkey@1.2.3.4:51820?publickey=pubkey&address=10.0.0.2/32#WG",
        ]
        .join("\n");
        let decoded = crate::codec::decode_links(&links).unwrap();
        assert_eq!(decoded.len(), 6);
        let reencoded = crate::codec::encode_links(&decoded);
        assert!(reencoded.iter().all(|l| !l.is_empty()));

        // Encrypted backup round-trip and wrong-password rejection.
        let payload = b"PK\x03\x04fake-zip-payload";
        let encrypted = crate::backup::encrypt_backup_archive(payload, "correct-horse").unwrap();
        assert!(encrypted.starts_with(crate::backup::ENCRYPTED_BACKUP_MAGIC));
        assert_eq!(
            crate::backup::decrypt_backup_archive(&encrypted, "correct-horse").unwrap(),
            payload
        );
        let missing_pw = crate::backup::decrypt_backup_archive(&encrypted, "").unwrap_err();
        assert_eq!(
            missing_pw.error_code,
            flclashm_api::ErrorCode::PasswordRequired
        );
        let wrong_pw = crate::backup::decrypt_backup_archive(&encrypted, "wrong").unwrap_err();
        assert_eq!(
            wrong_pw.error_code,
            flclashm_api::ErrorCode::InvalidPassword
        );
    }
}
