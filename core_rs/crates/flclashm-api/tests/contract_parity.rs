use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

use flclashm_api::{
    API_VERSION, ApiError, ApiMethod, ApplicationCommandMethod, BackendEvent, BackendEventKind,
    Capabilities, CatalogSnapshot, ErrorCode, IpQualityResponse, LinkSession, PlatformEvent,
    PlatformEventKind, ProfileGetResponse, ProviderInspectResponse, QueryMethod,
    RawRequestEnvelope, Receipt, RequestEnvelope, ResponseEnvelope, RuntimeCommandMethod,
    RuntimeObservation, RuntimeSnapshot, RuntimeState, Snapshot, TransportErrorCode,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContractFile {
    api_version: u32,
    queries: Vec<String>,
    runtime_commands: Vec<String>,
    application_commands: Vec<String>,
    golden_payloads: GoldenPayloads,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoldenPayloads {
    capabilities: Value,
    snapshot: Value,
    receipt: Value,
    profile_get: Value,
    provider_inspect: Value,
    link_session: Value,
    ip_quality: Value,
}

fn load_contract() -> ContractFile {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let contract_path = manifest_dir.join("../../../core/backend/service/api_v1_contract.json");
    let raw = fs::read_to_string(&contract_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", contract_path.display()));
    serde_json::from_str(&raw).expect("valid api_v1_contract.json")
}

#[test]
fn contract_schema_version_and_all_methods_match_exactly() {
    let contract = load_contract();
    assert_eq!(contract.api_version, API_VERSION);

    let rust_queries: Vec<&str> = QueryMethod::ALL.iter().map(|m| m.as_str()).collect();
    assert_eq!(contract.queries.len(), 25);
    assert_eq!(rust_queries, contract.queries);

    let rust_runtime: Vec<&str> = RuntimeCommandMethod::ALL
        .iter()
        .map(|m| m.as_str())
        .collect();
    assert_eq!(contract.runtime_commands.len(), 6);
    assert_eq!(rust_runtime, contract.runtime_commands);

    let rust_app: Vec<&str> = ApplicationCommandMethod::ALL
        .iter()
        .map(|m| m.as_str())
        .collect();
    assert_eq!(contract.application_commands.len(), 32);
    assert_eq!(rust_app, contract.application_commands);

    let mut seen = BTreeSet::new();
    for name in contract
        .queries
        .iter()
        .chain(contract.runtime_commands.iter())
        .chain(contract.application_commands.iter())
    {
        assert!(seen.insert(name.as_str()), "duplicate method {name}");
        let parsed = ApiMethod::from_str(name).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(parsed.as_str(), name);

        let serialized = serde_json::to_string(&parsed).expect("serialize ApiMethod");
        let round_trip: ApiMethod =
            serde_json::from_str(&serialized).expect("deserialize ApiMethod");
        assert_eq!(round_trip, parsed);
    }
    assert_eq!(seen.len(), 25 + 6 + 32);
}

#[test]
fn golden_payloads_round_trip_without_loss() {
    let contract = load_contract();

    let capabilities: Capabilities =
        serde_json::from_value(contract.golden_payloads.capabilities.clone())
            .expect("decode capabilities");
    assert_eq!(
        serde_json::to_value(&capabilities).unwrap(),
        contract.golden_payloads.capabilities
    );
    assert_eq!(capabilities, Capabilities::for_platform("android"));

    let snapshot: Snapshot =
        serde_json::from_value(contract.golden_payloads.snapshot.clone()).expect("decode snapshot");
    assert_eq!(
        serde_json::to_value(&snapshot).unwrap(),
        contract.golden_payloads.snapshot
    );

    let receipt: Receipt =
        serde_json::from_value(contract.golden_payloads.receipt.clone()).expect("decode receipt");
    assert_eq!(
        serde_json::to_value(&receipt).unwrap(),
        contract.golden_payloads.receipt
    );

    let profile: ProfileGetResponse =
        serde_json::from_value(contract.golden_payloads.profile_get.clone())
            .expect("decode profileGet");
    assert_eq!(
        serde_json::to_value(&profile).unwrap(),
        contract.golden_payloads.profile_get
    );

    let provider: ProviderInspectResponse =
        serde_json::from_value(contract.golden_payloads.provider_inspect.clone())
            .expect("decode providerInspect");
    assert_eq!(
        serde_json::to_value(&provider).unwrap(),
        contract.golden_payloads.provider_inspect
    );

    let link_session: LinkSession =
        serde_json::from_value(contract.golden_payloads.link_session.clone())
            .expect("decode linkSession");
    assert_eq!(
        serde_json::to_value(&link_session).unwrap(),
        contract.golden_payloads.link_session
    );

    let ip_quality: IpQualityResponse =
        serde_json::from_value(contract.golden_payloads.ip_quality.clone())
            .expect("decode ipQuality");
    assert_eq!(
        serde_json::to_value(&ip_quality).unwrap(),
        contract.golden_payloads.ip_quality
    );
}

#[test]
fn envelopes_errors_and_events_round_trip() {
    let request = RequestEnvelope {
        api_version: API_VERSION,
        operation_id: "op-42".to_owned(),
        method: ApiMethod::RuntimeCommand(RuntimeCommandMethod::Start),
        params: Some(json!({})),
    };
    let encoded_req = serde_json::to_string(&request).expect("encode request");
    let decoded_req: RequestEnvelope = serde_json::from_str(&encoded_req).expect("decode request");
    assert_eq!(decoded_req, request);

    let err_response: ResponseEnvelope<Value> = ResponseEnvelope::err(
        "op-42",
        ApiError::rejected(ErrorCode::Superseded, "operation superseded"),
    );
    let encoded_resp = serde_json::to_string(&err_response).expect("encode response");
    let decoded_resp: ResponseEnvelope<Value> =
        serde_json::from_str(&encoded_resp).expect("decode response");
    assert_eq!(decoded_resp, err_response);

    for code in TransportErrorCode::ALL {
        let val = serde_json::to_value(code).unwrap();
        assert_eq!(val, Value::String(code.as_str().to_owned()));
        let back: TransportErrorCode = serde_json::from_value(val).unwrap();
        assert_eq!(back, code);
    }

    for code in ErrorCode::ALL {
        let val = serde_json::to_value(code).unwrap();
        assert_eq!(val, Value::String(code.as_str().to_owned()));
        let back: ErrorCode = serde_json::from_value(val).unwrap();
        assert_eq!(back, code);
    }

    for kind in PlatformEventKind::ALL {
        let event = PlatformEvent {
            seq: 7,
            kind,
            dns: vec!["1.1.1.1".to_owned()],
            scope: Some("wifi:home".to_owned()),
            ssid: Some("Home".to_owned()),
            transport: Some("wifi".to_owned()),
            network_handle: Some(100),
            available: true,
            validated: true,
            screen_on: true,
            dozing: false,
        };
        let encoded = serde_json::to_string(&event).unwrap();
        let decoded: PlatformEvent = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, event);
        assert_eq!(decoded.kind.as_str(), kind.as_str());
    }

    let backend_event = BackendEvent {
        api_version: API_VERSION,
        seq: 10,
        runtime: RuntimeSnapshot {
            instance_id: "inst-1".to_owned(),
            api_version: API_VERSION,
            seq: 10,
            nodes: Vec::new(),
            nodes_generation: 0,
            generation: 3,
            applied_generation: 3,
            desired_running: true,
            applied_running: true,
            suspended: false,
            network_ssid: None,
            network_transport: None,
            observed: RuntimeObservation {
                state: RuntimeState::Running,
                message: None,
                reason: None,
            },
            operation_id: Some("op-42".to_owned()),
            started_at: Some(1_765_300_000),
        },
        catalog_revision: 5,
        resync_required: true,
    };
    assert_eq!(backend_event.kind(), BackendEventKind::ResyncRequired);
    let encoded_event = serde_json::to_string(&backend_event).unwrap();
    let decoded_event: BackendEvent = serde_json::from_str(&encoded_event).unwrap();
    assert_eq!(decoded_event, backend_event);
}

#[test]
fn go_null_collections_zero_omitempty_and_partial_raw_requests_decode_cleanly() {
    let catalog: CatalogSnapshot = serde_json::from_value(json!({
        "revision": 2,
        "settings": null,
        "profiles": null
    }))
    .expect("null Go maps/slices should decode to empty defaults");
    assert_eq!(catalog.revision, 2);
    assert!(catalog.settings.is_empty());
    assert!(catalog.profiles.is_empty());

    let event: PlatformEvent = serde_json::from_value(json!({
        "seq": 1,
        "kind": "network",
        "dns": null,
        "networkHandle": 0,
        "available": true,
        "validated": false,
        "screenOn": true,
        "dozing": false
    }))
    .expect("null dns array should decode to empty vec");
    assert!(event.dns.is_empty());
    let serialized_event = serde_json::to_value(&event).unwrap();
    assert!(serialized_event.get("networkHandle").is_none());

    let raw_missing_version: RawRequestEnvelope =
        serde_json::from_str(r#"{"operationId":"op-1","method":"snapshot"}"#)
            .expect("missing apiVersion should decode with zero default");
    assert_eq!(raw_missing_version.api_version, 0);
    assert_eq!(raw_missing_version.operation_id, "op-1");

    let raw_missing_op: RawRequestEnvelope =
        serde_json::from_str(r#"{"apiVersion":1,"method":"snapshot"}"#)
            .expect("missing operationId should decode with empty default");
    assert_eq!(raw_missing_op.api_version, 1);
    assert!(raw_missing_op.operation_id.is_empty());
}
