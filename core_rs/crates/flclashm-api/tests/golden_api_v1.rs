use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

use flclashm_api::{
    API_VERSION, ApiMethod, ApplicationCommandMethod, BUILTIN_TRANSPORTS, BackendEvent,
    BackendEventKind, Capabilities, EngineCommand, ErrorCode, IpQualityResponse, LinkSession,
    MAX_OPERATION_ID_BYTES, MAX_REQUEST_BYTES, PLAN_VERSION, PlatformEvent, PlatformEventKind,
    Presentation, ProfileGetResponse, ProviderInspectResponse, QueryMethod, Receipt, ReceiptStatus,
    RuntimeCommandMethod, STORAGE_VERSION, Snapshot, TransportErrorCode,
};
use serde_json::Value;

fn golden_api_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../spec/golden/api_v1")
}

#[test]
fn golden_methods_catalog_matches_flclashm_api_exactly() {
    let raw = fs::read_to_string(golden_api_dir().join("methods_catalog.json"))
        .expect("read spec/golden/api_v1/methods_catalog.json");
    let doc: Value = serde_json::from_str(&raw).expect("valid JSON");

    assert_eq!(doc["schemaVersion"], 1);
    assert_eq!(doc["apiVersion"], API_VERSION);
    assert_eq!(doc["storageVersion"], STORAGE_VERSION);
    assert_eq!(doc["planVersion"], PLAN_VERSION);
    assert_eq!(doc["maxRequestBytes"], MAX_REQUEST_BYTES);
    assert_eq!(doc["maxOperationIdBytes"], MAX_OPERATION_ID_BYTES);

    let transports: Vec<&str> = doc["builtinTransports"]
        .as_array()
        .expect("builtinTransports array")
        .iter()
        .map(|v| v.as_str().expect("string"))
        .collect();
    assert_eq!(transports, BUILTIN_TRANSPORTS);

    let queries: Vec<&str> = doc["queries"]
        .as_array()
        .expect("queries array")
        .iter()
        .map(|v| v.as_str().expect("string"))
        .collect();
    assert_eq!(
        queries,
        QueryMethod::ALL
            .iter()
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
    );

    let runtime: Vec<&str> = doc["runtimeCommands"]
        .as_array()
        .expect("runtimeCommands array")
        .iter()
        .map(|v| v.as_str().expect("string"))
        .collect();
    assert_eq!(
        runtime,
        RuntimeCommandMethod::ALL
            .iter()
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
    );

    let app: Vec<&str> = doc["applicationCommands"]
        .as_array()
        .expect("applicationCommands array")
        .iter()
        .map(|v| v.as_str().expect("string"))
        .collect();
    assert_eq!(
        app,
        ApplicationCommandMethod::ALL
            .iter()
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
    );

    let mut all = BTreeSet::new();
    for method in queries.into_iter().chain(runtime).chain(app) {
        assert!(all.insert(method), "duplicate method {method}");
        assert_eq!(ApiMethod::from_str(method).unwrap().as_str(), method);
    }
    assert_eq!(all.len(), 63);

    let transport_errs: Vec<&str> = doc["transportErrorCodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        transport_errs,
        TransportErrorCode::ALL
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>()
    );

    let err_codes: Vec<&str> = doc["errorCodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        err_codes,
        ErrorCode::ALL
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>()
    );

    let receipt_statuses: Vec<&str> = doc["receiptStatuses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        receipt_statuses,
        ReceiptStatus::ALL
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
    );

    let platform_kinds: Vec<&str> = doc["platformEventKinds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        platform_kinds,
        PlatformEventKind::ALL
            .iter()
            .map(|k| k.as_str())
            .collect::<Vec<_>>()
    );

    let backend_event_kinds: Vec<&str> = doc["backendEventKinds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        backend_event_kinds,
        BackendEventKind::ALL
            .iter()
            .map(|k| k.as_str())
            .collect::<Vec<_>>()
    );
}

#[test]
fn golden_payloads_round_trip_through_flclashm_api_types() {
    let raw = fs::read_to_string(golden_api_dir().join("payloads_roundtrip.json"))
        .expect("read spec/golden/api_v1/payloads_roundtrip.json");
    let doc: Value = serde_json::from_str(&raw).expect("valid JSON");

    fn check<T: serde::de::DeserializeOwned + serde::Serialize>(val: &Value) -> T {
        let decoded: T = serde_json::from_value(val.clone()).expect("decode");
        assert_eq!(serde_json::to_value(&decoded).expect("encode"), *val);
        decoded
    }

    let caps: Capabilities = check(&doc["capabilities"]);
    assert_eq!(caps, Capabilities::for_platform("android"));
    let _snap: Snapshot = check(&doc["snapshot"]);
    let _pres: Presentation = check(&doc["presentation"]);
    let _prof: ProfileGetResponse = check(&doc["profileGet"]);
    let _link: LinkSession = check(&doc["linkSession"]);
    let _ipq: IpQualityResponse = check(&doc["ipQuality"]);
    let _cmd: EngineCommand = check(&doc["engineCommand"]);

    for (_, receipt_val) in doc["receipts"].as_object().expect("receipts map") {
        let _r: Receipt = check(receipt_val);
    }
    let state_changed: BackendEvent = check(&doc["backendEvents"]["stateChanged"]);
    assert_eq!(state_changed.kind(), BackendEventKind::StateChanged);
    let resync: BackendEvent = check(&doc["backendEvents"]["resyncRequired"]);
    assert_eq!(resync.kind(), BackendEventKind::ResyncRequired);

    for event_val in doc["platformEvents"].as_array().expect("platformEvents") {
        let _ev: PlatformEvent = check(event_val);
    }
    for prov_val in doc["providerInspect"].as_array().expect("providerInspect") {
        let _p: ProviderInspectResponse = check(prov_val);
    }
}
