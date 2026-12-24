use std::collections::BTreeMap;
use std::time::Duration;

use flclashm_api::ErrorCode;
use flclashm_compiler::{
    CompileCapabilities, CompileInput, DefaultProfileCompiler, ProfileCompiler, RawProfile,
    SecurityPolicy,
};
use serde_json::{Map, Value, json};

fn android_caps() -> CompileCapabilities {
    CompileCapabilities {
        platform: "android".to_owned(),
        self_packages: vec!["com.makriq.flclash".to_owned()],
    }
}

fn compile_yaml(text: &str) -> Result<Value, ErrorCode> {
    let input = CompileInput {
        version: 1,
        profile: Some(RawProfile {
            id: "test-profile".to_owned(),
            text: text.to_owned(),
            ..RawProfile::default()
        }),
        capabilities: android_caps(),
        ..CompileInput::default()
    };
    let compiler = DefaultProfileCompiler::new(SecurityPolicy)
        .with_home_dir("/home/test")
        .with_profiles_dir("/home/test/profiles")
        .with_service_key([7u8; 32]);
    compiler
        .compile(&input, 1)
        .map(|plan| serde_json::from_str(plan.payload_json()).unwrap())
        .map_err(|err| err.error_code())
}

#[test]
fn yaml_rejects_multi_document_non_map_root_and_unsupported_tags() {
    assert_eq!(
        compile_yaml("rules: []\n---\nrules: []\n"),
        Err(ErrorCode::ProfileInvalid)
    );
    assert_eq!(compile_yaml("- a\n- b\n"), Err(ErrorCode::ProfileInvalid));
    assert_eq!(
        compile_yaml("a: !custom value\n"),
        Err(ErrorCode::ProfileInvalid)
    );
    assert_eq!(
        compile_yaml("a: !!int notanumber\n"),
        Err(ErrorCode::ProfileInvalid)
    );
}

#[test]
fn yaml_handles_explicit_tags_and_short_id_lists() {
    let payload = compile_yaml(
        "s: !!str 123\nb: !!bool true\ni: !!int 0x10\nproxies:\n  - name: V\n    type: vless\n    server: example.com\n    port: 443\n    reality-opts:\n      short-id: [0123, 00, abcd]\nrules: ['MATCH,DIRECT']\n",
    )
    .expect("valid YAML");
    assert_eq!(payload["config"]["s"], json!("123"));
    assert_eq!(payload["config"]["b"], json!(true));
    assert_eq!(payload["config"]["i"], json!(16));
    assert_eq!(
        payload["config"]["proxies"][0]["reality-opts"]["short-id"],
        json!(["0123", "00", "abcd"])
    );
}

#[test]
fn custom_profile_assembles_proxies_dialers_groups_providers_and_detects_cycles() {
    let mut sub_meta = Map::new();
    sub_meta.insert("label".to_owned(), json!("SubOne"));
    let mut profiles = BTreeMap::new();
    profiles.insert(
        "sub-1".to_owned(),
        RawProfile {
            id: "sub-1".to_owned(),
            text: "proxies:\n  - {name: SubNode, type: socks5, server: s.test, port: 1080}\n"
                .to_owned(),
            metadata: sub_meta,
            ..RawProfile::default()
        },
    );

    let mut custom_meta = Map::new();
    custom_meta.insert("type".to_owned(), json!("custom"));

    let authoring = json!({
        "customProxies": [
            { "id": 1, "definition": { "name": "Entry", "type": "socks5", "server": "e.test", "port": 1080 } },
            { "id": 2, "definition": { "name": "Exit", "type": "socks5", "server": "x.test", "port": 1080 } },
            { "id": 3, "definition": { "name": "Unused", "type": "socks5", "server": "u.test", "port": 1080 } }
        ],
        "proxyDialers": [
            { "profileId": "custom-1", "proxyId": 2, "target": "Entry" }
        ],
        "proxyGroups": [
            { "id": 10, "profileId": "custom-1", "name": "Main", "type": "select", "proxies": ["Exit"], "use": ["SubOne"] }
        ],
        "rules": [
            { "id": 20, "profileId": "custom-1", "ruleAction": "MATCH", "ruleTarget": "Main" }
        ]
    });

    let input = CompileInput {
        version: 1,
        profile: Some(RawProfile {
            id: "custom-1".to_owned(),
            metadata: custom_meta.clone(),
            ..RawProfile::default()
        }),
        profiles: profiles.clone(),
        authoring: Some(authoring),
        capabilities: android_caps(),
        ..CompileInput::default()
    };

    let compiler = DefaultProfileCompiler::new(SecurityPolicy)
        .with_home_dir("/home/test")
        .with_profiles_dir("/home/test/profiles");
    let plan = compiler.compile(&input, 1).expect("custom compile");
    let payload: Value = serde_json::from_str(plan.payload_json()).unwrap();
    let proxies = payload["config"]["proxies"].as_array().unwrap();
    assert_eq!(
        proxies.len(),
        2,
        "Unused proxy must be pruned, Entry kept as dialer dep"
    );
    assert_eq!(proxies[1]["dialer-proxy"], json!("Entry"));
    assert_eq!(
        payload["config"]["proxy-providers"]["SubOne"]["type"],
        json!("inline")
    );
    assert_eq!(payload["config"]["rules"], json!(["MATCH,Main"]));

    // Cyclic dialer chain must be rejected.
    let cyclic_input = CompileInput {
        version: 1,
        profile: Some(RawProfile {
            id: "custom-1".to_owned(),
            metadata: custom_meta,
            ..RawProfile::default()
        }),
        profiles,
        authoring: Some(json!({
            "customProxies": [
                { "id": 1, "definition": { "name": "A", "type": "socks5", "server": "a.test", "port": 1080 } },
                { "id": 2, "definition": { "name": "B", "type": "socks5", "server": "b.test", "port": 1080 } }
            ],
            "proxyDialers": [
                { "profileId": "custom-1", "proxyId": 1, "target": "B" },
                { "profileId": "custom-1", "proxyId": 2, "target": "A" }
            ],
            "proxyGroups": [
                { "id": 10, "profileId": "custom-1", "name": "Main", "type": "select", "proxies": ["A"] }
            ],
            "rules": [
                { "id": 20, "profileId": "custom-1", "ruleAction": "MATCH", "ruleTarget": "Main" }
            ]
        })),
        capabilities: android_caps(),
        ..CompileInput::default()
    };
    let err = compiler
        .compile(&cyclic_input, 2)
        .expect_err("cyclic custom dialer must fail");
    assert_eq!(err.error_code(), ErrorCode::ProfileInvalid);
    assert!(err.to_string().contains("cyclic"));
}

