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
mod strategy;
pub mod subscriptions;

pub use authoring::{
    AuthoringError, AuthoringObject, AuthoringSnapshot, COLLECTION_NAMES, Collections,
};
pub use backup::{
    BackupError, BlobReadResponse, BlobStore, build_zip_from_entries, decrypt_backup_archive,
    encrypt_backup_archive, is_safe_archive_name, is_valid_blob_token, list_zip_entries,
};
pub use http::{
    Clock, FixedClock, HttpClient, HttpError, HttpRequest, HttpResponse, HttpRouteDecision,
    HttpRouteResolver, RustlsHttpClient, Socks5Endpoint, StreamingHttpRequest,
    StreamingHttpResponse, SystemClock,
};
pub use inspect::{InspectPackageDeps, ProfileInspection};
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
    use flclashm_platform::PlatformHost;
    use flclashm_platform::test_support::MockPlatformHost;
    use serde_json::{Value, json};

    use super::{
        ApplicationJournal, BackendService, BackendStore, CatalogDocument, FileStore, HttpClient,
        InMemoryStore, LinkSessionConfig, LinkSessionManager, RuntimeDelegate,
        RuntimeDelegateError, RuntimeDocument, ServiceOptions, StorageError,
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
            ..LinkSessionConfig::default()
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

    #[test]
    fn yaml_parser_and_renderer_enforce_alias_byte_budget_short_id_and_quoting() {
        // Alias byte bomb stays well below node limit (500 nodes) but exceeds 32 MiB byte budget.
        let chunk = "a".repeat(256 * 1024);
        let mut bomb = format!("base: &b \"{chunk}\"\nlist:\n");
        for _ in 0..200 {
            bomb.push_str("  - *b\n");
        }
        let err = crate::codec::yaml::parse_profile_yaml(&bomb).unwrap_err();
        assert!(err.contains("exceeds limits"), "got: {err}");

        // short-id lists (direct and aliased) stay strings.
        let yaml = "ids: &ids\n  - 0123\n  - 00\nproxies:\n  - name: p1\n    reality-opts:\n      short-id: [0123, 00]\n  - name: p2\n    reality-opts:\n      short-id: *ids\nports: [80, 443]\n";
        let parsed = crate::codec::yaml::parse_profile_yaml(yaml).unwrap();
        assert_eq!(
            parsed["proxies"][0]["reality-opts"]["short-id"],
            json!(["0123", "00"])
        );
        assert_eq!(
            parsed["proxies"][1]["reality-opts"]["short-id"],
            json!(["0123", "00"])
        );
        assert_eq!(parsed["ports"], json!([80, 443]));

        // Hex key "0xFF" and leading "- " scalar survive YAML render + re-parse round-trip.
        let mut obj = serde_json::Map::new();
        let mut hosts = serde_json::Map::new();
        hosts.insert("0xFF".to_owned(), json!("127.0.0.1"));
        obj.insert("hosts".to_owned(), Value::Object(hosts));
        obj.insert("proxies".to_owned(), json!([{ "name": "- edge" }]));
        let rendered = crate::codec::yaml::render_yaml_from_json(&Value::Object(obj));
        let reparsed = crate::codec::yaml::parse_profile_yaml(&rendered).unwrap();
        assert_eq!(reparsed["hosts"]["0xFF"], json!("127.0.0.1"));
        assert_eq!(reparsed["proxies"][0]["name"], json!("- edge"));
    }

    #[test]
    fn links_codec_preserves_http_and_https_default_ports() {
        let links =
            "http://user:pass@proxy.example:80#H80\nhttps://user:pass@proxy.example:443#H443";
        let decoded = crate::codec::decode_links(links).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0]["port"], json!("80"));
        assert_eq!(decoded[1]["port"], json!("443"));
    }

    #[test]
    fn js_eval_handles_async_promises_and_interrupts_nested_loops_at_deadline() {
        let mut cfg = serde_json::Map::new();
        cfg.insert("rules".to_owned(), json!([]));

        let resolved = crate::js_eval::evaluate_js_script(
            "async function main(c) { c.rules = ['MATCH,DIRECT']; return c; }",
            &cfg,
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(resolved["rules"], json!(["MATCH,DIRECT"]));

        let rejected = crate::js_eval::evaluate_js_script(
            "async function main(c) { throw new Error('boom'); }",
            &cfg,
            Duration::from_secs(2),
        );
        assert!(rejected.is_err());

        let started = std::time::Instant::now();
        let timed_out = crate::js_eval::evaluate_js_script(
            "function main(c) { for (;;) { for (let i = 0; i < 1000; i++) {} } }",
            &cfg,
            Duration::from_millis(80),
        );
        let elapsed = started.elapsed();
        assert!(
            timed_out
                .as_ref()
                .is_err_and(|msg| msg.contains("timed out")),
            "expected timeout error, got {timed_out:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "interrupt handler must halt VM near deadline, took {elapsed:?}"
        );
    }

    #[test]
    fn custom_inspect_injects_used_rule_providers_including_dns_overrides() {
        let tmp = std::env::temp_dir().join(format!(
            "flclashm-rule-prov-{}",
            crate::store::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut meta = serde_json::Map::new();
        meta.insert("id".to_owned(), json!("custom1"));
        meta.insert("type".to_owned(), json!("custom"));
        meta.insert(
            "overrides".to_owned(),
            json!({
                "dns": {
                    "nameserver-policy": {
                        "rule-set:dns-list": "1.1.1.1"
                    }
                }
            }),
        );
        let input = CompileInput {
            profile: Some(flclashm_compiler::RawProfile {
                id: "custom1".to_owned(),
                metadata: meta,
                text: "{}".to_owned(),
                revision: 1,
                source_missing: false,
            }),
            authoring: Some(json!({
                "rules": [
                    {
                        "id": 1,
                        "profileId": "custom1",
                        "ruleAction": "RULE-SET",
                        "ruleProvider": "geo-list",
                        "ruleTarget": "DIRECT"
                    }
                ],
                "clashProviders": [
                    {
                        "id": 10,
                        "label": "geo-list",
                        "url": "https://example.invalid/geo.yaml",
                        "behavior": "domain",
                        "format": "yaml"
                    },
                    {
                        "id": 11,
                        "label": "dns-list",
                        "content": "example.com\n+.example.org\n",
                        "behavior": "domain",
                        "format": "text"
                    }
                ]
            })),
            ..Default::default()
        };

        let inspected =
            crate::inspect::inspect_profile_input_with_dir(&input, &tmp.to_string_lossy()).unwrap();
        let rule_providers = inspected.config["rule-providers"].as_object().unwrap();
        assert_eq!(rule_providers["geo-list"]["type"], json!("http"));
        assert_eq!(rule_providers["dns-list"]["type"], json!("file"));
        assert!(
            std::path::Path::new(rule_providers["dns-list"]["path"].as_str().unwrap()).exists()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn filestore_enforces_cas_between_two_repositories_and_preserves_sources() {
        let tmp = std::env::temp_dir().join(format!(
            "flclashm-cas-{}",
            crate::store::random_hex(6).unwrap()
        ));
        let validator: crate::profiles::SourceValidator = Arc::new(|_| Ok(()));
        let store_a = Arc::new(FileStore::open(&tmp).unwrap());
        let store_b = Arc::new(FileStore::open(&tmp).unwrap());

        let repo_a =
            crate::profiles::ProfileRepository::open(store_a, Arc::clone(&validator)).unwrap();
        let repo_b = crate::profiles::ProfileRepository::open(store_b, validator).unwrap();

        let mut meta_a = serde_json::Map::new();
        meta_a.insert("id".to_owned(), json!("a"));
        meta_a.insert("label".to_owned(), json!("A"));
        repo_a.put(meta_a, "rules: ['MATCH,DIRECT']\n", 0).unwrap();

        let mut meta_b = serde_json::Map::new();
        meta_b.insert("id".to_owned(), json!("b"));
        meta_b.insert("label".to_owned(), json!("B"));
        let err = repo_b
            .put(meta_b, "rules: ['MATCH,REJECT']\n", 0)
            .unwrap_err();
        assert!(matches!(
            err,
            StorageError::Conflict {
                expected: 0,
                actual: 1
            }
        ));

        // Profile A and its source remain intact on disk.
        let loaded = repo_a.get("a").unwrap();
        assert_eq!(loaded.source, "rules: ['MATCH,DIRECT']\n");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn data_reset_removes_provider_artifacts_from_subsequent_backup_export() {
        let tmp = std::env::temp_dir().join(format!(
            "flclashm-reset-prov-{}",
            crate::store::random_hex(6).unwrap()
        ));
        let host = Arc::new(MockPlatformHost::new(&tmp));
        let providers_dir = host.paths().profiles_dir.join("providers");
        std::fs::create_dir_all(&providers_dir).unwrap();
        let stale_file = providers_dir.join("stale.yaml");
        std::fs::write(&stale_file, "payload:\n  - example.com\n").unwrap();

        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(FileStore::open(tmp.join("backend")).unwrap());
        let service = BackendService::open("inst-reset", host, compiler, store).unwrap();

        let reset_raw = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"reset-1","method":"data.reset","params":{}}"#,
        );
        let reset_resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&reset_raw).unwrap();
        assert_eq!(reset_resp.result.unwrap().status, ReceiptStatus::Succeeded);
        assert!(
            !stale_file.exists(),
            "data.reset must remove profiles_dir/providers artifacts"
        );

        let exp_raw = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"exp-after-reset","method":"backup.export","params":{}}"#,
        );
        let exp_resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&exp_raw).unwrap();
        let blob = exp_resp.result.unwrap().blob.unwrap();
        let read_req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "read-exp",
            "method": "blob.read",
            "params": { "token": blob.token, "offset": 0, "limit": 65536 }
        }))
        .unwrap();
        let read_raw = service.handle_raw(&read_req);
        let read_resp: ResponseEnvelope<crate::backup::BlobReadResponse> =
            serde_json::from_slice(&read_raw).unwrap();
        let zip_bytes = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            &read_resp.result.unwrap().data,
        )
        .unwrap();
        let entries = crate::backup::list_zip_entries(&zip_bytes).unwrap();
        assert!(
            !entries.iter().any(|e| e.starts_with("profiles/providers/")),
            "backup after reset must not contain pre-reset providers: {entries:?}"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn migrate_marks_oversized_legacy_profile_missing_and_continues() {
        let tmp = std::env::temp_dir().join(format!(
            "flclashm-legacy-big-{}",
            crate::store::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let big = vec![b'a'; crate::store::MAX_PROFILE_BYTES + 128];
        std::fs::write(tmp.join("big.yaml"), &big).unwrap();
        std::fs::write(tmp.join("ok.yaml"), "rules: ['MATCH,DIRECT']\n").unwrap();

        let store = Arc::new(InMemoryStore::new());
        let repo = crate::profiles::ProfileRepository::open(store, Arc::new(|_| Ok(()))).unwrap();
        let legacy = serde_json::to_vec(&json!({
            "profiles": [
                { "id": "big", "label": "Big" },
                { "id": "ok", "label": "Ok" }
            ]
        }))
        .unwrap();
        repo.migrate(&legacy, |id| {
            crate::profiles::read_legacy_source_file(&tmp, id)
        })
        .unwrap();
        let snap = repo.snapshot();
        assert_eq!(snap.profiles.len(), 2);
        assert!(snap.profiles[0].source_missing);
        assert!(!snap.profiles[1].source_missing);
        assert_eq!(repo.get("ok").unwrap().source, "rules: ['MATCH,DIRECT']\n");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn utf8_error_truncation_does_not_panic_and_returns_failed_receipt() {
        let service = new_service();
        let huge_id = format!("a{}", "я".repeat(1100));
        let req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "utf8-err-1",
            "method": "profile.select",
            "params": { "profileId": huge_id }
        }))
        .unwrap();
        let raw = service.handle_raw(&req);
        let resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&raw).unwrap();
        let receipt = resp.result.expect("failed receipt instead of panic");
        assert_eq!(receipt.status, ReceiptStatus::Failed);
        assert!(receipt.error.as_deref().unwrap_or("").len() <= 2048);
    }

    struct FailingRuntimeStore {
        before_commit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        inner: InMemoryStore,
        fail_save_runtime: std::sync::atomic::AtomicBool,
        fail_save_journal: std::sync::atomic::AtomicBool,
        fail_journal_on_call: std::sync::atomic::AtomicUsize,
        journal_save_calls: std::sync::atomic::AtomicUsize,
    }

    impl FailingRuntimeStore {
        fn new() -> Self {
            Self {
                inner: InMemoryStore::new(),
                before_commit: Mutex::new(None),
                fail_save_runtime: std::sync::atomic::AtomicBool::new(false),
                fail_save_journal: std::sync::atomic::AtomicBool::new(false),
                fail_journal_on_call: std::sync::atomic::AtomicUsize::new(0),
                journal_save_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl BackendStore for FailingRuntimeStore {
        fn load_catalog(&self) -> Result<CatalogDocument, StorageError> {
            self.inner.load_catalog()
        }
        fn save_catalog(&self, doc: &CatalogDocument) -> Result<(), StorageError> {
            self.inner.save_catalog(doc)
        }
        fn save_catalog_cas(
            &self,
            doc: &CatalogDocument,
            expected: u64,
        ) -> Result<(), StorageError> {
            self.inner.save_catalog_cas(doc, expected)
        }
        fn commit_catalog(
            &self,
            doc: &CatalogDocument,
            expected: u64,
            new_sources: &[(String, String)],
            prune: bool,
        ) -> Result<(), StorageError> {
            if let Some(hook) = self.before_commit.lock().unwrap().take() {
                hook();
            }
            self.inner.commit_catalog(doc, expected, new_sources, prune)
        }
        fn load_journal(&self) -> Result<ApplicationJournal, StorageError> {
            self.inner.load_journal()
        }
        fn save_journal(&self, doc: &ApplicationJournal) -> Result<(), StorageError> {
            let n = self
                .journal_save_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let fail_at = self
                .fail_journal_on_call
                .load(std::sync::atomic::Ordering::SeqCst);
            if self
                .fail_save_journal
                .load(std::sync::atomic::Ordering::SeqCst)
                || (fail_at > 0 && n == fail_at)
            {
                return Err(StorageError::Backend("injected journal failure".to_owned()));
            }
            self.inner.save_journal(doc)
        }
        fn load_runtime(&self) -> Result<RuntimeDocument, StorageError> {
            self.inner.load_runtime()
        }
        fn save_runtime(&self, doc: &RuntimeDocument) -> Result<(), StorageError> {
            if self
                .fail_save_runtime
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(StorageError::Backend("injected runtime failure".to_owned()));
            }
            self.inner.save_runtime(doc)
        }
        fn read_source(&self, hash: &str) -> Result<String, StorageError> {
            self.inner.read_source(hash)
        }
        fn write_source(&self, hash: &str, source: &str) -> Result<(), StorageError> {
            self.inner.write_source(hash, source)
        }
    }

    #[test]
    fn runtime_delegate_checks_expected_generation_persists_before_publish_and_rejects_engine() {
        let store = Arc::new(FailingRuntimeStore::new());
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let delegate = crate::runtime_delegate::LocalRuntimeDelegate::open(
            "inst-rt",
            compiler,
            Arc::clone(&store) as Arc<dyn BackendStore>,
        )
        .unwrap();

        // Stale expected_generation returns Superseded without mutating generation.
        let stale = delegate
            .submit_runtime(
                "op-stale",
                "connect",
                Some(CompileInput::default()),
                Some(99),
            )
            .unwrap_err();
        assert_eq!(stale.error_code, flclashm_api::ErrorCode::Superseded);
        assert_eq!(delegate.snapshot().generation, 0);

        // Storage error on save_runtime leaves in-memory state unchanged.
        store
            .fail_save_runtime
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let save_err =
            delegate.submit_runtime("op-fail", "connect", Some(CompileInput::default()), Some(0));
        assert!(save_err.is_err());
        assert_eq!(delegate.snapshot().generation, 0);
        assert!(!delegate.snapshot().desired_running);
        assert!(delegate.operation("op-fail").is_none());

        // Recovery succeeds once storage is healthy, and idempotent replay ignores expected_generation.
        store
            .fail_save_runtime
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let ok = delegate
            .submit_runtime("op-ok", "connect", Some(CompileInput::default()), Some(0))
            .unwrap();
        assert_eq!(ok.status, ReceiptStatus::Succeeded);
        let replay = delegate
            .submit_runtime("op-ok", "connect", Some(CompileInput::default()), Some(999))
            .unwrap();
        assert_eq!(replay.generation, ok.generation);

        // Reusing op-ok for engine.command is rejected, and fresh engine.command fails cleanly.
        let reuse = delegate.submit_engine_command(
            "op-ok",
            EngineCommand {
                method: "dns.clear".to_owned(),
                params: None,
            },
        );
        assert!(reuse.is_err());
        let fresh_eng = delegate.submit_engine_command(
            "op-eng",
            EngineCommand {
                method: "dns.clear".to_owned(),
                params: None,
            },
        );
        assert!(fresh_eng.is_err());
    }

    #[test]
    fn journal_initial_save_failure_rolls_back_registration_and_final_failure_is_consistent() {
        let store = Arc::new(FailingRuntimeStore::new());
        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-journal-fail"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let service = BackendService::open(
            "inst-jfail",
            host,
            compiler,
            Arc::clone(&store) as Arc<dyn BackendStore>,
        )
        .unwrap();

        // Initial journal save fails: op-1 must NOT remain registered so retry executes.
        store
            .fail_save_journal
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "jfail-1",
            "method": "profile.put",
            "params": {
                "metadata": { "id": "p1", "label": "P1" },
                "source": "rules: ['MATCH,DIRECT']\n"
            }
        }))
        .unwrap();
        let resp1: ResponseEnvelope<Value> =
            serde_json::from_slice(&service.handle_raw(&req)).unwrap();
        assert!(resp1.error.is_some());

        store
            .fail_save_journal
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let resp2: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&service.handle_raw(&req)).unwrap();
        assert_eq!(resp2.result.unwrap().status, ReceiptStatus::Succeeded);

        // Final journal commit failure: initial save succeeds, final commit fails ->
        // response, `operation.get`, and idempotent replay all report the same `Failed` receipt.
        let calls_so_far = store
            .journal_save_calls
            .load(std::sync::atomic::Ordering::SeqCst);
        store
            .fail_journal_on_call
            .store(calls_so_far + 2, std::sync::atomic::Ordering::SeqCst);
        let req3 = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "jfail-final",
            "method": "profile.put",
            "params": {
                "metadata": { "id": "p2", "label": "P2" },
                "source": "rules: ['MATCH,DIRECT']\n"
            }
        }))
        .unwrap();
        let resp3: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&service.handle_raw(&req3)).unwrap();
        let r3 = resp3.result.unwrap();
        assert_eq!(r3.status, ReceiptStatus::Failed);
        assert_eq!(
            r3.error.as_deref(),
            Some("application journal commit failed")
        );

        let get_req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "jfail-get",
            "method": "operation.get",
            "params": { "operationId": "jfail-final" }
        }))
        .unwrap();
        let get_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&service.handle_raw(&get_req)).unwrap();
        assert_eq!(get_resp.result.unwrap().status, ReceiptStatus::Failed);

        let replay_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&service.handle_raw(&req3)).unwrap();
        assert_eq!(replay_resp.result.unwrap().status, ReceiptStatus::Failed);
    }

    #[test]
    fn http_client_preserves_403_status_with_large_body_and_subscriptions_legacy_tz() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let big_body = "x".repeat(4096);
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                big_body.len(),
                big_body
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let client = crate::http::RustlsHttpClient::new();
        let resp = client
            .get(&crate::http::HttpRequest {
                url: format!("http://{addr}/sub"),
                headers: BTreeMap::new(),
                timeout: Duration::from_secs(5),
                max_body_bytes: 64,
            })
            .unwrap();
        assert_eq!(resp.status, 403);
        let _ = handle.join();

        // Legacy timezone offset (+03:00): 2026-12-23T12:00:00+03:00 = 09:00Z -> 25h elapsed at 10:00Z.
        let store = Arc::new(InMemoryStore::new());
        let repo = Arc::new(
            crate::profiles::ProfileRepository::open(store, Arc::new(|_| Ok(()))).unwrap(),
        );
        let mut meta = serde_json::Map::new();
        meta.insert("id".to_owned(), json!("p-tz"));
        meta.insert("url".to_owned(), json!("https://example.invalid/sub"));
        meta.insert("autoUpdate".to_owned(), json!(true));
        meta.insert(
            "autoUpdateDuration".to_owned(),
            json!(24i64 * 3_600_000_000),
        );
        meta.insert("lastUpdateDate".to_owned(), json!("2026-12-23T12:00:00"));
        repo.put(meta, "rules: ['MATCH,DIRECT']\n", 0).unwrap();

        let subs = crate::subscriptions::Subscriptions::new(
            repo,
            Arc::new(crate::http::RustlsHttpClient::new()),
            Arc::new(crate::http::SystemClock),
            "FlClashM",
            None,
        )
        .with_legacy_utc_offset(3 * 3600);
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-24T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(subs.due(now), vec!["p-tz".to_owned()]);
    }

    #[test]
    fn maintenance_refreshes_due_profiles_without_ui_and_stops_on_close() {
        #[derive(Default)]
        struct Counter(std::sync::atomic::AtomicUsize);
        impl HttpClient for Counter {
            fn get(&self, _: &crate::HttpRequest) -> Result<crate::HttpResponse, crate::HttpError> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(crate::HttpResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: b"rules: ['MATCH,REJECT']".to_vec(),
                })
            }
        }
        let http = Arc::new(Counter::default());
        let clock = Arc::new(crate::FixedClock::from_rfc3339("2026-12-24T10:00:00Z").unwrap());
        let mut opts = ServiceOptions::new(
            "maintenance",
            Arc::new(MockPlatformHost::new("/tmp/service-maintenance")),
            Arc::new(DefaultProfileCompiler::default()),
            Arc::new(InMemoryStore::new()),
        );
        opts.http_client = Some(http.clone());
        opts.clock = Some(clock.clone());
        let service = BackendService::open_with_options(opts).unwrap();
        let response = service.handle_raw(
            &serde_json::to_vec(&json!({
                "apiVersion": 1, "operationId": "initial", "method": "profile.import.url",
                "params": {"metadata": {"id": "test", "url": "https://example.invalid/sub",
                    "autoUpdate": true, "autoUpdateDuration": 3600000000_i64}}
            }))
            .unwrap(),
        );
        let receipt: ResponseEnvelope<Receipt> = serde_json::from_slice(&response).unwrap();
        assert_eq!(receipt.result.unwrap().status, ReceiptStatus::Succeeded);
        service.maintenance_tick();
        assert_eq!(http.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        clock.advance_seconds(86401);
        service.maintenance_tick();
        service.maintenance_tick();
        assert_eq!(http.0.load(std::sync::atomic::Ordering::SeqCst), 2);
        service.close();
        clock.advance_seconds(86401);
        service.maintenance_tick();
        assert_eq!(http.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn provider_host_change_pauses_scheduled_requests_until_reenabled() {
        use crate::Clock;
        struct MoveHost;
        impl HttpClient for MoveHost {
            fn get(&self, _: &crate::HttpRequest) -> Result<crate::HttpResponse, crate::HttpError> {
                Ok(crate::HttpResponse {
                    status: 200,
                    headers: BTreeMap::from([("flclashm-newdomain".into(), "NEW.example".into())]),
                    body: b"rules: ['MATCH,DIRECT']".to_vec(),
                })
            }
        }
        let repo = Arc::new(
            crate::ProfileRepository::open(Arc::new(InMemoryStore::new()), Arc::new(|_| Ok(())))
                .unwrap(),
        );
        let clock = Arc::new(crate::FixedClock::from_rfc3339("2026-12-24T10:00:00Z").unwrap());
        let subs = crate::Subscriptions::new(
            repo.clone(),
            Arc::new(MoveHost),
            clock.clone(),
            "FlClashM",
            None,
        );
        let profile = subs
            .import(
                json!({
                    "id": "test", "url": "https://old.example:444/sub?key=abc", "autoUpdate":true
                })
                .as_object()
                .unwrap()
                .clone(),
                true,
            )
            .unwrap();
        assert_eq!(
            profile.metadata["url"],
            "https://new.example:444/sub?key=abc"
        );
        clock.advance_seconds(86401);
        assert!(subs.due(clock.now()).is_empty());
        repo.update_metadata(
            "test",
            json!({"autoUpdate":true}).as_object().unwrap().clone(),
            profile.revision,
        )
        .unwrap();
        assert_eq!(subs.due(clock.now()), ["test"]);
        // Canonical casing of the same host is not another migration.
        subs.update("test", true).unwrap();
        clock.advance_seconds(86401);
        assert_eq!(subs.due(clock.now()), ["test"]);
    }

    #[test]
    fn download_cancellation_tracks_consent_but_ignores_unrelated_settings() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let repo =
            crate::ProfileRepository::open(Arc::new(InMemoryStore::new()), Arc::new(|_| Ok(())))
                .unwrap();
        let profile = repo
            .put(
                json!({"id":"p","url":"https://example.invalid/sub"})
                    .as_object()
                    .unwrap()
                    .clone(),
                "rules: ['MATCH,DIRECT']",
                0,
            )
            .unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let _watch = repo.watch_download("p", profile.revision, &cancel).unwrap();
        let patch = |settings: Value| {
            repo.update_settings(settings.as_object().unwrap(), repo.revision())
                .unwrap();
        };
        patch(json!({"themeProps":{"themeMode":"dark"}}));
        assert!(!cancel.load(Ordering::SeqCst));
        patch(json!({"sendDeviceHeaders":false}));
        assert!(cancel.load(Ordering::SeqCst));
    }

    struct PausedRefresh {
        pause_at: usize,
        attempts: std::sync::atomic::AtomicUsize,
        requests: std::sync::atomic::AtomicUsize,
        entered: std::sync::mpsc::Sender<()>,
        resume: Mutex<std::sync::mpsc::Receiver<()>>,
    }
    impl HttpClient for PausedRefresh {
        fn get(
            &self,
            request: &crate::HttpRequest,
        ) -> Result<crate::HttpResponse, crate::HttpError> {
            self.get_cancellable(request, None)
        }

        fn get_cancellable(
            &self,
            _: &crate::HttpRequest,
            cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
        ) -> Result<crate::HttpResponse, crate::HttpError> {
            if self
                .attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                == self.pause_at
            {
                self.entered.send(()).unwrap();
                self.resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
            if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst)) {
                return Err(crate::HttpError::Cancelled);
            }
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::HttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: b"rules: ['MATCH,REJECT']".to_vec(),
            })
        }
    }

    #[test]
    fn maintenance_cancels_disabled_subscriptions_in_transport_and_queue() {
        let (entered, waiting) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let clock = Arc::new(crate::FixedClock::from_rfc3339("2026-12-24T10:00:00Z").unwrap());
        let mut opts = ServiceOptions::new(
            "schedule",
            Arc::new(MockPlatformHost::new("/tmp/service-schedule")),
            Arc::new(DefaultProfileCompiler::default()),
            Arc::new(InMemoryStore::new()),
        );
        let http = Arc::new(PausedRefresh {
            pause_at: 0,
            attempts: Default::default(),
            requests: Default::default(),
            entered,
            resume: Mutex::new(paused),
        });
        opts.http_client = Some(http.clone());
        opts.clock = Some(clock.clone());
        let service = Arc::new(BackendService::open_with_options(opts).unwrap());
        let put = |op: &str, params: Value| {
            let raw = service.handle_raw(
                &serde_json::to_vec(&json!({
                    "apiVersion":1, "operationId":op, "method":"profile.put", "params":params
                }))
                .unwrap(),
            );
            let receipt = serde_json::from_slice::<ResponseEnvelope<Receipt>>(&raw)
                .unwrap()
                .result
                .unwrap();
            assert_eq!(receipt.status, ReceiptStatus::Succeeded, "{receipt:?}");
            receipt.revision.unwrap()
        };
        let create = |id: &str| {
            put(
                id,
                json!({
                    "metadata":{"id":id, "url":format!("https://example.invalid/{id}"),"autoUpdate":true},
                    "source":"rules: ['MATCH,DIRECT']"
                }),
            )
        };
        let first = create("first");
        let second = create("second");
        clock.advance_seconds(86401);
        let worker = service.clone();
        let task = thread::spawn(move || worker.maintenance_tick());
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        for (id, revision) in [("first", first), ("second", second)] {
            put(
                &format!("disable-{id}"),
                json!({
                    "metadata":{"id":id,"autoUpdate":false}, "expectedRevision":revision
                }),
            );
        }
        resume.send(()).unwrap();
        task.join().unwrap();
        assert_eq!(http.attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(http.requests.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn closing_during_background_refresh_preserves_reopened_services_journal() {
        let (entered, waiting) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let store = Arc::new(InMemoryStore::new());
        let clock = Arc::new(crate::FixedClock::from_rfc3339("2026-12-24T10:00:00Z").unwrap());
        let options = |id: &str| {
            ServiceOptions::new(
                id,
                Arc::new(MockPlatformHost::new("/tmp/service-reopen")),
                Arc::new(DefaultProfileCompiler::default()),
                store.clone(),
            )
        };
        let mut opts = options("first");
        opts.clock = Some(clock.clone());
        let http = Arc::new(PausedRefresh {
            pause_at: 1,
            attempts: Default::default(),
            requests: Default::default(),
            entered,
            resume: Mutex::new(paused),
        });
        opts.http_client = Some(http.clone());
        let service = Arc::new(BackendService::open_with_options(opts).unwrap());
        let imported = service.handle_raw(br#"{"apiVersion":1,"operationId":"import","method":"profile.import.url","params":{"metadata":{"id":"test","url":"https://example.invalid/sub","autoUpdate":true,"autoUpdateDuration":3600000000}}}"#);
        let receipt: ResponseEnvelope<Receipt> = serde_json::from_slice(&imported).unwrap();
        assert_eq!(receipt.result.unwrap().status, ReceiptStatus::Succeeded);
        clock.advance_seconds(86401);
        let worker = service.clone();
        let task = thread::spawn(move || worker.maintenance_tick());
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        service.close();

        let next = BackendService::open_with_options(options("second")).unwrap();
        let raw = next.handle_raw(br#"{"apiVersion":1,"operationId":"after-reopen","method":"settings.patch","params":{"patch":{"themeProps":{"themeMode":"dark"}}}}"#);
        let receipt: ResponseEnvelope<Receipt> = serde_json::from_slice(&raw).unwrap();
        let committed = receipt.result.unwrap();
        assert_eq!(committed.status, ReceiptStatus::Succeeded);
        resume.send(()).unwrap();
        task.join().unwrap();
        // Close must signal the in-flight HTTP client so the background refresh is cancelled.
        assert_eq!(http.requests.load(std::sync::atomic::Ordering::SeqCst), 1);
        next.close();
        let reopened = BackendService::open_with_options(options("third")).unwrap();
        assert_eq!(reopened.await_operation("after-reopen").unwrap(), committed);
    }

    #[test]
    fn await_operation_waits_for_completion_and_cancel_prevents_stale_import_commit() {
        struct BlockingHttp {
            started: (Mutex<bool>, std::sync::Condvar),
            release: (Mutex<bool>, std::sync::Condvar),
        }
        impl crate::http::HttpClient for BlockingHttp {
            fn get(
                &self,
                _request: &crate::http::HttpRequest,
            ) -> Result<crate::http::HttpResponse, crate::http::HttpError> {
                {
                    let mut s = self.started.0.lock().unwrap();
                    *s = true;
                    self.started.1.notify_all();
                }
                {
                    let mut rel = self.release.0.lock().unwrap();
                    while !*rel {
                        rel = self.release.1.wait(rel).unwrap();
                    }
                }
                Ok(crate::http::HttpResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: b"rules: ['MATCH,DIRECT']\n".to_vec(),
                })
            }
        }

        let blocker = Arc::new(BlockingHttp {
            started: (Mutex::new(false), std::sync::Condvar::new()),
            release: (Mutex::new(false), std::sync::Condvar::new()),
        });
        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-cancel-import"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(InMemoryStore::new());
        let mut opts = ServiceOptions::new("inst-cancel", host, compiler, store);
        opts.http_client = Some(Arc::clone(&blocker) as Arc<dyn crate::http::HttpClient>);
        let service = Arc::new(BackendService::open_with_options(opts).unwrap());

        let svc_import = Arc::clone(&service);
        let import_thread = thread::spawn(move || {
            let req = serde_json::to_vec(&json!({
                "apiVersion": 1,
                "operationId": "imp-cancel-1",
                "method": "profile.import.url",
                "params": {
                    "metadata": {
                        "id": "p-cancel",
                        "label": "CancelMe",
                        "url": "https://example.invalid/sub"
                    }
                }
            }))
            .unwrap();
            svc_import.handle_raw(&req)
        });

        // Wait until HTTP download is in flight.
        {
            let mut s = blocker.started.0.lock().unwrap();
            while !*s {
                s = blocker.started.1.wait(s).unwrap();
            }
        }

        // Spawn a waiter calling await_operation while still Accepted.
        let svc_wait = Arc::clone(&service);
        let wait_thread = thread::spawn(move || svc_wait.await_operation("imp-cancel-1").unwrap());

        // Cancel the in-flight operation.
        let cancel_raw = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"cancel-call","method":"operation.cancel","params":{"operationId":"imp-cancel-1"}}"#,
        );
        let cancel_resp: ResponseEnvelope<bool> = serde_json::from_slice(&cancel_raw).unwrap();
        assert_eq!(cancel_resp.result, Some(true));

        // Release HTTP response and ensure neither profile was saved nor Cancelled overwritten.
        {
            let mut rel = blocker.release.0.lock().unwrap();
            *rel = true;
            blocker.release.1.notify_all();
        }
        let awaited = wait_thread.join().unwrap();
        assert_eq!(awaited.status, ReceiptStatus::Cancelled);

        let import_raw = import_thread.join().unwrap();
        let import_resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&import_raw).unwrap();
        assert_eq!(import_resp.result.unwrap().status, ReceiptStatus::Cancelled);
        assert!(service.profile_source("p-cancel").is_err());
    }

    #[test]
    fn link_session_bounds_headers_releases_lock_during_post_and_handles_concurrent_clients() {
        let mgr = Arc::new(LinkSessionManager::new(LinkSessionConfig {
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            ttl: Duration::from_secs(30),
            request_timeout: Duration::from_millis(600),
        }));
        let session = mgr.start().unwrap();
        let parsed = url::Url::parse(&session.url).unwrap();
        let host_port = format!("{}:{}", parsed.host_str().unwrap(), parsed.port().unwrap());

        // 1. Oversized header line (> 4096 bytes) is rejected with 431 without unbounded read.
        let mut big = TcpStream::connect(&host_port).unwrap();
        big.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let junk = format!(
            "GET /{} HTTP/1.1\r\nX-Big: {}\r\n\r\n",
            session.session_id,
            "a".repeat(8192)
        );
        let _ = big.write_all(junk.as_bytes());
        let mut big_resp = String::new();
        let _ = big.read_to_string(&mut big_resp);
        assert!(big_resp.contains("431"), "expected 431, got: {big_resp}");

        // 2. A stalling unauthenticated client does not block `get()` or a legitimate GET client.
        let mut staller = TcpStream::connect(&host_port).unwrap();
        let _ = staller.write_all(b"GET /wrong HTTP/1.1\r\nHost: ");

        // `get()` must return immediately without blocking on the stalled socket.
        let started = std::time::Instant::now();
        let info = mgr.get(&session.session_id).unwrap();
        assert!(started.elapsed() < Duration::from_millis(200));
        assert_eq!(info.session_id, session.session_id);

        // A legitimate GET succeeds concurrently while staller holds its socket open.
        let mut legit = TcpStream::connect(&host_port).unwrap();
        legit
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let req = format!(
            "GET /{} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n",
            session.session_id
        );
        legit.write_all(req.as_bytes()).unwrap();
        let mut legit_resp = String::new();
        legit.read_to_string(&mut legit_resp).unwrap();
        assert!(legit_resp.contains("200 OK"), "got: {legit_resp}");

        // 3. Slow drip POST does not hold mutex (`get()` stays responsive) and hits overall deadline.
        let mut slow_post = TcpStream::connect(&host_port).unwrap();
        slow_post
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let post_hdr = format!(
            "POST /{} HTTP/1.1\r\nHost: {host_port}\r\nContent-Length: 100\r\nConnection: close\r\n\r\nlink=",
            session.session_id
        );
        slow_post.write_all(post_hdr.as_bytes()).unwrap();
        let check_start = std::time::Instant::now();
        assert!(mgr.get(&session.session_id).is_ok());
        assert!(
            check_start.elapsed() < Duration::from_millis(200),
            "get() must not block while POST body is being read"
        );
        let mut slow_resp = String::new();
        let _ = slow_post.read_to_string(&mut slow_resp);
        assert!(
            slow_resp.contains("408") || slow_resp.contains("400"),
            "expected timeout/bad request for incomplete slow POST, got: {slow_resp}"
        );
        drop(staller);
        mgr.close();
    }

    #[test]
    fn data_reset_invalidates_inflight_import_and_age_secret_key_rejects_before_http() {
        struct CountingBlockingHttp {
            calls: std::sync::atomic::AtomicUsize,
            started: (Mutex<bool>, std::sync::Condvar),
            release: (Mutex<bool>, std::sync::Condvar),
        }
        impl crate::http::HttpClient for CountingBlockingHttp {
            fn get(
                &self,
                _request: &crate::http::HttpRequest,
            ) -> Result<crate::http::HttpResponse, crate::http::HttpError> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                {
                    let mut s = self.started.0.lock().unwrap();
                    *s = true;
                    self.started.1.notify_all();
                }
                {
                    let mut rel = self.release.0.lock().unwrap();
                    while !*rel {
                        rel = self.release.1.wait(rel).unwrap();
                    }
                }
                Ok(crate::http::HttpResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: b"rules: ['MATCH,DIRECT']\n".to_vec(),
                })
            }
        }

        let http = Arc::new(CountingBlockingHttp {
            calls: std::sync::atomic::AtomicUsize::new(0),
            started: (Mutex::new(false), std::sync::Condvar::new()),
            release: (Mutex::new(false), std::sync::Condvar::new()),
        });
        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-reset-race"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(InMemoryStore::new());
        let mut opts = ServiceOptions::new("inst-reset-race", host, compiler, store);
        opts.http_client = Some(Arc::clone(&http) as Arc<dyn crate::http::HttpClient>);
        let service = Arc::new(BackendService::open_with_options(opts).unwrap());

        // 1. Profile with ageSecretKey rejects BEFORE making any HTTP request.
        let put_age = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "put-age",
            "method": "profile.put",
            "params": {
                "metadata": {
                    "id": "age1",
                    "label": "Age",
                    "url": "https://example.invalid/age",
                    "ageSecretKey": "test-key-placeholder"
                },
                "source": "rules: ['MATCH,DIRECT']\n"
            }
        }))
        .unwrap();
        let _ = service.handle_raw(&put_age);
        let refresh_age = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "ref-age",
            "method": "subscription.refresh",
            "params": { "profileId": "age1" }
        }))
        .unwrap();
        let refresh_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&service.handle_raw(&refresh_age)).unwrap();
        assert_eq!(refresh_resp.result.unwrap().status, ReceiptStatus::Failed);
        assert_eq!(http.calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 2. In-flight `profile.import.url` finishing AFTER `data.reset` must NOT recreate profile.
        let svc_imp = Arc::clone(&service);
        let imp_handle = thread::spawn(move || {
            let req = serde_json::to_vec(&json!({
                "apiVersion": 1,
                "operationId": "imp-stale-after-reset",
                "method": "profile.import.url",
                "params": {
                    "metadata": {
                        "id": "ghost",
                        "label": "Ghost",
                        "url": "https://example.invalid/ghost"
                    }
                }
            }))
            .unwrap();
            svc_imp.handle_raw(&req)
        });

        {
            let mut s = http.started.0.lock().unwrap();
            while !*s {
                s = http.started.1.wait(s).unwrap();
            }
        }

        // Complete `data.reset` while import download is still blocked.
        let reset_resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&service.handle_raw(
            br#"{"apiVersion":1,"operationId":"reset-now","method":"data.reset","params":{}}"#,
        ))
        .unwrap();
        assert_eq!(reset_resp.result.unwrap().status, ReceiptStatus::Succeeded);

        // Now release HTTP response after `resetting` is already back to `false`.
        {
            let mut rel = http.release.0.lock().unwrap();
            *rel = true;
            http.release.1.notify_all();
        }
        let imp_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&imp_handle.join().unwrap()).unwrap();
        assert_ne!(imp_resp.result.unwrap().status, ReceiptStatus::Succeeded);
        assert!(
            service.profile_source("ghost").is_err(),
            "stale download must not resurrect profile after data.reset"
        );
    }

    #[test]
    fn concurrent_check_notices_deduplicates_across_threads() {
        struct SlowNotifier {
            count: std::sync::atomic::AtomicUsize,
        }
        impl crate::notifications::SubscriptionNotifier for SlowNotifier {
            fn notify_subscription(
                &self,
                _notice: &crate::notifications::SubscriptionNotice,
            ) -> Result<bool, String> {
                thread::sleep(Duration::from_millis(25));
                self.count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(true)
            }
        }

        let notifier = Arc::new(SlowNotifier {
            count: std::sync::atomic::AtomicUsize::new(0),
        });
        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-notice-race"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(InMemoryStore::new());
        let mut opts = ServiceOptions::new("inst-notices", host, compiler, store);
        opts.notifier =
            Some(Arc::clone(&notifier) as Arc<dyn crate::notifications::SubscriptionNotifier>);
        let service = Arc::new(BackendService::open_with_options(opts).unwrap());

        let now = chrono::DateTime::parse_from_rfc3339("2026-11-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let expire = now.timestamp() + 2 * 86_400 + 3600;
        let put_req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "put-notice-p1",
            "method": "profile.put",
            "params": {
                "metadata": {
                    "id": "np1",
                    "label": "NoticeSub",
                    "subscriptionInfo": { "expire": expire }
                },
                "source": "rules: ['MATCH,DIRECT']\n"
            }
        }))
        .unwrap();
        let _ = service.handle_raw(&put_req);

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let s1 = Arc::clone(&service);
        let b1 = Arc::clone(&barrier);
        let t1 = thread::spawn(move || {
            b1.wait();
            s1.check_notices(now).unwrap();
        });
        let s2 = Arc::clone(&service);
        let b2 = Arc::clone(&barrier);
        let t2 = thread::spawn(move || {
            b2.wait();
            s2.check_notices(now).unwrap();
        });
        t1.join().unwrap();
        t2.join().unwrap();
        assert_eq!(
            notifier.count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "concurrent check_notices must deliver each threshold notice only once"
        );
    }

    #[test]
    fn custom_inspect_injects_rule_providers_from_global_dns_overrides() {
        let tmp = std::env::temp_dir().join(format!(
            "flclashm-global-dns-rp-{}",
            crate::store::random_hex(6).unwrap()
        ));
        std::fs::create_dir_all(&tmp).unwrap();

        let mut meta = serde_json::Map::new();
        meta.insert("id".to_owned(), json!("custom-global-dns"));
        meta.insert("type".to_owned(), json!("custom"));

        let mut settings = serde_json::Map::new();
        settings.insert(
            "patchClashConfig".to_owned(),
            json!({
                "dns-override-keys": ["nameserver-policy"],
                "dns": {
                    "enable": true,
                    "nameserver-policy": {
                        "rule-set:global-dns-rp": "1.1.1.1"
                    }
                }
            }),
        );

        let input = CompileInput {
            profile: Some(flclashm_compiler::RawProfile {
                id: "custom-global-dns".to_owned(),
                metadata: meta,
                text: "{}".to_owned(),
                revision: 1,
                source_missing: false,
            }),
            settings,
            authoring: Some(json!({
                "clashProviders": [
                    {
                        "id": 42,
                        "label": "global-dns-rp",
                        "url": "https://example.invalid/global-dns.yaml",
                        "behavior": "domain",
                        "format": "yaml"
                    }
                ]
            })),
            ..Default::default()
        };

        let inspected =
            crate::inspect::inspect_profile_input_with_dir(&input, &tmp.to_string_lossy()).unwrap();
        let rule_providers = inspected.config["rule-providers"].as_object().unwrap();
        assert_eq!(
            rule_providers["global-dns-rp"]["type"],
            json!("http"),
            "global DNS override rule-set must be injected into rule-providers"
        );
        let rendered =
            crate::inspect::build_profile_config_with_dir(&input, &tmp.to_string_lossy()).unwrap();
        assert!(rendered["rule-providers"]["global-dns-rp"].is_object());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn runtime_delegate_accepts_go_migrated_engine_command_replay_and_rejects_param_mismatch() {
        let cmd = EngineCommand {
            method: "dns.clear".to_owned(),
            params: Some(json!({ "z": 2, "a": 1 })),
        };
        // Exact Go wire bytes for `Request{APIVersion: 1, OperationID: "", Method: "engine.command", Input: canonical(cmd)}`.
        let expected_go_wire = r#"{"apiVersion":1,"operationId":"","method":"engine.command","params":{"method":"dns.clear","params":{"a":1,"z":2}}}"#;
        let expected_go_fp = crate::store::sha256_hex(expected_go_wire.as_bytes());
        assert_eq!(
            crate::runtime_delegate::engine_command_fingerprint(&cmd),
            expected_go_fp
        );

        let store = Arc::new(InMemoryStore::new());
        let mut doc = RuntimeDocument {
            generation: 3,
            ..Default::default()
        };
        doc.receipts.push(Receipt {
            permission_required: false,
            operation_id: "eng-go-1".to_owned(),
            fingerprint: Some(expected_go_fp),
            method: Some("engine.command".to_owned()),
            status: ReceiptStatus::Succeeded,
            generation: Some(3),
            revision: None,
            profile_id: None,
            runtime_operation_id: None,
            blob: None,
            error: None,
            error_code: None,
            error_details: BTreeMap::new(),
        });
        store.save_runtime(&doc).unwrap();

        let compiler = Arc::new(DefaultProfileCompiler::default());
        let delegate =
            crate::runtime_delegate::LocalRuntimeDelegate::open("inst-go-eng", compiler, store)
                .unwrap();

        // Exact replay (even with different JSON key order) returns migrated receipt.
        let replayed = delegate
            .submit_engine_command(
                "eng-go-1",
                EngineCommand {
                    method: "dns.clear".to_owned(),
                    params: Some(json!({ "a": 1, "z": 2 })),
                },
            )
            .unwrap();
        assert_eq!(replayed.status, ReceiptStatus::Succeeded);
        assert_eq!(replayed.method.as_deref(), Some("engine.command"));

        // Different params with same operationId must be rejected.
        let param_conflict = delegate.submit_engine_command(
            "eng-go-1",
            EngineCommand {
                method: "dns.clear".to_owned(),
                params: Some(json!({ "a": 999, "z": 2 })),
            },
        );
        assert!(param_conflict.is_err());

        // Different engine command method must be rejected.
        let method_conflict = delegate.submit_engine_command(
            "eng-go-1",
            EngineCommand {
                method: "cache.clear".to_owned(),
                params: Some(json!({ "a": 1, "z": 2 })),
            },
        );
        assert!(method_conflict.is_err());

        // Reusing engine.command operationId for a runtime command must be rejected.
        let runtime_conflict = delegate.submit_runtime("eng-go-1", "stop", None, None);
        assert!(runtime_conflict.is_err());
    }

    struct FastHttp;
    impl crate::http::HttpClient for FastHttp {
        fn get(
            &self,
            _request: &crate::http::HttpRequest,
        ) -> Result<crate::http::HttpResponse, crate::http::HttpError> {
            Ok(crate::http::HttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: b"rules: ['MATCH,DIRECT']\n".to_vec(),
            })
        }
    }

    fn start_closing(service: &Arc<BackendService>) -> thread::JoinHandle<()> {
        let worker = service.clone();
        let closing = thread::spawn(move || worker.close());
        // Observe the admission barrier without depending on the worker thread timing.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let raw = service.handle_raw(br#"{"apiVersion":1,"operationId":"query","method":"operation.get","params":{"operationId":"query"}}"#);
            let response: ResponseEnvelope<Receipt> = serde_json::from_slice(&raw).unwrap();
            if response
                .error
                .is_some_and(|err| err.code == TransportErrorCode::BackendClosed)
            {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        closing
    }

    #[test]
    fn closing_during_delete_waits_for_catalog_and_final_receipt() {
        let store = Arc::new(FailingRuntimeStore::new());
        let open = |instance| {
            BackendService::open(
                instance,
                Arc::new(MockPlatformHost::new("/tmp/service-close-delete")),
                Arc::new(DefaultProfileCompiler::default()),
                store.clone(),
            )
            .unwrap()
        };
        let service = Arc::new(open("first"));
        let put: ResponseEnvelope<Receipt> = serde_json::from_slice(&service.handle_raw(
            br#"{"apiVersion":1,"operationId":"put","method":"profile.put","params":{"metadata":{"id":"p"},"source":"rules: ['MATCH,DIRECT']"}}"#
        )).unwrap();
        let request = serde_json::to_vec(&json!({
            "apiVersion":1,"operationId":"delete","method":"profile.delete",
            "params":{"profileId":"p","expectedRevision":put.result.unwrap().revision.unwrap()}
        }))
        .unwrap();
        let (entered, waiting) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        *store.before_commit.lock().unwrap() = Some(Box::new(move || {
            entered.send(()).unwrap();
            paused.recv_timeout(Duration::from_secs(10)).unwrap();
        }));
        let worker = service.clone();
        let delete = thread::spawn(move || worker.handle_raw(&request));
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        let closing = start_closing(&service);
        resume.send(()).unwrap();
        closing.join().unwrap();
        let reopened = open("second");
        let receipt = reopened.await_operation("delete").unwrap();
        assert_eq!(receipt.status, ReceiptStatus::Succeeded);
        assert!(reopened.snapshot().unwrap().catalog.profiles.is_empty());
        let response: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&delete.join().unwrap()).unwrap();
        assert_eq!(response.result, Some(receipt));
    }

    #[test]
    fn close_cancels_proxy_copy_before_catalog_commit() {
        let store = Arc::new(InMemoryStore::new());
        let mut opts = ServiceOptions::new(
            "copy",
            Arc::new(MockPlatformHost::new("/tmp/service-close-copy")),
            Arc::new(DefaultProfileCompiler::default()),
            store.clone(),
        );
        let (entered, waiting) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let paused = Mutex::new(paused);
        opts.read_proxy_definition = Some(Arc::new(move |name| {
            entered.send(()).unwrap();
            paused
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            Ok(
                json!({"name":name,"type":"http","server":"example.org","port":8080})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
        }));
        let service = Arc::new(BackendService::open_with_options(opts).unwrap());
        let revision = store.load_catalog().unwrap().revision;
        let worker = service.clone();
        let copy = thread::spawn(move || {
            worker.handle_raw(
            br#"{"apiVersion":1,"operationId":"copy","method":"authoring.copyProxy","params":{"name":"proxy"}}"#
        )
        });
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        service.close();
        resume.send(()).unwrap();
        copy.join().unwrap();
        assert_eq!(store.load_catalog().unwrap().revision, revision);
    }

    #[test]
    fn closing_during_import_commit_preserves_selection_and_final_receipt_on_reopen() {
        let store = Arc::new(InMemoryStore::new());
        let options = |id: &str| {
            ServiceOptions::new(
                id,
                Arc::new(MockPlatformHost::new("/tmp/service-close-commit")),
                Arc::new(DefaultProfileCompiler::default()),
                store.clone(),
            )
        };
        let (entered, waiting) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let paused = Mutex::new(paused);
        let mut opts = options("first");
        opts.http_client = Some(Arc::new(FastHttp));
        opts.validate_source = Some(Arc::new(move |_| {
            entered.send(()).unwrap();
            paused
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
            Ok(())
        }));
        let service = Arc::new(BackendService::open_with_options(opts).unwrap());
        let request = br#"{"apiVersion":1,"operationId":"import","method":"profile.import.url","params":{"metadata":{"id":"p","url":"https://example.invalid/sub"},"select":true}}"#;
        let worker = service.clone();
        let import = thread::spawn(move || worker.handle_raw(request));
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        let closing = start_closing(&service);
        resume.send(()).unwrap();
        closing.join().unwrap();
        let reopened = BackendService::open_with_options(options("second")).unwrap();
        let receipt = reopened.await_operation("import").unwrap();
        assert_eq!(receipt.status, ReceiptStatus::Succeeded);
        assert_eq!(receipt.profile_id.as_deref(), Some("p"));
        assert_eq!(
            receipt.revision,
            Some(reopened.profile_source("p").unwrap().revision)
        );
        assert_eq!(
            reopened.snapshot().unwrap().catalog.settings["currentProfileId"],
            "p"
        );
        assert!(receipt.runtime_operation_id.is_some());
        for raw in [import.join().unwrap(), reopened.handle_raw(request)] {
            let response: ResponseEnvelope<Receipt> = serde_json::from_slice(&raw).unwrap();
            assert_eq!(response.result.as_ref(), Some(&receipt));
        }
    }

    #[test]
    fn operation_cancel_during_irreversible_profile_commit_is_rejected_by_blocking_validator() {
        let in_validator = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let release_validator = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let iv = Arc::clone(&in_validator);
        let rv = Arc::clone(&release_validator);

        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-cancel-commit"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(InMemoryStore::new());
        let mut opts = ServiceOptions::new("inst-cancel-commit", host, compiler, store);
        opts.http_client = Some(Arc::new(FastHttp));
        opts.validate_source = Some(Arc::new(move |_src: &str| {
            {
                let mut entered = iv.0.lock().unwrap();
                *entered = true;
                iv.1.notify_all();
            }
            {
                let mut rel = rv.0.lock().unwrap();
                while !*rel {
                    rel = rv.1.wait(rel).unwrap();
                }
            }
            Ok(())
        }));
        let service = Arc::new(BackendService::open_with_options(opts).unwrap());

        let svc_imp = Arc::clone(&service);
        let imp_thread = thread::spawn(move || {
            let req = serde_json::to_vec(&json!({
                "apiVersion": 1,
                "operationId": "imp-commit-1",
                "method": "profile.import.url",
                "params": {
                    "metadata": {
                        "id": "p-commit",
                        "label": "CommitMe",
                        "url": "https://example.invalid/sub"
                    }
                }
            }))
            .unwrap();
            svc_imp.handle_raw(&req)
        });

        // Wait until `profiles.put` has entered the blocking validator (past irreversible commit gate).
        {
            let mut entered = in_validator.0.lock().unwrap();
            while !*entered {
                entered = in_validator.1.wait(entered).unwrap();
            }
        }

        // Cancel must return `false` because the profile commit is already in progress.
        let cancel_raw = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"cancel-late","method":"operation.cancel","params":{"operationId":"imp-commit-1"}}"#,
        );
        let cancel_resp: ResponseEnvelope<bool> = serde_json::from_slice(&cancel_raw).unwrap();
        assert_eq!(cancel_resp.result, Some(false));

        // Release validator and confirm import completes as Succeeded with profile persisted.
        {
            let mut rel = release_validator.0.lock().unwrap();
            *rel = true;
            release_validator.1.notify_all();
        }
        let imp_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&imp_thread.join().unwrap()).unwrap();
        assert_eq!(imp_resp.result.unwrap().status, ReceiptStatus::Succeeded);
        assert!(service.profile_source("p-commit").is_ok());
    }

    #[test]
    fn dispatch_rejects_import_when_reset_completes_between_initial_check_and_registration() {
        struct CountingHttp(std::sync::atomic::AtomicUsize);
        impl crate::http::HttpClient for CountingHttp {
            fn get(
                &self,
                _request: &crate::http::HttpRequest,
            ) -> Result<crate::http::HttpResponse, crate::http::HttpError> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(crate::http::HttpResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: b"rules: ['MATCH,DIRECT']\n".to_vec(),
                })
            }
        }

        struct ResetInjectingRuntime {
            inner: crate::runtime_delegate::LocalRuntimeDelegate,
            hook_op_id: String,
            service_slot: Mutex<Option<Arc<BackendService>>>,
            triggered: std::sync::atomic::AtomicBool,
        }

        impl RuntimeDelegate for ResetInjectingRuntime {
            fn snapshot(&self) -> RuntimeSnapshot {
                self.inner.snapshot()
            }
            fn applied(&self) -> Option<(Arc<RuntimePlan>, Value)> {
                self.inner.applied()
            }
            fn runtime_inputs(&self) -> (Option<Value>, Option<Value>) {
                self.inner.runtime_inputs()
            }
            fn operation(&self, operation_id: &str) -> Option<Receipt> {
                // Runs right after `dispatch_application_command` checked `resetting == false`
                // and BEFORE it acquires `self.state` to register the operation.
                if operation_id == self.hook_op_id
                    && !self
                        .triggered
                        .swap(true, std::sync::atomic::Ordering::SeqCst)
                    && let Some(svc) = self.service_slot.lock().unwrap().clone()
                {
                    let reset_raw = svc.handle_raw(
                        br#"{"apiVersion":1,"operationId":"interleaved-reset","method":"data.reset","params":{}}"#,
                    );
                    let reset_resp: ResponseEnvelope<Receipt> =
                        serde_json::from_slice(&reset_raw).unwrap();
                    assert_eq!(reset_resp.result.unwrap().status, ReceiptStatus::Succeeded);
                }
                self.inner.operation(operation_id)
            }
            fn cancel(&self, operation_id: &str) -> bool {
                self.inner.cancel(operation_id)
            }
            fn submit_runtime(
                &self,
                operation_id: &str,
                method: &str,
                input: Option<CompileInput>,
                expected_generation: Option<u64>,
            ) -> Result<Receipt, RuntimeDelegateError> {
                self.inner
                    .submit_runtime(operation_id, method, input, expected_generation)
            }
            fn submit_engine_command(
                &self,
                operation_id: &str,
                command: EngineCommand,
            ) -> Result<Receipt, RuntimeDelegateError> {
                self.inner.submit_engine_command(operation_id, command)
            }
        }

        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-reset-window"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(InMemoryStore::new());
        let http = Arc::new(CountingHttp(std::sync::atomic::AtomicUsize::new(0)));
        let runtime = Arc::new(ResetInjectingRuntime {
            inner: crate::runtime_delegate::LocalRuntimeDelegate::open(
                "inst-reset-window",
                Arc::clone(&compiler) as Arc<dyn flclashm_compiler::ProfileCompiler>,
                Arc::clone(&store) as Arc<dyn BackendStore>,
            )
            .unwrap(),
            hook_op_id: "raced-import".to_owned(),
            service_slot: Mutex::new(None),
            triggered: std::sync::atomic::AtomicBool::new(false),
        });

        let mut opts = ServiceOptions::new("inst-reset-window", host, compiler, store);
        opts.http_client = Some(Arc::clone(&http) as Arc<dyn crate::http::HttpClient>);
        opts.runtime = Some(Arc::clone(&runtime) as Arc<dyn RuntimeDelegate>);
        let service = Arc::new(BackendService::open_with_options(opts).unwrap());
        *runtime.service_slot.lock().unwrap() = Some(Arc::clone(&service));

        let req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "raced-import",
            "method": "profile.import.url",
            "params": {
                "metadata": {
                    "id": "raced-p1",
                    "label": "Raced",
                    "url": "https://example.invalid/raced"
                }
            }
        }))
        .unwrap();
        let resp: ResponseEnvelope<Value> =
            serde_json::from_slice(&service.handle_raw(&req)).unwrap();
        assert!(
            resp.error
                .as_ref()
                .is_some_and(|e| e.message.contains("data reset in progress")),
            "import racing past reset must be rejected before registration, got: {resp:?}"
        );
        assert_eq!(http.0.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(service.profile_source("raced-p1").is_err());

        // Break Arc cycle cleanly before dropping.
        *runtime.service_slot.lock().unwrap() = None;
    }

    #[test]
    fn in_memory_store_prune_sources_preserves_currently_referenced_catalog_digests() {
        let store = InMemoryStore::new();
        let src_a = "rules: ['MATCH,DIRECT']\n";
        let src_b = "rules: ['MATCH,REJECT']\n";
        let hash_a = crate::store::sha256_hex(src_a.as_bytes());
        let hash_b = crate::store::sha256_hex(src_b.as_bytes());

        let mut doc = CatalogDocument {
            revision: 1,
            migrated: true,
            ..Default::default()
        };
        doc.profiles.push(flclashm_api::CatalogProfile {
            source_missing: false,
            metadata: serde_json::Map::from_iter([("id".to_owned(), json!("a"))]),
            revision: 1,
            digest: Some(hash_a.clone()),
        });
        doc.profiles.push(flclashm_api::CatalogProfile {
            source_missing: false,
            metadata: serde_json::Map::from_iter([("id".to_owned(), json!("b"))]),
            revision: 1,
            digest: Some(hash_b.clone()),
        });
        store
            .commit_catalog(
                &doc,
                0,
                &[
                    (hash_a.clone(), src_a.to_owned()),
                    (hash_b.clone(), src_b.to_owned()),
                ],
                false,
            )
            .unwrap();

        // A stale caller prunes using a snapshot containing only `hash_a`:
        // `hash_b` is still referenced by the current stored catalog and must survive.
        let stale_keep = std::collections::BTreeSet::from([hash_a.clone()]);
        store.prune_sources(&stale_keep).unwrap();
        assert_eq!(store.read_source(&hash_a).unwrap(), src_a);
        assert_eq!(store.read_source(&hash_b).unwrap(), src_b);
    }

    #[test]
    fn yaml_nested_anchors_avoid_parse_amplification_and_quote_merge_key() {
        // 60 nested anchored mappings wrapping a 64 KiB scalar must parse in O(N) memory.
        let mut yaml = String::new();
        for i in 0..60 {
            for _ in 0..i {
                yaml.push_str("  ");
            }
            yaml.push_str(&format!("k{i}: &a{i}\n"));
        }
        for _ in 0..60 {
            yaml.push_str("  ");
        }
        yaml.push_str("leaf: \"");
        yaml.push_str(&"x".repeat(65_536));
        yaml.push_str("\"\n");

        let parsed = crate::codec::parse_profile_yaml(&yaml).unwrap();
        assert!(parsed.contains_key("k0"));

        // Literal key `<<` must be quoted when rendered so it round-trips as a literal key,
        // never as a YAML merge key.
        let rendered = crate::codec::render_yaml_from_json(&json!({
            "<<": { "a": 1 },
            "normal": "ok"
        }));
        assert!(
            rendered.contains("\"<<\":"),
            "expected quoted `<<` key, got:\n{rendered}"
        );
        let round_trip = crate::codec::parse_profile_yaml(&rendered).unwrap();
        assert_eq!(round_trip.get("<<"), Some(&json!({ "a": 1 })));
        assert_eq!(round_trip.get("normal"), Some(&json!("ok")));
    }

    #[test]
    fn decode_links_handles_multiline_base64() {
        use base64::Engine as _;
        let raw_links = concat!(
            "vless://11111111-1111-1111-1111-111111111111@example.com:443?type=tcp#One\n",
            "vless://22222222-2222-2222-2222-222222222222@example.org:443?type=tcp#Two\n"
        );
        let encoded = base64::engine::general_purpose::STANDARD.encode(raw_links.as_bytes());
        let wrapped = encoded
            .as_bytes()
            .chunks(32)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join("\r\n");
        let proxies = crate::codec::decode_links(&wrapped).unwrap();
        assert_eq!(proxies.len(), 2);
        assert_eq!(proxies[0].get("name"), Some(&json!("One")));
        assert_eq!(proxies[1].get("name"), Some(&json!("Two")));
    }

    #[test]
    fn inspect_computes_android_access_control_for_ordinary_and_custom_profiles() {
        let ordinary_input = flclashm_compiler::CompileInput {
            version: 1,
            catalog_revision: 1,
            profile: Some(flclashm_compiler::RawProfile {
                id: "ord-1".to_owned(),
                revision: 1,
                text: "tun:\n  enable: true\n  include-package:\n    - com.example.app\n    - com.makriq.flclash\nrules:\n  - MATCH,DIRECT\n".to_owned(),
                metadata: serde_json::Map::from_iter([
                    ("id".to_owned(), json!("ord-1")),
                    ("type".to_owned(), json!("file")),
                ]),
                source_missing: false,
            }),
            profiles: BTreeMap::new(),
            settings: serde_json::Map::new(),
            authoring: None,
            capabilities: flclashm_compiler::CompileCapabilities {
                platform: "android".to_owned(),
                self_packages: vec!["com.makriq.flclash".to_owned()],
            },
        };
        let ord = crate::inspect::inspect_profile_input(&ordinary_input).unwrap();
        let ac = ord
            .access_control
            .expect("android ordinary profile must report accessControl");
        assert_eq!(ac.get("enable"), Some(&json!(true)));
        assert_eq!(ac.get("mode"), Some(&json!("acceptSelected")));
        assert_eq!(ac.get("acceptList"), Some(&json!(["com.example.app"])));

        // Custom profile with `tun.exclude-package` in customConfig.
        let custom_input = flclashm_compiler::CompileInput {
            version: 1,
            catalog_revision: 1,
            profile: Some(flclashm_compiler::RawProfile {
                id: "cust-1".to_owned(),
                revision: 1,
                text: "{}".to_owned(),
                metadata: serde_json::Map::from_iter([
                    ("id".to_owned(), json!("cust-1")),
                    ("type".to_owned(), json!("custom")),
                    (
                        "customConfig".to_owned(),
                        json!({
                            "tun": {
                                "enable": true,
                                "exclude-package": ["com.example.bypass"]
                            }
                        }),
                    ),
                ]),
                source_missing: false,
            }),
            profiles: BTreeMap::new(),
            settings: serde_json::Map::new(),
            authoring: None,
            capabilities: flclashm_compiler::CompileCapabilities {
                platform: "android".to_owned(),
                self_packages: vec!["com.makriq.flclash".to_owned()],
            },
        };
        let cust = crate::inspect::inspect_profile_input(&custom_input).unwrap();
        let cust_ac = cust
            .access_control
            .expect("android custom profile must report accessControl");
        assert_eq!(cust_ac.get("mode"), Some(&json!("rejectSelected")));
        let reject_list = cust_ac.get("rejectList").and_then(Value::as_array).unwrap();
        assert!(reject_list.contains(&json!("com.example.bypass")));
        assert!(reject_list.contains(&json!("com.makriq.flclash")));

        // Non-Android platform reports no accessControl.
        let mut desktop_input = ordinary_input;
        desktop_input.capabilities.platform = "linux".to_owned();
        let desktop = crate::inspect::inspect_profile_input(&desktop_input).unwrap();
        assert!(desktop.access_control.is_none());
    }

    #[test]
    fn inspect_and_render_do_not_fail_without_package_deps_but_keep_conflict_fatal() {
        let make_input = |yaml: &str| flclashm_compiler::CompileInput {
            version: 1,
            catalog_revision: 1,
            profile: Some(flclashm_compiler::RawProfile {
                id: "pkg-1".to_owned(),
                revision: 1,
                text: yaml.to_owned(),
                metadata: serde_json::Map::from_iter([
                    ("id".to_owned(), json!("pkg-1")),
                    ("type".to_owned(), json!("file")),
                ]),
                source_missing: false,
            }),
            profiles: BTreeMap::new(),
            settings: serde_json::Map::new(),
            authoring: None,
            capabilities: flclashm_compiler::CompileCapabilities {
                platform: "android".to_owned(),
                self_packages: vec!["com.makriq.flclash".to_owned()],
            },
        };

        // Wildcard without installed_packages: succeeds with diagnostic and accessControl = None.
        let wildcard_input = make_input(
            "tun:\n  enable: true\n  include-package:\n    - com.example.*\nrules:\n  - MATCH,DIRECT\n",
        );
        let without_deps = crate::inspect::inspect_profile_input(&wildcard_input).unwrap();
        assert!(without_deps.access_control.is_none());
        assert!(
            without_deps
                .diagnostics
                .iter()
                .any(|d| d.contains("inventory is unavailable")),
            "expected diagnostic when installed package inventory is unavailable: {:?}",
            without_deps.diagnostics
        );
        // `profile.render` config build must also succeed without package deps.
        assert!(crate::inspect::build_profile_config(&wildcard_input).is_ok());

        // With installed_packages provided: resolves wildcard accurately and applies self-bypass.
        let installed = vec![
            "com.example.one".to_owned(),
            "com.example.two".to_owned(),
            "org.other.app".to_owned(),
        ];
        let with_deps = crate::inspect::inspect_profile_input_with_options(
            &wildcard_input,
            "",
            crate::inspect::InspectPackageDeps {
                installed_packages: Some(&installed),
                package_lists: None,
            },
        )
        .unwrap();
        let ac = with_deps
            .access_control
            .expect("wildcard should resolve when installed_packages is supplied");
        assert_eq!(
            ac.get("acceptList"),
            Some(&json!(["com.example.one", "com.example.two"]))
        );

        // Remote URL package list without store: succeeds with diagnostic, resolves when supplied.
        let url_input = make_input(
            "tun:\n  enable: true\n  exclude-package-url:\n    - https://example.invalid/pkgs.txt\nrules:\n  - MATCH,DIRECT\n",
        );
        let url_no_store = crate::inspect::inspect_profile_input(&url_input).unwrap();
        assert!(url_no_store.access_control.is_none());
        assert!(
            url_no_store
                .diagnostics
                .iter()
                .any(|d| d.contains("package list store is unavailable"))
        );

        let mut lists = BTreeMap::new();
        lists.insert(
            "https://example.invalid/pkgs.txt".to_owned(),
            "com.example.one\n".to_owned(),
        );
        let url_with_deps = crate::inspect::inspect_profile_input_with_options(
            &url_input,
            "",
            crate::inspect::InspectPackageDeps {
                installed_packages: Some(&installed),
                package_lists: Some(&lists),
            },
        )
        .unwrap();
        let url_ac = url_with_deps.access_control.expect(
            "URL list should resolve when package_lists and installed_packages are supplied",
        );
        assert_eq!(url_ac.get("mode"), Some(&json!("rejectSelected")));
        let reject_list = url_ac.get("rejectList").and_then(Value::as_array).unwrap();
        assert!(reject_list.contains(&json!("com.example.one")));
        assert!(reject_list.contains(&json!("com.makriq.flclash")));

        // Include + exclude conflict MUST remain fatal even when deps are unavailable.
        let conflict_input = make_input(
            "tun:\n  enable: true\n  include-package-url:\n    - https://example.invalid/inc.txt\n  exclude-package:\n    - com.example.*\nrules:\n  - MATCH,DIRECT\n",
        );
        let conflict_err = crate::inspect::inspect_profile_input(&conflict_input)
            .expect_err("include + exclude conflict must stay fatal");
        assert!(conflict_err.contains("either include or exclude"));
    }

    #[test]
    fn custom_import_renames_logical_rule_set_references_without_prefix_corruption() {
        let dir = std::env::temp_dir().join(format!(
            "flclashm-logical-rule-set-rename-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let host = Arc::new(MockPlatformHost::new(&dir));
        let store: Arc<dyn BackendStore> = Arc::new(InMemoryStore::new());
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let service = BackendService::open("inst-logical", host, compiler, store).unwrap();

        // Pre-occupy rule-provider label `ads` so the imported provider is renamed to `ads(1)`.
        let seed_req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "op-seed-ads",
            "method": "authoring.replace",
            "params": {
                "expectedRevision": 1,
                "collections": {
                    "clashProviders": [{
                        "id": "rp-existing-ads",
                        "label": "ads",
                        "behavior": "domain",
                        "format": "yaml",
                        "contentBase64": "cGF5bG9hZDoKICAtIGV4YW1wbGUub3JnCg=="
                    }]
                }
            }
        }))
        .unwrap();
        let seed_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&service.handle_raw(&seed_req)).unwrap();
        let seed_receipt = seed_resp.result.unwrap();
        assert_eq!(
            seed_receipt.status,
            ReceiptStatus::Succeeded,
            "seed authoring.replace failed: {seed_receipt:?}"
        );
        let rev_after_seed = service.snapshot().unwrap().catalog.revision;

        // Import a profile declaring both `ads` (colliding -> `ads(1)`) and `ads_extra`
        // (non-colliding), with logical AND/NOT rules referencing both.
        let import_yaml = r#"
