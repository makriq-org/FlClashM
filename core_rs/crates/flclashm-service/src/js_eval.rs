//! Isolated QuickJS evaluator (`rquickjs`) for `authoring.evaluate`.
//!
//! No filesystem, network, or process bindings are exposed. Execution is bounded
//! by memory/stack caps and a wall-clock interrupt handler that actually halts
//! the VM when the deadline expires, and settles both synchronous and Promise
//! return values from `main(config)`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rquickjs::{CatchResultExt, CaughtError, Context, Function, Runtime, Value as JsValue};
use serde_json::{Map, Value};

/// Default timeout for `authoring.evaluate` matching Go (`2 * time.Second`).
pub const DEFAULT_JS_TIMEOUT: Duration = Duration::from_secs(2);

const MEMORY_PER_INPUT_BYTE: usize = 16;
const MEMORY_FLOOR: usize = 64 << 20;
const MEMORY_CEILING: usize = 256 << 20;
const OUTPUT_PER_INPUT_BYTE: usize = 2;
const OUTPUT_FLOOR: usize = 64 << 20;

const CONSOLE_SHIM: &str = "var console = {log:function(){},info:function(){},warn:function(){},error:function(){},debug:function(){},trace:function(){}};";

/// Evaluates `function main(config) { ... }` (sync or async Promise) against `config`
/// in an isolated JS sandbox with memory, output, and hard deadline interruption.
pub fn evaluate_js_script(
    script: &str,
    config: &Map<String, Value>,
    timeout: Duration,
) -> Result<Map<String, Value>, String> {
    let raw_json = serde_json::to_string(config).map_err(|err| format!("encode config: {err}"))?;
    let effective_timeout = if timeout.is_zero() {
        DEFAULT_JS_TIMEOUT
    } else {
        timeout
    };

    let memory_limit = raw_json
        .len()
        .saturating_mul(MEMORY_PER_INPUT_BYTE)
        .clamp(MEMORY_FLOOR, MEMORY_CEILING);
    let output_limit = raw_json
        .len()
        .saturating_mul(OUTPUT_PER_INPUT_BYTE)
        .max(OUTPUT_FLOOR);

    let runtime = Runtime::new().map_err(|err| format!("failed to start script runner: {err}"))?;
    runtime.set_memory_limit(memory_limit);
    runtime.set_max_stack_size(2 << 20);

    let deadline = Instant::now() + effective_timeout;
    let timed_out = Arc::new(AtomicBool::new(false));
    let timed_out_flag = Arc::clone(&timed_out);
    runtime.set_interrupt_handler(Some(Box::new(move || {
        if Instant::now() >= deadline {
            timed_out_flag.store(true, Ordering::Release);
            true
        } else {
            false
        }
    })));

    let context = Context::full(&runtime)
        .map_err(|err| format!("failed to initialize script context: {err}"))?;

    let result_json: Result<Option<String>, String> = context.with(|ctx| {
        let explain = |error: CaughtError<'_>| -> String {
            if timed_out.load(Ordering::Acquire) || Instant::now() >= deadline {
                return "profile script timed out".to_owned();
            }
            describe_js_error(error, memory_limit)
        };

        ctx.eval::<(), _>(CONSOLE_SHIM)
            .catch(&ctx)
            .map_err(|err| format!("script prelude failed: {}", explain(err)))?;
        ctx.eval::<JsValue<'_>, _>(script)
            .catch(&ctx)
            .map_err(|err| {
                let msg = explain(err);
                if msg == "profile script timed out" {
                    msg
                } else {
                    format!("script compilation failed: {msg}")
                }
            })?;

        let entry: Function<'_> = ctx
            .eval("main")
            .map_err(|_| "profile script does not define main()".to_owned())?;

        let parsed: JsValue<'_> = ctx
            .json_parse(raw_json.as_str())
            .catch(&ctx)
            .map_err(explain)?;

        let called: JsValue<'_> = entry.call((parsed,)).catch(&ctx).map_err(explain)?;
        let settled = match called.as_promise() {
            Some(promise) => promise
                .finish::<JsValue<'_>>()
                .catch(&ctx)
                .map_err(|error| {
                    if timed_out.load(Ordering::Acquire) || Instant::now() >= deadline {
                        return "profile script timed out".to_owned();
                    }
                    match error {
                        CaughtError::Error(rquickjs::Error::WouldBlock) => {
                            "profile script promise did not settle".to_owned()
                        }
                        other => format!(
                            "profile script rejected: {}",
                            describe_js_error(other, memory_limit)
                        ),
                    }
                })?,
            None => called,
        };

        if timed_out.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err("profile script timed out".to_owned());
        }

        if settled.is_null() || settled.is_undefined() {
            return Ok(None);
        }

        let stringified = ctx
            .json_stringify(settled)
            .catch(&ctx)
            .map_err(explain)?
            .ok_or_else(|| "profile script must return an object".to_owned())?;

        let encoded = stringified
            .to_string()
            .map_err(|err| match err {
                rquickjs::Error::Unknown => rquickjs::Error::Exception,
                other => other,
            })
            .catch(&ctx)
            .map_err(explain)?;

        if encoded.len() > output_limit {
            return Err(format!(
                "profile script output exceeds {} MiB",
                output_limit >> 20
            ));
        }

        Ok(Some(encoded))
    });

    if timed_out.load(Ordering::Acquire) {
        return Err("profile script timed out".to_owned());
    }

    let Some(encoded) = result_json? else {
        return Ok(config.clone());
    };

    let parsed: Value = serde_json::from_str(&encoded)
        .map_err(|_| "profile script must return an object".to_owned())?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err("profile script must return an object".to_owned()),
    }
}

fn describe_js_error(error: CaughtError<'_>, memory_limit: usize) -> String {
    match &error {
        CaughtError::Exception(exc)
            if exc
                .get::<_, String>("name")
                .is_ok_and(|name| name == "InternalError")
                && exc.message().as_deref() == Some("out of memory") =>
        {
            return format!(
                "profile script ran out of memory (limit {} MiB)",
                memory_limit >> 20
            );
        }
        CaughtError::Value(v) if v.is_null() => {
            return format!(
                "profile script ran out of memory (limit {} MiB), or threw null",
                memory_limit >> 20
            );
        }
        _ => {}
    }
    match error {
        CaughtError::Exception(exc) => exc.message().unwrap_or_else(|| exc.to_string()),
        other => other.to_string(),
    }
}