#[test]
fn per_key_overrides_apply_dns_ntp_sniffer_and_android_disables_ntp_write_to_system() {
    let mut settings = Map::new();
    settings.insert(
        "patchClashConfig".to_owned(),
        json!({
            "ntp-override-keys": ["enable", "server", "write-to-system"],
            "ntp": { "enable": true, "server": "pool.ntp.org", "write-to-system": true },
            "sniffer-override-keys": ["enable", "sniff.TLS"],
            "sniffer": { "enable": true, "sniff": { "tls": { "ports": [443, 8443] } } }
        }),
    );

    let input = CompileInput {
        version: 1,
        profile: Some(RawProfile {
            id: "p-ovr".to_owned(),
            text: "rules: ['MATCH,DIRECT']\n".to_owned(),
            ..RawProfile::default()
        }),
        settings,
        capabilities: android_caps(),
        ..CompileInput::default()
    };

    let compiler = DefaultProfileCompiler::new(SecurityPolicy);
    let plan = compiler.compile(&input, 1).expect("compile succeeds");
    let payload: Value = serde_json::from_str(plan.payload_json()).unwrap();
    assert_eq!(payload["config"]["ntp"]["enable"], json!(true));
    assert_eq!(payload["config"]["ntp"]["server"], json!("pool.ntp.org"));
    assert_eq!(
        payload["config"]["ntp"]["write-to-system"],
        json!(false),
        "Android must force ntp.write-to-system=false"
    );
    assert_eq!(
        payload["config"]["sniffer"]["sniff"]["TLS"]["ports"],
        json!(["443", "8443"])
    );
}

#[test]
fn android_package_wildcard_and_negation_resolve_against_installed_inventory() {
    let input = CompileInput {
        version: 1,
        profile: Some(RawProfile {
            id: "p-pkg".to_owned(),
            text: "tun:\n  include-package:\n    - 'com.bank.*'\n    - '!com.bank.debug'\nrules: ['MATCH,DIRECT']\n".to_owned(),
            ..RawProfile::default()
        }),
        capabilities: android_caps(),
        ..CompileInput::default()
    };

    let compiler = DefaultProfileCompiler::new(SecurityPolicy).with_installed_packages([
        "com.bank.pay",
        "com.bank.debug",
        "com.browser",
    ]);
    let plan = compiler.compile(&input, 1).expect("compile succeeds");
    let payload: Value = serde_json::from_str(plan.payload_json()).unwrap();
    assert_eq!(
        payload["config"]["tun"]["include-package"],
        json!(["com.bank.pay"])
    );
    assert_eq!(
        payload["coreState"]["vpn-props"]["accessControl"]["acceptList"],
        json!(["com.bank.pay"])
    );

    // Missing inventory for wildcard selector must fail.
    let no_inv = DefaultProfileCompiler::new(SecurityPolicy);
    let err = no_inv
        .compile(&input, 1)
        .expect_err("missing inventory must fail");
    assert_eq!(err.error_code(), ErrorCode::ProfileInvalid);
}

