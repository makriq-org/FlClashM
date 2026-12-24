use flclashm_compiler::{DefaultProfileCompiler, SecurityPolicy};
use flclashm_golden::{CoordinatorFixtureKind, GoldenSuite};

#[test]
fn golden_suite_schema_integrity_and_coverage() {
    let suite = GoldenSuite::from_workspace().expect("discover and validate spec/golden/");
    assert_eq!(suite.api_v1.catalog.queries.len(), 25);
    assert_eq!(suite.api_v1.catalog.runtime_commands.len(), 6);
    assert_eq!(suite.api_v1.catalog.application_commands.len(), 32);
    assert!(suite.compile.len() >= 10);
    assert!(suite.service.len() >= 7);
    assert!(suite.coordinator.len() >= 6);
    let rollback = suite
        .coordinator
        .iter()
        .find(|f| f.kind == CoordinatorFixtureKind::RollbackMatrix)
        .expect("rollback_matrix fixture");
    assert!(rollback.initial_input.is_some());
    assert!(rollback.failing_input.is_some());
    assert!(rollback.expect_after_failure.is_some());
    assert!(rollback.expect_after_reopen_recover.is_some());
}

#[test]
fn golden_api_v1_catalog_payloads_and_dispatcher_parity() {
    let suite = GoldenSuite::from_workspace().expect("load golden suite");
    suite
        .verify_api_v1_catalog()
        .expect("API v1 catalog parity");
    suite
        .verify_api_v1_payloads()
        .expect("API v1 payloads round-trip parity");
    suite
        .verify_api_v1_dispatcher()
        .expect("API v1 dispatcher parity");
}

#[test]
fn golden_service_storage_v1_hydration_parity() {
    let suite = GoldenSuite::from_workspace().expect("load golden suite");
    suite
        .verify_storage_v1_hydration()
        .expect("StorageVersion=1 reopen and interrupted receipts parity");
}

#[test]
fn golden_compiler_wave1_security_policy_and_plan_sealing_parity() {
    let suite = GoldenSuite::from_workspace().expect("load golden suite");
    suite
        .verify_compiler_wave1_invariants()
        .expect("Wave 1 compiler security policy and plan sealing parity");
}

#[tokio::test]
async fn golden_coordinator_wave1_lifecycle_and_conflict_parity() {
    let suite = GoldenSuite::from_workspace().expect("load golden suite");
    suite
        .verify_coordinator_wave1_lifecycle()
        .await
        .expect("Wave 1 coordinator lifecycle and operationId conflict parity");
}

#[test]
#[ignore = "Wave 2: flclashm-compiler full parity (YAML, chains, JS, 6 transports)"]
fn wave2_compile_full_parity() {
    let suite = GoldenSuite::from_workspace().expect("load golden suite");
    let compiler = DefaultProfileCompiler::new(SecurityPolicy);
    let passed = suite
        .run_compile_parity_suite(&compiler)
        .expect("full compile golden suite parity");
    assert!(passed >= 25);
}

#[test]
#[ignore = "Wave 2: flclashm-service full parity (CRUD, authoring, backup, ipQuality, notices)"]
fn wave2_service_full_parity() {
    let suite = GoldenSuite::from_workspace().expect("load golden suite");
    assert!(suite.service.len() >= 7);
    // Wave 2 agent: drive all scenarios in `suite.service` against the full
    // `flclashm-service` implementation and remove `#[ignore]`.
    unimplemented!("Wire full Wave 2 flclashm-service scenario runner");
}

#[tokio::test]
#[ignore = "Wave 2: flclashm-coordinator full parity (rollback, node-demand, platform-policy)"]
async fn wave2_coordinator_full_parity() {
    let suite = GoldenSuite::from_workspace().expect("load golden suite");
    assert!(suite.coordinator.len() >= 6);
    // Wave 2 agent: drive rollback_matrix, node_demand vectors, and
    // platform_events scenarios against the full `flclashm-coordinator`
    // implementation and remove `#[ignore]`.
    unimplemented!("Wire full Wave 2 flclashm-coordinator scenario runner");
}