proxies:
  - name: P1
    type: ss
    server: 127.0.0.1
    port: 8388
    cipher: aes-128-gcm
    password: secret
rule-providers:
  ads:
    type: inline
    behavior: domain
    payload:
      - example.com
  ads_extra:
    type: inline
    behavior: domain
    payload:
      - example.net
rules:
  - AND,((DOMAIN,пример.рф),(RULE-SET,ads),(RULE-SET,ads_extra),(NETWORK,udp)),REJECT
  - NOT,((RULE-SET,ads,no-resolve)),DIRECT
  - MATCH,P1
"#;
        let import_req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "op-import-logical",
            "method": "authoring.import",
            "params": {
                "source": import_yaml,
                "profileId": "cust-logical",
                "expectedRevision": rev_after_seed,
                "metadata": { "id": "cust-logical", "label": "LogicalImport" }
            }
        }))
        .unwrap();
        let import_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&service.handle_raw(&import_req)).unwrap();
        let import_receipt = import_resp.result.unwrap();
        assert_eq!(
            import_receipt.status,
            ReceiptStatus::Succeeded,
            "authoring.import failed: {import_receipt:?}"
        );

        let snap_req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "op-snap-logical",
            "method": "authoring.snapshot",
            "params": {}
        }))
        .unwrap();
        let snap_resp: ResponseEnvelope<Value> =
            serde_json::from_slice(&service.handle_raw(&snap_req)).unwrap();
        let rules = snap_resp
            .result
            .unwrap()
            .get("collections")
            .and_then(|c| c.get("rules"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let contents: Vec<&str> = rules
            .iter()
            .filter_map(|r| r.get("content").and_then(Value::as_str))
            .collect();
        assert!(
            contents.contains(
                &"((DOMAIN,пример.рф),(RULE-SET,ads(1)),(RULE-SET,ads_extra),(NETWORK,udp))"
            ),
            "AND rule must rewrite exact `ads` to `ads(1)` without panicking on UTF-8 or corrupting `ads_extra`: {contents:?}"
        );
        assert!(
            contents.contains(&"((RULE-SET,ads(1),no-resolve))"),
            "NOT rule must rewrite `ads` with trailing options intact: {contents:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn link_session_slow_drip_header_respects_total_request_deadline() {
        let mgr = LinkSessionManager::new(LinkSessionConfig {
            bind_ip: Some(Ipv4Addr::LOCALHOST),
            ttl: Duration::from_secs(10),
            request_timeout: Duration::from_millis(250),
        });
        let session = mgr.start().unwrap();
        let parsed = url::Url::parse(&session.url).unwrap();
        let host_port = format!("{}:{}", parsed.host_str().unwrap(), parsed.port().unwrap());

        let mut client = TcpStream::connect(&host_port).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let started = std::time::Instant::now();
        // Drip 1 byte every 50 ms — without per-chunk deadline recomputation this would
        // keep resetting the socket timeout and stall past `request_timeout`.
        let payload = b"GET /slow-drip-never-ends-before-deadline HTTP/1.1";
        for &byte in payload {
            if client.write_all(&[byte]).is_err() {
                break;
            }
            if started.elapsed() > Duration::from_millis(450) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let mut resp = String::new();
        let _ = client.read_to_string(&mut resp);
        assert!(
            resp.contains("408"),
            "slow-drip client must hit 408 Request Timeout, got: {resp}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(1200),
            "timeout enforcement took too long: {:?}",
            started.elapsed()
        );
        mgr.close();
    }

    #[test]
    fn profile_put_rejects_late_cancel_during_blocking_validator() {
        let entered = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let entered_v = Arc::clone(&entered);
        let release_v = Arc::clone(&release);

        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-put-commit-barrier"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(InMemoryStore::new());
        let mut opts = ServiceOptions::new("inst-put-barrier", host, compiler, store);
        opts.validate_source = Some(Arc::new(move |_src| {
            {
                let mut e = entered_v.0.lock().unwrap();
                *e = true;
                entered_v.1.notify_all();
            }
            {
                let mut r = release_v.0.lock().unwrap();
                while !*r {
                    r = release_v.1.wait(r).unwrap();
                }
            }
            Ok(())
        }));
        let service = Arc::new(BackendService::open_with_options(opts).unwrap());

        let svc_put = Arc::clone(&service);
        let put_thread = thread::spawn(move || {
            let req = serde_json::to_vec(&json!({
                "apiVersion": 1,
                "operationId": "put-barrier-1",
                "method": "profile.put",
                "params": {
                    "metadata": { "id": "p-put-barrier", "label": "Barrier" },
                    "source": "rules: ['MATCH,DIRECT']\n"
                }
            }))
            .unwrap();
            svc_put.handle_raw(&req)
        });

        {
            let mut e = entered.0.lock().unwrap();
            while !*e {
                e = entered.1.wait(e).unwrap();
            }
        }

        // Once `profile.put` entered irreversible commit / validation, `operation.cancel`
        // must return `false`.
        let cancel_raw = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"cancel-put","method":"operation.cancel","params":{"operationId":"put-barrier-1"}}"#,
        );
        let cancel_resp: ResponseEnvelope<bool> = serde_json::from_slice(&cancel_raw).unwrap();
        assert_eq!(cancel_resp.result, Some(false));

        {
            let mut r = release.0.lock().unwrap();
            *r = true;
            release.1.notify_all();
        }
        let put_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&put_thread.join().unwrap()).unwrap();
        assert_eq!(put_resp.result.unwrap().status, ReceiptStatus::Succeeded);
        assert!(service.profile_source("p-put-barrier").is_ok());
    }

    #[test]
    fn concurrent_same_operation_id_across_runtime_and_app_spaces_is_atomic() {
        struct BlockingRuntimeDelegate {
            inner: crate::runtime_delegate::LocalRuntimeDelegate,
            entered: (Mutex<bool>, std::sync::Condvar),
            release: (Mutex<bool>, std::sync::Condvar),
        }

        impl RuntimeDelegate for BlockingRuntimeDelegate {
            fn snapshot(&self) -> flclashm_api::RuntimeSnapshot {
                self.inner.snapshot()
            }
            fn applied(&self) -> Option<(Arc<flclashm_compiler::RuntimePlan>, Value)> {
                self.inner.applied()
            }
            fn runtime_inputs(&self) -> (Option<Value>, Option<Value>) {
                self.inner.runtime_inputs()
            }
            fn operation(&self, operation_id: &str) -> Option<Receipt> {
                self.inner.operation(operation_id)
            }
            fn cancel(&self, operation_id: &str) -> bool {
                self.inner.cancel(operation_id)
            }
            fn submit_runtime(
                &self,
                operation_id: &str,
                method: &str,
                input: Option<flclashm_compiler::CompileInput>,
                expected_generation: Option<u64>,
            ) -> Result<Receipt, crate::runtime_delegate::RuntimeDelegateError> {
                {
                    let mut e = self.entered.0.lock().unwrap();
                    *e = true;
                    self.entered.1.notify_all();
                }
                {
                    let mut r = self.release.0.lock().unwrap();
                    while !*r {
                        r = self.release.1.wait(r).unwrap();
                    }
                }
                self.inner
                    .submit_runtime(operation_id, method, input, expected_generation)
            }
            fn submit_engine_command(
                &self,
                operation_id: &str,
                command: flclashm_api::EngineCommand,
            ) -> Result<Receipt, crate::runtime_delegate::RuntimeDelegateError> {
                self.inner.submit_engine_command(operation_id, command)
            }
        }

        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-atomic-opid"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(InMemoryStore::new());
        let runtime = Arc::new(BlockingRuntimeDelegate {
            inner: crate::runtime_delegate::LocalRuntimeDelegate::open(
                "inst-atomic-opid",
                Arc::clone(&compiler) as Arc<dyn flclashm_compiler::ProfileCompiler>,
                Arc::clone(&store) as Arc<dyn BackendStore>,
            )
            .unwrap(),
            entered: (Mutex::new(false), std::sync::Condvar::new()),
            release: (Mutex::new(false), std::sync::Condvar::new()),
        });
        let mut opts = ServiceOptions::new("inst-atomic-opid", host, compiler, store);
        opts.runtime = Some(Arc::clone(&runtime) as Arc<dyn RuntimeDelegate>);
        let service = Arc::new(BackendService::open_with_options(opts).unwrap());

        let svc_rt = Arc::clone(&service);
        let rt_thread = thread::spawn(move || {
            svc_rt.handle_raw(
                br#"{"apiVersion":1,"operationId":"shared-op-1","method":"runtime.stop","params":{}}"#,
            )
        });

        {
            let mut e = runtime.entered.0.lock().unwrap();
            while !*e {
                e = runtime.entered.1.wait(e).unwrap();
            }
        }

        // While `runtime.stop` holds the in-flight reservation (with `ServiceState` unlocked),
        // an application command reusing `shared-op-1` must be rejected immediately.
        let app_raw = service.handle_raw(
            br#"{"apiVersion":1,"operationId":"shared-op-1","method":"profile.put","params":{"metadata":{"id":"p-collide","label":"C"},"source":"rules: ['MATCH,DIRECT']\n"}}"#,
        );
        let app_resp: ResponseEnvelope<Value> = serde_json::from_slice(&app_raw).unwrap();
        assert!(
            app_resp
                .error
                .as_ref()
                .is_some_and(|e| e.message.contains("runtime command")),
            "expected cross-namespace rejection, got: {app_resp:?}"
        );

        {
            let mut r = runtime.release.0.lock().unwrap();
            *r = true;
            runtime.release.1.notify_all();
        }
        let rt_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&rt_thread.join().unwrap()).unwrap();
        assert_eq!(rt_resp.result.unwrap().status, ReceiptStatus::Succeeded);
        assert!(service.profile_source("p-collide").is_err());
    }

    #[test]
    fn authoring_import_renames_exact_proxy_and_ruleset_tokens_without_prefix_corruption() {
        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-rename-exact"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let store = Arc::new(InMemoryStore::new());
        let service = BackendService::open_with_options(ServiceOptions::new(
            "inst-rename",
            host,
            compiler,
            store,
        ))
        .unwrap();

        // Pre-seed an existing custom proxy `A` (different server, forcing rename `A -> A (1)`)
        // and rule provider `R` (forcing rename `R -> R (1)`) while leaving `AB` and `RS` untouched.
        let seed = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "seed-auth",
            "method": "authoring.replace",
            "params": {
                "expectedRevision": 1,
                "collections": {
                    "customProxies": [{
                        "id": "cp-existing",
                        "definition": {
                            "name": "A",
                            "type": "socks5",
                            "server": "10.0.0.1",
                            "port": 1080
                        }
                    }],
                    "clashProviders": [{
                        "id": "rp-existing",
                        "label": "R",
                        "behavior": "domain",
                        "format": "yaml",
                        "contentBase64": "cGF5bG9hZDoKICAtIGV4YW1wbGUub3JnCg=="
                    }]
                }
            }
        }))
        .unwrap();
        let seed_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&service.handle_raw(&seed)).unwrap();
        let seed_receipt = seed_resp.result.unwrap();
        assert_eq!(
            seed_receipt.status,
            ReceiptStatus::Succeeded,
            "seed authoring.replace failed: {seed_receipt:?}"
        );
        let rev_after_seed = service.snapshot().unwrap().catalog.revision;

        let yaml_src = concat!(
            "proxies:\n",
            "  - { name: A, type: socks5, server: 127.0.0.1, port: 1080 }\n",
            "  - { name: AB, type: socks5, server: 127.0.0.2, port: 1080 }\n",
            "proxy-groups:\n",
            "  - { name: Main, type: select, proxies: [A, AB] }\n",
            "rule-providers:\n",
            "  R: { type: inline, behavior: domain, payload: [example.com] }\n",
            "  RS: { type: inline, behavior: domain, payload: [example.net] }\n",
            "dns:\n",
            "  enable: true\n",
            "  nameserver:\n",
            "    - https://1.1.1.1/dns-query#A\n",
            "    - https://1.1.1.1/dns-query#A&h3=true\n",
            "    - https://1.1.1.1/dns-query#AB\n",
            "  nameserver-policy:\n",
            "    'rule-set:R,RS': https://8.8.8.8/dns-query#A\n",
            "    'rule-set:RS': https://9.9.9.9/dns-query#AB\n",
            "rules:\n",
            "  - MATCH,Main\n",
        );
        let import_req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "imp-exact",
            "method": "authoring.import",
            "params": {
                "source": yaml_src,
                "profileId": "cust-rename",
                "expectedRevision": rev_after_seed,
                "metadata": { "id": "cust-rename", "label": "CustomRename" }
            }
        }))
        .unwrap();
        let import_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&service.handle_raw(&import_req)).unwrap();
        assert_eq!(
            import_resp.result.as_ref().unwrap().status,
            ReceiptStatus::Succeeded,
            "authoring.import failed: {:?}",
            import_resp.result
        );

        let rec = service.profile_source("cust-rename").unwrap();
        let dns = rec
            .metadata
            .get("overrides")
            .and_then(|o| o.get("dns"))
            .unwrap();
        let nameservers = dns.get("nameserver").and_then(Value::as_array).unwrap();
        assert_eq!(nameservers[0], json!("https://1.1.1.1/dns-query#A(1)"));
        assert_eq!(
            nameservers[1],
            json!("https://1.1.1.1/dns-query#A(1)&h3=true")
        );
        assert_eq!(nameservers[2], json!("https://1.1.1.1/dns-query#AB"));

        let policy = dns
            .get("nameserver-policy")
            .and_then(Value::as_object)
            .unwrap();
        assert_eq!(
            policy.get("rule-set:R(1),RS"),
            Some(&json!("https://8.8.8.8/dns-query#A(1)"))
        );
        assert_eq!(
            policy.get("rule-set:RS"),
            Some(&json!("https://9.9.9.9/dns-query#AB"))
        );
    }

    #[test]
    fn content_disposition_parses_quoted_semicolons_and_escapes() {
        struct HeaderHttp(BTreeMap<String, String>);
        impl crate::http::HttpClient for HeaderHttp {
            fn get(
                &self,
                _request: &crate::http::HttpRequest,
            ) -> Result<crate::http::HttpResponse, crate::http::HttpError> {
                Ok(crate::http::HttpResponse {
                    status: 200,
                    headers: self.0.clone(),
                    body: b"rules: ['MATCH,DIRECT']\n".to_vec(),
                })
            }
        }

        let store = Arc::new(InMemoryStore::new());
        let repo = Arc::new(
            crate::profiles::ProfileRepository::open(store, Arc::new(|_| Ok(()))).unwrap(),
        );
        let mut hdrs = BTreeMap::new();
        hdrs.insert(
            "content-disposition".to_owned(),
            r#"attachment; filename="plan; \"phone\".yaml"; size=123"#.to_owned(),
        );
        let subs = crate::subscriptions::Subscriptions::new(
            Arc::clone(&repo),
            Arc::new(HeaderHttp(hdrs)),
            Arc::new(crate::http::SystemClock),
            "FlClashM",
            None,
        );
        let mut meta = serde_json::Map::new();
        meta.insert("id".to_owned(), json!("cd-1"));
        meta.insert("url".to_owned(), json!("https://example.invalid/sub"));
        let rec = subs.import(meta, false).unwrap();
        assert_eq!(
            rec.metadata.get("label"),
            Some(&json!("plan; \"phone\".yaml"))
        );

        // `filename*` still takes priority over `filename` even when `filename` has a quoted `;`.
        let mut hdrs2 = BTreeMap::new();
        hdrs2.insert(
            "content-disposition".to_owned(),
            r#"attachment; filename="fallback; one.yaml"; filename*=UTF-8''plan%3B%20star.yaml"#
                .to_owned(),
        );
        let subs2 = crate::subscriptions::Subscriptions::new(
            repo,
            Arc::new(HeaderHttp(hdrs2)),
            Arc::new(crate::http::SystemClock),
            "FlClashM",
            None,
        );
        let mut meta2 = serde_json::Map::new();
        meta2.insert("id".to_owned(), json!("cd-2"));
        meta2.insert("url".to_owned(), json!("https://example.invalid/sub2"));
        let rec2 = subs2.import(meta2, false).unwrap();
        assert_eq!(rec2.metadata.get("label"), Some(&json!("plan; star.yaml")));
    }

    #[test]
    fn data_reset_prunes_orphan_sources_and_blocks_post_reset_backup_restore() {
        let dir = std::env::temp_dir().join(format!(
            "flclashm-reset-orphans-{}-{}",
            std::process::id(),
            crate::store::random_hex(6).unwrap()
        ));
        let host = Arc::new(MockPlatformHost::new(&dir));
        let store = Arc::new(FileStore::open(&host.paths().data_dir).unwrap());
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let service = Arc::new(
            BackendService::open_with_options(ServiceOptions::new(
                "inst-reset-clean",
                Arc::clone(&host) as Arc<dyn flclashm_platform::PlatformHost>,
                compiler,
                store,
            ))
            .unwrap(),
        );

        // Create an orphan source file inside `sources/` while catalog is already empty.
        let orphan = host
            .paths()
            .data_dir
            .join("sources")
            .join(format!("{}.yaml", "a".repeat(64)));
        std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
        std::fs::write(&orphan, "rules: ['MATCH,DIRECT']\n").unwrap();
        assert!(orphan.exists());

        let reset_resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&service.handle_raw(
            br#"{"apiVersion":1,"operationId":"rst-orphan","method":"data.reset","params":{}}"#,
        ))
        .unwrap();
        assert_eq!(reset_resp.result.unwrap().status, ReceiptStatus::Succeeded);
        assert!(
            !orphan.exists(),
            "repeated data.reset on empty catalog must prune leftover orphan source files"
        );

        // Verify concurrent `backup.restore` + `data.reset` never leaves provider files
        // on disk after `data.reset` completes.
        struct GatedCommitStore {
            inner: FileStore,
            arm: std::sync::atomic::AtomicBool,
            entered: (Mutex<bool>, std::sync::Condvar),
            release: (Mutex<bool>, std::sync::Condvar),
        }

        impl BackendStore for GatedCommitStore {
            fn load_catalog(&self) -> Result<CatalogDocument, StorageError> {
                self.inner.load_catalog()
            }
            fn save_catalog(&self, doc: &CatalogDocument) -> Result<(), StorageError> {
                self.inner.save_catalog(doc)
            }
            fn save_catalog_cas(
                &self,
                doc: &CatalogDocument,
                expected_base_revision: u64,
            ) -> Result<(), StorageError> {
                self.inner.save_catalog_cas(doc, expected_base_revision)
            }
            fn commit_catalog(
                &self,
                doc: &CatalogDocument,
                expected_base_revision: u64,
                sources: &[(String, String)],
                prune: bool,
            ) -> Result<(), StorageError> {
                if self.arm.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    {
                        let mut e = self.entered.0.lock().unwrap();
                        *e = true;
                        self.entered.1.notify_all();
                    }
                    {
                        let mut r = self.release.0.lock().unwrap();
                        while !*r {
                            r = self.release.1.wait(r).unwrap();
                        }
                    }
                }
                self.inner
                    .commit_catalog(doc, expected_base_revision, sources, prune)
            }
            fn read_source(&self, hash: &str) -> Result<String, StorageError> {
                self.inner.read_source(hash)
            }
            fn write_source(&self, hash: &str, source: &str) -> Result<(), StorageError> {
                self.inner.write_source(hash, source)
            }
            fn prune_sources(
                &self,
                keep_hashes: &std::collections::BTreeSet<String>,
            ) -> Result<(), StorageError> {
                self.inner.prune_sources(keep_hashes)
            }
            fn load_journal(&self) -> Result<crate::store::ApplicationJournal, StorageError> {
                self.inner.load_journal()
            }
            fn save_journal(
                &self,
                doc: &crate::store::ApplicationJournal,
            ) -> Result<(), StorageError> {
                self.inner.save_journal(doc)
            }
            fn load_runtime(&self) -> Result<crate::store::RuntimeDocument, StorageError> {
                self.inner.load_runtime()
            }
            fn save_runtime(
                &self,
                doc: &crate::store::RuntimeDocument,
            ) -> Result<(), StorageError> {
                self.inner.save_runtime(doc)
            }
            fn storage_dir(&self) -> Option<&std::path::Path> {
                self.inner.storage_dir()
            }
        }

        let dir2 = std::env::temp_dir().join(format!(
            "flclashm-reset-race-restore-{}-{}",
            std::process::id(),
            crate::store::random_hex(6).unwrap()
        ));
        let host2 = Arc::new(MockPlatformHost::new(&dir2));
        let gated_store = Arc::new(GatedCommitStore {
            inner: FileStore::open(&host2.paths().data_dir).unwrap(),
            arm: std::sync::atomic::AtomicBool::new(false),
            entered: (Mutex::new(false), std::sync::Condvar::new()),
            release: (Mutex::new(false), std::sync::Condvar::new()),
        });
        let opts2 = ServiceOptions::new(
            "inst-reset-race-restore",
            Arc::clone(&host2) as Arc<dyn flclashm_platform::PlatformHost>,
            Arc::new(DefaultProfileCompiler::default()),
            Arc::clone(&gated_store) as Arc<dyn BackendStore>,
        );
        let svc2 = Arc::new(BackendService::open_with_options(opts2).unwrap());

        // Create a profile + provider cache file, export backup, then remove the provider file.
        let put_req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "b-put",
            "method": "profile.put",
            "params": {
                "metadata": { "id": "p-bkp", "label": "Bkp" },
                "source": "rules: ['MATCH,DIRECT']\n"
            }
        }))
        .unwrap();
        let put_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&svc2.handle_raw(&put_req)).unwrap();
        assert_eq!(put_resp.result.unwrap().status, ReceiptStatus::Succeeded);

        let provider_file = host2
            .paths()
            .profiles_dir
            .join("providers")
            .join("rule")
            .join("cached.yaml");
        std::fs::create_dir_all(provider_file.parent().unwrap()).unwrap();
        std::fs::write(&provider_file, "payload:\n  - example.com\n").unwrap();

        let exp_resp: ResponseEnvelope<Receipt> = serde_json::from_slice(&svc2.handle_raw(
            br#"{"apiVersion":1,"operationId":"b-exp","method":"backup.export","params":{}}"#,
        ))
        .unwrap();
        let token = exp_resp.result.unwrap().blob.unwrap().token;
        std::fs::remove_file(&provider_file).unwrap();

        // Arm commit gate so `backup.restore` pauses right before writing `profiles/providers`
        // while holding `reset_barrier.read()`.
        gated_store
            .arm
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let svc2_restore = Arc::clone(&svc2);
        let token_c = token.clone();
        let restore_thread = thread::spawn(move || {
            let req = serde_json::to_vec(&json!({
                "apiVersion": 1,
                "operationId": "b-restore-race",
                "method": "backup.restore",
                "params": { "token": token_c, "replace": true }
            }))
            .unwrap();
            svc2_restore.handle_raw(&req)
        });

        {
            let mut e = gated_store.entered.0.lock().unwrap();
            while !*e {
                e = gated_store.entered.1.wait(e).unwrap();
            }
        }

        // Start `data.reset` concurrently; it must wait for `backup.restore` to finish writing
        // providers and then wipe `profiles/providers`.
        let svc2_reset = Arc::clone(&svc2);
        let reset_thread = thread::spawn(move || {
            svc2_reset.handle_raw(
                br#"{"apiVersion":1,"operationId":"b-reset-race","method":"data.reset","params":{}}"#,
            )
        });
        thread::sleep(Duration::from_millis(40));

        // Release `backup.restore` so it finishes writing providers and drops `reset_barrier.read()`.
        {
            let mut r = gated_store.release.0.lock().unwrap();
            *r = true;
            gated_store.release.1.notify_all();
        }
        let _ = restore_thread.join().unwrap();
        let reset_race_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&reset_thread.join().unwrap()).unwrap();
        assert_eq!(
            reset_race_resp.result.unwrap().status,
            ReceiptStatus::Succeeded
        );
        assert!(
            !provider_file.exists(),
            "provider file written by racing backup.restore must be removed by data.reset"
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn go_html_escaped_fingerprints_match_for_app_and_engine_commands() {
        // 1. Application receipt pre-persisted by Go with HTML-escaped `<`, `>`, `&`.
        let params = json!({
            "metadata": {
                "id": "p-go-fp",
                "label": "GoUrl",
                "url": "https://example.invalid/sub?a=1&b=2<x>"
            }
        });
        let raw_pair = serde_json::to_vec(&json!(["profile.put", params])).unwrap();
        let go_escaped_fp = crate::store::go_json_sha256_hex(&raw_pair);
        let unescaped_fp = crate::store::sha256_hex(&raw_pair);
        assert_ne!(
            go_escaped_fp, unescaped_fp,
            "URL with `&` and `<` must produce distinct Go-escaped vs raw hashes"
        );

        let store = Arc::new(InMemoryStore::new());
        let mut journal = crate::store::ApplicationJournal::default();
        let mut go_receipt = Receipt::accepted("go-app-1", "profile.put");
        go_receipt.status = ReceiptStatus::Succeeded;
        go_receipt.fingerprint = Some(go_escaped_fp);
        go_receipt.profile_id = Some("p-go-fp".to_owned());
        journal.receipts.push(go_receipt);
        store.save_journal(&journal).unwrap();

        let host = Arc::new(MockPlatformHost::new("/tmp/flclashm-go-fp"));
        let compiler = Arc::new(DefaultProfileCompiler::default());
        let service = BackendService::open_with_options(ServiceOptions::new(
            "inst-go-fp",
            host,
            compiler,
            Arc::clone(&store) as Arc<dyn BackendStore>,
        ))
        .unwrap();

        let replay_req = serde_json::to_vec(&json!({
            "apiVersion": 1,
            "operationId": "go-app-1",
            "method": "profile.put",
            "params": params
        }))
        .unwrap();
        let replay_resp: ResponseEnvelope<Receipt> =
            serde_json::from_slice(&service.handle_raw(&replay_req)).unwrap();
        let replayed = replay_resp.result.expect("Go-escaped receipt must replay");
        assert_eq!(replayed.status, ReceiptStatus::Succeeded);
        assert_eq!(replayed.profile_id.as_deref(), Some("p-go-fp"));

        // 2. Engine command receipt pre-persisted by Go with HTML-escaped `&`, `<`, `>`.
        let cmd = flclashm_api::EngineCommand {
            method: "provider.update".to_owned(),
            params: Some(json!({ "url": "https://example.invalid/p?a=1&b=2<x>" })),
        };
        let go_engine_fp = crate::runtime_delegate::engine_command_fingerprint(&cmd);
        let mut rt_doc = crate::store::RuntimeDocument::default();
        let mut eng_receipt = Receipt::accepted("go-eng-1", "engine.command");
        eng_receipt.status = ReceiptStatus::Succeeded;
        eng_receipt.fingerprint = Some(go_engine_fp);
        rt_doc.receipts.push(eng_receipt);
        store.save_runtime(&rt_doc).unwrap();

        let delegate = crate::runtime_delegate::LocalRuntimeDelegate::open(
            "inst-go-fp",
            Arc::new(DefaultProfileCompiler::default()),
            store,
        )
        .unwrap();
        let eng_replayed = delegate.submit_engine_command("go-eng-1", cmd).unwrap();
        assert_eq!(eng_replayed.status, ReceiptStatus::Succeeded);
    }

    #[test]
    fn rustls_http_client_streams_redirects_enforces_limit_route_and_cancel() {
        use std::sync::atomic::AtomicBool;

        use crate::http::{HttpError, HttpRouteDecision, RustlsHttpClient, StreamingHttpRequest};

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /redirect ") {
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if req.starts_with("GET /final ") {
                    let body = b"hello-streamed-body";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Test: a\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.write_all(body);
                } else {
                    let body = vec![b'z'; 1024];
                    let resp = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                    let chunk = format!("{:x}\r\n", body.len());
                    let _ = stream.write_all(chunk.as_bytes());
                    let _ = stream.write_all(&body);
                    let _ = stream.write_all(b"\r\n0\r\n\r\n");
                }
            }
        });

        // Malformed extra DER certs must be ignored gracefully while keeping valid roots.
        let client = RustlsHttpClient::with_extra_root_certs(vec![vec![0x01, 0x02, 0x03]]);

        // 1. Follow 302 redirect and stream chunks.
        let mut received = Vec::new();
        let meta = client
            .execute_streaming(
                &StreamingHttpRequest {
                    method: "GET".to_owned(),
                    url: format!("http://{addr}/redirect"),
                    headers: BTreeMap::new(),
                    body: Vec::new(),
                    timeout: Duration::from_secs(5),
                    max_redirects: 5,
                    max_response_bytes: 1024,
                    cancel: None,
                },
                |chunk| {
                    received.extend_from_slice(chunk);
                    Ok(())
                },
            )
            .expect("redirected streaming request");
        assert_eq!(meta.status, 200);
        assert_eq!(meta.final_url, format!("http://{addr}/final"));
        assert_eq!(received, b"hello-streamed-body");
        assert_eq!(meta.written_len, received.len() as u64);

        // 2. Chunked overflow must fail with BodyTooLarge.
        let overflow = client.execute_streaming(
            &StreamingHttpRequest {
                method: "GET".to_owned(),
                url: format!("http://{addr}/large"),
                headers: BTreeMap::new(),
                body: Vec::new(),
                timeout: Duration::from_secs(5),
                max_redirects: 5,
                max_response_bytes: 128,
                cancel: None,
            },
            |_chunk| Ok(()),
        );
        assert!(
            matches!(overflow, Err(HttpError::BodyTooLarge)),
            "expected BodyTooLarge, got: {overflow:?}"
        );

        // 3. Pre-cancelled flag must abort immediately with HttpError::Cancelled.
        let cancel_flag = Arc::new(AtomicBool::new(true));
        let cancelled = client.execute_streaming(
            &StreamingHttpRequest {
                method: "GET".to_owned(),
                url: format!("http://{addr}/final"),
                headers: BTreeMap::new(),
                body: Vec::new(),
                timeout: Duration::from_secs(5),
                max_redirects: 5,
                max_response_bytes: 1024,
                cancel: Some(cancel_flag),
            },
            |_chunk| Ok(()),
        );
        assert!(matches!(cancelled, Err(HttpError::Cancelled)));

        // 4. Route resolver returning Unavailable must fail cleanly without dialing direct.
        let blocked = client.with_same_tls_and_route(Some(Arc::new(|| {
            HttpRouteDecision::Unavailable("tunnel down".to_owned())
        })));
        let route_err = blocked.execute_streaming(
            &StreamingHttpRequest {
                method: "GET".to_owned(),
                url: format!("http://{addr}/final"),
                headers: BTreeMap::new(),
                body: Vec::new(),
                timeout: Duration::from_secs(5),
                max_redirects: 5,
                max_response_bytes: 1024,
                cancel: None,
            },
            |_chunk| Ok(()),
        );
        assert!(
            matches!(route_err, Err(HttpError::Transport(ref msg)) if msg.contains("tunnel down")),
            "expected unavailable transport error, got: {route_err:?}"
        );

        drop(server);
    }

    struct RecordingRuntimeDelegate {
        submitted: Mutex<Vec<(String, Option<CompileInput>)>>,
    }

    impl RecordingRuntimeDelegate {
        fn new() -> Self {
            Self {
                submitted: Mutex::new(Vec::new()),
            }
        }
    }

    impl RuntimeDelegate for RecordingRuntimeDelegate {
        fn snapshot(&self) -> RuntimeSnapshot {
            RuntimeSnapshot {
                instance_id: "inst-rec".to_owned(),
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

        fn operation(&self, _operation_id: &str) -> Option<Receipt> {
            None
        }

        fn cancel(&self, _op_id: &str) -> bool {
            false
        }

        fn submit_runtime(
            &self,
            op_id: &str,
            method: &str,
            input: Option<CompileInput>,
            _expected_generation: Option<u64>,
        ) -> Result<Receipt, RuntimeDelegateError> {
            self.submitted
                .lock()
                .unwrap()
                .push((method.to_owned(), input));
            Ok(Receipt::accepted(op_id, method))
        }

        fn submit_engine_command(
            &self,
            op_id: &str,
            _command: EngineCommand,
        ) -> Result<Receipt, RuntimeDelegateError> {
            Ok(Receipt::accepted(op_id, "engine.command"))
        }
    }

    struct FailingJournalSaveStore {
        inner: InMemoryStore,
    }

    impl BackendStore for FailingJournalSaveStore {
        fn load_catalog(&self) -> Result<CatalogDocument, StorageError> {
            self.inner.load_catalog()
        }
        fn save_catalog(&self, doc: &CatalogDocument) -> Result<(), StorageError> {
            self.inner.save_catalog(doc)
        }
        fn save_catalog_cas(
            &self,
            doc: &CatalogDocument,
            expected_revision: u64,
        ) -> Result<(), StorageError> {
            self.inner.save_catalog_cas(doc, expected_revision)
        }
        fn commit_catalog(
            &self,
            doc: &CatalogDocument,
            expected_revision: u64,
            new_sources: &[(String, String)],
            prune_unreferenced: bool,
        ) -> Result<(), StorageError> {
            self.inner
                .commit_catalog(doc, expected_revision, new_sources, prune_unreferenced)
        }
        fn load_runtime(&self) -> Result<RuntimeDocument, StorageError> {
            self.inner.load_runtime()
        }
        fn save_runtime(&self, doc: &RuntimeDocument) -> Result<(), StorageError> {
            self.inner.save_runtime(doc)
        }
        fn load_journal(&self) -> Result<ApplicationJournal, StorageError> {
            self.inner.load_journal()
        }
        fn save_journal(&self, _doc: &ApplicationJournal) -> Result<(), StorageError> {
            Err(StorageError::Backend("journal disk full".to_owned()))
        }
        fn read_source(&self, hash: &str) -> Result<String, StorageError> {
            self.inner.read_source(hash)
        }
        fn write_source(&self, hash: &str, source: &str) -> Result<(), StorageError> {
            self.inner.write_source(hash, source)
        }
        fn prune_sources(
            &self,
            keep: &std::collections::BTreeSet<String>,
        ) -> Result<(), StorageError> {
            self.inner.prune_sources(keep)
        }
    }

    #[test]
    fn open_with_options_persists_legacy_metadata_propagates_save_error_and_resumes_safely() {
        // 1. Failing journal save on initial legacy metadata must fail open_with_options.
        let bad_store = Arc::new(FailingJournalSaveStore {
            inner: InMemoryStore::new(),
        });
        let mut opts = ServiceOptions::new(
            "inst-fail-journal",
            Arc::new(MockPlatformHost::new("/tmp/flclashm-fail-j")),
            Arc::new(DefaultProfileCompiler::default()),
            bad_store,
        );
        opts.legacy_time_zone = "Europe/Moscow".to_owned();
        opts.legacy_utc_offset = 10800;
        opts.legacy_running = true;
        let err = BackendService::open_with_options(opts);
        assert!(
            err.is_err(),
            "save_journal failure during open must be propagated"
        );

        // 2. legacy_running=true with a valid selected profile submits connect with that profile.
        let store_ok = Arc::new(InMemoryStore::new());
        let src = "dns: {enable: false}\nrules: ['MATCH,DIRECT']\n";
        let digest = crate::store::sha256_hex(src.as_bytes());
        store_ok.write_source(&digest, src).unwrap();
        let catalog = CatalogDocument {
            revision: 1,
            migrated: true,
            settings: serde_json::Map::from_iter([(
                "currentProfileId".to_owned(),
                Value::String("p-resume".to_owned()),
            )]),
            profiles: vec![flclashm_api::CatalogProfile {
                revision: 1,
                digest: Some(digest),
                source_missing: false,
                metadata: serde_json::Map::from_iter([
                    ("id".to_owned(), Value::String("p-resume".to_owned())),
                    ("label".to_owned(), Value::String("ResumeMe".to_owned())),
                ]),
            }],
            ..CatalogDocument::default()
        };
        store_ok.save_catalog(&catalog).unwrap();

        let rec = Arc::new(RecordingRuntimeDelegate::new());
        let mut opts_ok = ServiceOptions::new(
            "inst-resume-ok",
            Arc::new(MockPlatformHost::new("/tmp/flclashm-resume-ok")),
            Arc::new(DefaultProfileCompiler::default()),
            Arc::clone(&store_ok) as Arc<dyn BackendStore>,
        );
        opts_ok.runtime = Some(Arc::clone(&rec) as Arc<dyn RuntimeDelegate>);
        opts_ok.legacy_running = true;
        opts_ok.legacy_time_zone = "Europe/Moscow".to_owned();
        opts_ok.legacy_utc_offset = 10800;
        let _svc_ok = BackendService::open_with_options(opts_ok).unwrap();

        let journal = store_ok.load_journal().unwrap();
        assert_eq!(journal.legacy_time_zone, "Europe/Moscow");
        assert_eq!(journal.legacy_utc_offset, 10800);
        assert!(journal.bootstrap_complete);
        let calls = rec.submitted.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "connect");
        assert_eq!(
            calls[0]
                .1
                .as_ref()
                .and_then(|i| i.profile.as_ref())
                .map(|p| p.id.as_str()),
            Some("p-resume")
        );

        // 3. legacy_running=true with a missing selected profile (no URL) must NEVER start default VPN.
        let store_missing = Arc::new(InMemoryStore::new());
        let cat_missing = CatalogDocument {
            migrated: true,
            settings: serde_json::Map::from_iter([(
                "currentProfileId".to_owned(),
                Value::String("p-missing".to_owned()),
            )]),
            profiles: vec![flclashm_api::CatalogProfile {
                revision: 0,
                digest: None,
                source_missing: true,
                metadata: serde_json::Map::from_iter([(
                    "id".to_owned(),
                    Value::String("p-missing".to_owned()),
                )]),
            }],
            ..CatalogDocument::default()
        };
        store_missing.save_catalog(&cat_missing).unwrap();

        let rec_missing = Arc::new(RecordingRuntimeDelegate::new());
        let mut opts_missing = ServiceOptions::new(
            "inst-resume-missing",
            Arc::new(MockPlatformHost::new("/tmp/flclashm-resume-missing")),
            Arc::new(DefaultProfileCompiler::default()),
            Arc::clone(&store_missing) as Arc<dyn BackendStore>,
        );
        opts_missing.runtime = Some(Arc::clone(&rec_missing) as Arc<dyn RuntimeDelegate>);
        opts_missing.legacy_running = true;
        let _svc_missing = BackendService::open_with_options(opts_missing).unwrap();
        assert!(store_missing.load_journal().unwrap().bootstrap_complete);
        assert!(
            rec_missing.submitted.lock().unwrap().is_empty(),
            "missing selected profile must not start VPN with a default profile"
        );
    }

    #[test]
    #[allow(
        deprecated,
        reason = "test exercises X25519 age profiles, which match Go's filippo.io/age X25519 subscription format"
    )]
    fn age_profile_decryption_and_cold_start_recover_and_expected_generation() {
        use age::secrecy::ExposeSecret as _;
        use std::sync::atomic::AtomicBool;

        // 1. Armored age profile decrypts with matching identity; plain YAML passes through; PQ rejected.
        let identity = age::x25519::Identity::generate();
        let secret_str = identity.to_string();
        let plain_yaml = "dns: {enable: false}\nrules: ['MATCH,DIRECT']\n";
        let armored = age::encrypt_and_armor(&identity.to_public(), plain_yaml.as_bytes()).unwrap();
        let decrypted =
            crate::subscriptions::decode_age_profile(&armored, secret_str.expose_secret()).unwrap();
        assert_eq!(decrypted, plain_yaml);
        assert_eq!(
            crate::subscriptions::decode_age_profile(plain_yaml, secret_str.expose_secret())
                .unwrap(),
            plain_yaml
        );
        let wrong_id = age::x25519::Identity::generate();
        assert!(
            crate::subscriptions::decode_age_profile(
                &armored,
                wrong_id.to_string().expose_secret()
            )
            .is_err()
        );
        assert!(crate::subscriptions::verify_age_secret_key("AGE-SECRET-KEY-PQ-1FAKE").is_err());

        // 2. Active stalling HTTP download is interrupted promptly when cancel flag is raised.
        let stall_ln = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let stall_addr = stall_ln.local_addr().unwrap();
        let server_saw_eof = Arc::new(AtomicBool::new(false));
        let eof_clone = Arc::clone(&server_saw_eof);
        let _stall_srv = thread::spawn(move || {
            if let Ok((mut stream, _)) = stall_ln.accept() {
                let mut req_buf = [0u8; 512];
                let _ = stream.read(&mut req_buf);
                // Hold connection open without sending response until client closes.
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let mut sink = [0u8; 64];
                loop {
                    match stream.read(&mut sink) {
                        Ok(0) | Err(_) => {
                            eof_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                            break;
                        }
                        Ok(_) => {}
                    }
                }
            }
        });
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel_flag);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            cancel_trigger.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let start = std::time::Instant::now();
        let client = crate::http::RustlsHttpClient::new();
        let res = client.get_cancellable(
            &crate::http::HttpRequest {
                url: format!("http://{stall_addr}/stall"),
                headers: BTreeMap::new(),
                timeout: Duration::from_secs(10),
                max_body_bytes: 1024,
            },
            Some(cancel_flag),
        );
        assert!(
            matches!(res, Err(crate::http::HttpError::Cancelled)),
            "stalling HTTP request must return Cancelled, got: {res:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "cancellation must interrupt socket promptly, elapsed={:?}",
            start.elapsed()
        );

        // 3. Cold-start with applied plan and desired_running=true submits `recover`.
        struct AppliedRunningDelegate {
            plan: Arc<RuntimePlan>,
            submitted: Mutex<Vec<(String, Option<u64>)>>,
        }
        impl RuntimeDelegate for AppliedRunningDelegate {
            fn snapshot(&self) -> RuntimeSnapshot {
                RuntimeSnapshot {
                    instance_id: "inst-cold".to_owned(),
                    api_version: API_VERSION,
                    seq: 1,
                    nodes: Vec::new(),
                    nodes_generation: 0,
                    generation: 4,
                    applied_generation: 4,
                    desired_running: true,
                    applied_running: true,
                    suspended: false,
                    network_ssid: None,
                    network_transport: None,
                    observed: RuntimeObservation {
                        state: RuntimeState::Unknown,
                        message: None,
                        reason: None,
                    },
                    operation_id: None,
                    started_at: None,
                }
            }
            fn applied(&self) -> Option<(Arc<RuntimePlan>, Value)> {
                Some((Arc::clone(&self.plan), json!({})))
            }
            fn runtime_inputs(&self) -> (Option<Value>, Option<Value>) {
                (None, None)
            }
            fn operation(&self, _id: &str) -> Option<Receipt> {
                None
            }
            fn cancel(&self, _id: &str) -> bool {
                false
            }
            fn submit_runtime(
                &self,
                op_id: &str,
                method: &str,
                _input: Option<CompileInput>,
                expected_generation: Option<u64>,
            ) -> Result<Receipt, RuntimeDelegateError> {
                self.submitted
                    .lock()
                    .unwrap()
                    .push((method.to_owned(), expected_generation));
                Ok(Receipt::accepted(op_id, method))
            }
            fn submit_engine_command(
                &self,
                op_id: &str,
                _command: EngineCommand,
            ) -> Result<Receipt, RuntimeDelegateError> {
                Ok(Receipt::accepted(op_id, "engine.command"))
            }
        }
        let compiled_plan = flclashm_compiler::ProfileCompiler::compile(
            &DefaultProfileCompiler::default(),
            &CompileInput::default(),
            4,
        )
        .unwrap();
        let cold_rt = Arc::new(AppliedRunningDelegate {
            plan: compiled_plan,
            submitted: Mutex::new(Vec::new()),
        });
        let mut cold_opts = ServiceOptions::new(
            "inst-cold",
            Arc::new(MockPlatformHost::new("/tmp/flclashm-cold")),
            Arc::new(DefaultProfileCompiler::default()),
            Arc::new(InMemoryStore::new()),
        );
        cold_opts.runtime = Some(Arc::clone(&cold_rt) as Arc<dyn RuntimeDelegate>);
        cold_opts.defer_boot_resume = true;
        let cold_svc = BackendService::open_with_options(cold_opts).unwrap();
        assert!(
            cold_rt.submitted.lock().unwrap().is_empty(),
            "defer_boot_resume must not submit before start_boot_resume"
        );
        cold_svc.start_boot_resume().unwrap();
        let cold_calls = cold_rt.submitted.lock().unwrap();
        assert_eq!(cold_calls.len(), 1);
        assert_eq!(cold_calls[0].0, "recover");
    }
}
