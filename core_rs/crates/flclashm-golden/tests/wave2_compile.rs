use flclashm_compiler::{
    CompileCapabilities, CompileInput, DefaultProfileCompiler, ProfileCompiler, RuntimePlan,
    SecurityPolicy,
};
use flclashm_golden::{GoldenSuite, verify_compiled_plan};

#[test]
fn wave2_compile_parity_suite() {
    let suite = GoldenSuite::from_workspace().expect("load workspace golden suite");
    let mut service_key = [0u8; 32];
    for (idx, byte) in service_key.iter_mut().enumerate() {
        *byte = (idx as u8) + 1;
    }
    let compiler = DefaultProfileCompiler::new(SecurityPolicy)
        .with_home_dir("/home/test")
        .with_profiles_dir("/home/test/profiles")
        .with_installed_packages(["com.bank.app", "com.browser"])
        .with_service_key(service_key);

    let passed = suite
        .run_compile_parity_suite(&compiler)
        .expect("100% golden compile parity suite must pass");
    assert!(
        passed >= 35,
        "expected full golden compile parity suite (>= 35 cases), passed {passed}"
    );
}

#[test]
fn wave2_compile_parity_with_per_case_capabilities() {
    let suite = GoldenSuite::from_workspace().expect("load workspace golden suite");
    let mut total = 0usize;

    for file in &suite.compile {
        for tc in &file.cases {
            let case_id = format!("{}/{}", file.id, tc.name);
            let mut compiler = DefaultProfileCompiler::new(SecurityPolicy)
                .with_home_dir(tc.capabilities.home_dir.clone())
                .with_profiles_dir(tc.capabilities.profiles_dir.clone())
                .with_port_offset(tc.capabilities.port_offset);
            if !tc.capabilities.installed_packages.is_empty() {
                compiler =
                    compiler.with_installed_packages(tc.capabilities.installed_packages.clone());
            }
            if !tc.capabilities.service_key_hex.is_empty() {
                let decoded = hex::decode(&tc.capabilities.service_key_hex)
                    .expect("valid fixture serviceKeyHex");
                let key: [u8; 32] = decoded
                    .try_into()
                    .expect("fixture serviceKeyHex must be 32 bytes");
                compiler = compiler.with_service_key(key);
            }

            let profile = tc.input.profile.as_ref().map(|spec| {
                suite
                    .resolve_profile(spec)
                    .expect("resolve profile fixture")
            });
            let input = CompileInput {
                version: tc.input.version,
                catalog_revision: tc.input.catalog_revision,
                profile,
                profiles: tc.input.profiles.clone(),
                settings: tc.input.settings.clone(),
                authoring: tc.input.authoring.clone(),
                capabilities: CompileCapabilities {
                    platform: tc.capabilities.platform.clone(),
                    self_packages: tc.capabilities.self_packages.clone(),
                },
            };

            let result = compiler.compile(&input, tc.generation);
            if let Some(expected_err) = &tc.expect.error {
                let err = result.expect_err(&format!("{case_id}: expected error"));
                assert_eq!(
                    err.error_code(),
                    expected_err.error_code,
                    "{case_id}: unexpected error code ({err})"
                );
                if !expected_err.message_contains.is_empty() {
                    assert!(
                        err.to_string().contains(&expected_err.message_contains),
                        "{case_id}: error `{err}` missing `{}`",
                        expected_err.message_contains
                    );
                }
            } else if let Some(ok) = &tc.expect.ok {
                let plan = result.unwrap_or_else(|err| panic!("{case_id}: compile failed: {err}"));
                let restored = RuntimePlan::restore(plan.to_plan_data())
                    .unwrap_or_else(|err| panic!("{case_id}: restore failed: {err}"));
                assert_eq!(
                    restored.digest(),
                    plan.digest(),
                    "{case_id}: restore digest"
                );
                assert_eq!(
                    restored.generation(),
                    plan.generation(),
                    "{case_id}: restore generation"
                );
                let plan_again = compiler
                    .compile(&input, tc.generation)
                    .unwrap_or_else(|err| panic!("{case_id}: second compile failed: {err}"));
                assert_eq!(
                    plan_again.digest(),
                    plan.digest(),
                    "{case_id}: non-deterministic digest"
                );
                verify_compiled_plan(&case_id, &plan, ok)
                    .unwrap_or_else(|err| panic!("{case_id}: verification failed: {err}"));
            }
            total += 1;
        }
    }

    assert!(total >= 35, "expected >= 35 compile cases, ran {total}");
}