#[test]
fn js_sandbox_handles_null_return_rejects_promise_rejection_and_non_objects() {
    let run = |script: &str| {
        let mut settings = Map::new();
        settings.insert(
            "scriptProps".to_owned(),
            json!({
                "currentId": "s1",
                "scripts": [{ "id": "s1", "content": script }]
            }),
        );
        let input = CompileInput {
            version: 1,
            profile: Some(RawProfile {
                id: "p-js".to_owned(),
                text: "rules: ['MATCH,DIRECT']\n".to_owned(),
                ..RawProfile::default()
            }),
            settings,
            capabilities: android_caps(),
            ..CompileInput::default()
        };
        DefaultProfileCompiler::new(SecurityPolicy)
            .with_js_timeout(Duration::from_secs(2))
            .compile(&input, 1)
    };

    // Returning undefined/null keeps original config.
    let plan = run("function main(config) { return null; }").expect("null keeps config");
    let payload: Value = serde_json::from_str(plan.payload_json()).unwrap();
    assert_eq!(payload["config"]["rules"], json!(["MATCH,DIRECT"]));

    // Rejected promise fails with profile_invalid.
    let err = run("async function main(config) { throw new Error('boom'); }")
        .expect_err("rejected promise must fail");
    assert_eq!(err.error_code(), ErrorCode::ProfileInvalid);
    assert!(err.to_string().contains("boom"));

    // Primitive return fails with profile_invalid.
    let err = run("function main(config) { return 42; }").expect_err("non-object must fail");
    assert_eq!(err.error_code(), ErrorCode::ProfileInvalid);
    assert!(err.to_string().contains("object"));
}

#[test]
fn external_transports_validate_advanced_contracts_and_forbidden_fields() {
    // ByeDPI default builtin strategies & site presets work end-to-end.
    let byedpi_default =
        compile_yaml("proxies:\n  - {name: ByeDef, type: byedpi}\nrules: ['MATCH,ByeDef']\n")
            .expect("default byedpi must compile");
    let nodes = byedpi_default["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 1);
    let node_id = nodes[0]["nodeId"].as_str().unwrap();
    let cfg = nodes[0]["files"][format!("built-in-proxies/byedpi/{node_id}/config.json")]
        .as_str()
        .unwrap();
    assert!(cfg.contains("\"mode\":\"auto\""));
    assert!(cfg.contains("https://9.9.9.9/dns-query"));

    // ByeDPI forbids listener/process flags in manual strategy.
    assert_eq!(
        compile_yaml("proxies:\n  - {name: B, type: byedpi, strategy: '-i 0.0.0.0 -d1'}\n"),
        Err(ErrorCode::ProfileInvalid)
    );

    // OlcRTC SEI ack-timeout duration conversion.
    let olc_sei = compile_yaml(
        "proxies:\n  - {name: Sei, type: olcrtc, provider: jitsi, room: 'https://meet.test/r', transport: seichannel, encryption-key: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', transport-options: {ack-timeout: '5s', fragment-size: 1200}}\nrules: ['MATCH,Sei']\n",
    )
    .expect("olcrtc seichannel must compile");
    let sei_id = olc_sei["nodes"][0]["nodeId"].as_str().unwrap();
    let sei_cfg = olc_sei["nodes"][0]["files"]
        [format!("built-in-proxies/olcrtc/{sei_id}/config.yaml")]
    .as_str()
    .unwrap();
    assert!(sei_cfg.contains("\"ack_timeout_ms\":5000"));
    assert!(sei_cfg.contains("\"fragment_size\":1200"));

    // Soar rejects zones longer than 45 chars.
    assert_eq!(
        compile_yaml(
            "proxies:\n  - {name: S, type: soar, zone: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.com', pubkey: 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA='}\n",
        ),
        Err(ErrorCode::ProfileInvalid)
    );

    // StormDNS expands CIDR /30 into 2 host addresses (excluding network & broadcast).
    let storm_cidr = compile_yaml(
        "proxies:\n  - {name: SC, type: stormdns, domains: [t.example.com], encryption: aes-256-gcm, encryption-key: mykey, resolvers: ['192.0.2.0/30']}\nrules: ['MATCH,SC']\n",
    )
    .expect("stormdns CIDR must compile");
    let sc_id = storm_cidr["nodes"][0]["nodeId"].as_str().unwrap();
    let res_tpl = storm_cidr["nodes"][0]["files"]
        [format!("built-in-proxies/stormdns/{sc_id}/client_resolvers.template")]
    .as_str()
    .unwrap();
    assert_eq!(res_tpl, "192.0.2.1\n192.0.2.2\n");
}
