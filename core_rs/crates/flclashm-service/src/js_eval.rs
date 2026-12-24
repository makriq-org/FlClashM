//! Isolated pure-Rust JavaScript evaluator (`boa_engine`) for `authoring.evaluate`.
//!
//! No filesystem, network, or process bindings are exposed. Execution is bounded
//! by both loop/recursion runtime limits and a strict wall-clock timeout.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use boa_engine::{Context, Source};
use serde_json::{Map, Value};

/// Default timeout for `authoring.evaluate` matching Go (`2 * time.Second`).
pub const DEFAULT_JS_TIMEOUT: Duration = Duration::from_secs(2);

/// Evaluates `function main(config) { ... }` against `config` in an isolated JS sandbox.
pub fn evaluate_js_script(
    script: &str,
    config: &Map<String, Value>,
    timeout: Duration,
) -> Result<Map<String, Value>, String> {
    let encoded_config =
        serde_json::to_string(config).map_err(|err| format!("encode config: {err}"))?;
    let script_owned = script.to_owned();
    let original = config.clone();

    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("flclashm-js-eval".to_owned())
        .spawn(move || {
            let result = run_js_isolated(&script_owned, &encoded_config, original);
            let _ = tx.send(result);
        })
        .map_err(|err| format!("failed to start script runner: {err}"))?;

    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => Err("profile script timed out".to_owned()),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err("profile script runner terminated unexpectedly".to_owned())
        }
    }
}

fn run_js_isolated(
    script: &str,
    encoded_config: &str,
    original: Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let mut ctx = Context::default();
    let limits = ctx.runtime_limits_mut();
    limits.set_loop_iteration_limit(10_000_000);
    limits.set_recursion_limit(256);

    let config_literal =
        serde_json::to_string(encoded_config).map_err(|err| format!("quote config: {err}"))?;
    let prelude = format!(
        "var console = {{log:function(){{}},warn:function(){{}},error:function(){{}}}};\n\
         var __profileJSON = {config_literal};\n"
    );

    ctx.eval(Source::from_bytes(&prelude))
        .map_err(|err| format!("script prelude failed: {err}"))?;
    ctx.eval(Source::from_bytes(script))
        .map_err(|err| format!("script compilation failed: {err}"))?;

    let result_val = ctx
        .eval(Source::from_bytes(
            "var __profileResult = main(JSON.parse(__profileJSON));\n\
             (__profileResult === null || __profileResult === undefined) ? null : JSON.stringify(__profileResult);",
        ))
        .map_err(|err| format!("script execution failed: {err}"))?;

    if result_val.is_null() || result_val.is_undefined() {
        return Ok(original);
    }

    let Some(js_str) = result_val.as_string() else {
        return Err("profile script must return an object".to_owned());
    };
    let json_text = js_str.to_std_string_escaped();
    let parsed: Value = serde_json::from_str(&json_text)
        .map_err(|_| "profile script must return an object".to_owned())?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err("profile script must return an object".to_owned()),
    }
}
