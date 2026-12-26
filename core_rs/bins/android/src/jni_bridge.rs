//! Direct Android JNI bridge for `com.follow.clashx.core.Core` (`libflclashm.so`).
//!
//! Safety invariants enforced across every entrypoint and upcall:
//! - Never calls `NewStringUTF` / `GetStringUTFChars` on arbitrary UTF-8 strings:
//!   always constructs/reads `java.lang.String` via `StandardCharsets.UTF_8` byte
//!   arrays (`String(byte[], Charset)` and `String.getBytes(Charset)`), preventing
//!   Android CheckJNI aborts on 4-byte UTF-8 sequences (e.g. emoji in profile names).
//! - Wraps every `extern "system"` JNI function in `std::panic::catch_unwind` so a
//!   Rust panic never unwinds across the FFI boundary.
//! - Checks and clears pending Java exceptions after every JNI upcall.
//! - Uses `jni::refs::Global<JObject<'static>>` and `with_local_frame` so local
//!   and global references are always released deterministically.

#![allow(
    unsafe_code,
    reason = "Direct Android JNI FFI boundary for com.follow.clashx.core.Core"
)]

use std::ffi::c_void;
use std::os::fd::{FromRawFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock};

use flclashm_api::API_VERSION;
use jni::objects::{JByteArray, JClass, JMethodID, JObject, JString};
use jni::refs::Global;
use jni::signature::{Primitive, ReturnType};
use jni::sys::{JNI_ERR, JNI_FALSE, JNI_TRUE, JNI_VERSION_1_6, jboolean, jint, jstring, jvalue};
use jni::{Env, EnvUnowned, JavaVM, Outcome, jni_sig, jni_str};

use crate::runtime::{AndroidBackendRuntime, TunCallbackBridge};

struct CachedJni {
    vm: JavaVM,
    c_string: Global<JClass<'static>>,
    utf8_charset: Global<JObject<'static>>,
    m_string_init_bytes: JMethodID,
    m_string_get_bytes: JMethodID,
    m_tun_protect: JMethodID,
    m_tun_resolve_process: JMethodID,
    m_tun_connection_owner: JMethodID,
    m_invoke_on_result: JMethodID,
}

// SAFETY: JavaVM, Global<...>, and JMethodID are valid across all JNI-attached threads
// for the entire lifetime of the loaded Android process.
unsafe impl Send for CachedJni {}
unsafe impl Sync for CachedJni {}

static JNI_CACHE: OnceLock<CachedJni> = OnceLock::new();
static ANDROID_RUNTIME: OnceLock<Arc<AndroidBackendRuntime>> = OnceLock::new();

fn runtime() -> &'static Arc<AndroidBackendRuntime> {
    ANDROID_RUNTIME.get_or_init(|| Arc::new(AndroidBackendRuntime::new()))
}

fn cache() -> Option<&'static CachedJni> {
    JNI_CACHE.get()
}

/// C ABI entrypoint returning the supported backend API version (`1`).
#[unsafe(no_mangle)]
pub extern "C" fn flclashm_core_api_version() -> u32 {
    API_VERSION
}

/// Clears any pending Java exception after a JNI call. Returns `true` if one was present.
fn clear_pending_exception(env: &Env<'_>) -> bool {
    if env.exception_check() {
        env.exception_describe();
        env.exception_clear();
        true
    } else {
        false
    }
}

/// Constructs a `java.lang.String` from standard UTF-8 bytes using
/// `new String(bytes, StandardCharsets.UTF_8)` (never `NewStringUTF`).
fn new_utf8_jstring<'local>(env: &mut Env<'local>, text: &str) -> Option<JString<'local>> {
    let cached = cache()?;
    let bytes_obj = match env.byte_array_from_slice(text.as_bytes()) {
        Ok(arr) => arr,
        Err(_) => {
            clear_pending_exception(env);
            return None;
        }
    };
    let args = [
        jvalue {
            l: bytes_obj.as_raw(),
        },
        jvalue {
            l: cached.utf8_charset.as_raw(),
        },
    ];
    // SAFETY: `c_string`, `m_string_init_bytes`, and `utf8_charset` are validated in `JNI_OnLoad`
    // and match `String(byte[], java.nio.charset.Charset)`.
    let created =
        unsafe { env.new_object_unchecked(&cached.c_string, cached.m_string_init_bytes, &args) };
    drop(bytes_obj);
    if clear_pending_exception(env) {
        return None;
    }
    let obj = created.ok()?;
    // SAFETY: `new_object_unchecked` on `java/lang/String` returns a `java.lang.String`.
    Some(unsafe { JString::from_raw(env, obj.into_raw()) })
}

/// Reads a `java.lang.String` into a Rust `String` using
/// `str.getBytes(StandardCharsets.UTF_8)` (never `GetStringUTFChars`).
fn read_utf8_jstring(env: &mut Env<'_>, jstr: &JString<'_>) -> String {
    if jstr.is_null() {
        return String::new();
    }
    let Some(cached) = cache() else {
        return String::new();
    };
    env.with_local_frame(8, |env| -> Result<String, jni::errors::Error> {
        let args = [jvalue {
            l: cached.utf8_charset.as_raw(),
        }];
        // SAFETY: `m_string_get_bytes` is `String.getBytes(Charset): byte[]` cached in `JNI_OnLoad`.
        let res = unsafe {
            env.call_method_unchecked(jstr, cached.m_string_get_bytes, ReturnType::Array, &args)
        };
        if clear_pending_exception(env) {
            return Ok(String::new());
        }
        let Ok(val) = res else {
            return Ok(String::new());
        };
        let Ok(obj) = val.l() else {
            return Ok(String::new());
        };
        if obj.is_null() {
            return Ok(String::new());
        }
        // SAFETY: `getBytes(Charset)` returns a `byte[]` (`jbyteArray`).
        let byte_array = unsafe { JByteArray::from_raw(env, obj.into_raw()) };
        let bytes = match env.convert_byte_array(&byte_array) {
            Ok(bytes) => bytes,
            Err(_) => {
                clear_pending_exception(env);
                return Ok(String::new());
            }
        };
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    })
    .unwrap_or_default()
}

/// Delivers `payload` to a cached `InvokeInterface` global reference.
fn call_invoke_on_result(target: &Global<JObject<'static>>, payload: &str) {
    let Some(cached) = cache() else {
        return;
    };
    let _ = cached
        .vm
        .attach_current_thread(|env| -> Result<(), jni::errors::Error> {
            env.with_local_frame(8, |env| -> Result<(), jni::errors::Error> {
                let Some(jdata) = new_utf8_jstring(env, payload) else {
                    return Ok(());
                };
                let args = [jvalue { l: jdata.as_raw() }];
                // SAFETY: `m_invoke_on_result` is `InvokeInterface.onResult(String)V` cached in `JNI_OnLoad`.
                let _ = unsafe {
                    env.call_method_unchecked(
                        target.as_obj(),
                        cached.m_invoke_on_result,
                        ReturnType::Primitive(Primitive::Void),
                        &args,
                    )
                };
                clear_pending_exception(env);
                Ok(())
            })
        });
}

struct JniTunCallbacks {
    target: Global<JObject<'static>>,
}

impl TunCallbackBridge for JniTunCallbacks {
    fn protect(&self, fd: i32) {
        let Some(cached) = cache() else {
            return;
        };
        let _ = cached
            .vm
            .attach_current_thread(|env| -> Result<(), jni::errors::Error> {
                env.with_local_frame(4, |env| -> Result<(), jni::errors::Error> {
                    let args = [jvalue { i: fd as jint }];
                    // SAFETY: `m_tun_protect` is `TunInterface.protect(I)V` cached in `JNI_OnLoad`.
                    let _ = unsafe {
                        env.call_method_unchecked(
                            self.target.as_obj(),
                            cached.m_tun_protect,
                            ReturnType::Primitive(Primitive::Void),
                            &args,
                        )
                    };
                    clear_pending_exception(env);
                    Ok(())
                })
            });
    }

    fn resolve_process(&self, protocol: i32, source: &str, target: &str, uid: i32) -> String {
        let Some(cached) = cache() else {
            return String::new();
        };
        self.call_string_lookup(
            cached,
            cached.m_tun_resolve_process,
            protocol,
            source,
            target,
            uid,
        )
    }

    fn connection_owner(&self, protocol: i32, source: &str, target: &str, uid: i32) -> String {
        let Some(cached) = cache() else {
            return String::new();
        };
        self.call_string_lookup(
            cached,
            cached.m_tun_connection_owner,
            protocol,
            source,
            target,
            uid,
        )
    }
}

impl JniTunCallbacks {
    fn call_string_lookup(
        &self,
        cached: &CachedJni,
        method: JMethodID,
        protocol: i32,
        source: &str,
        target: &str,
        uid: i32,
    ) -> String {
        cached
            .vm
            .attach_current_thread(|env| -> Result<String, jni::errors::Error> {
                env.with_local_frame(12, |env| -> Result<String, jni::errors::Error> {
                    let Some(j_source) = new_utf8_jstring(env, source) else {
                        return Ok(String::new());
                    };
                    let Some(j_target) = new_utf8_jstring(env, target) else {
                        return Ok(String::new());
                    };
                    let args = [
                        jvalue {
                            i: protocol as jint,
                        },
                        jvalue {
                            l: j_source.as_raw(),
                        },
                        jvalue {
                            l: j_target.as_raw(),
                        },
                        jvalue { i: uid as jint },
                    ];
                    // SAFETY: `method` is `(ILjava/lang/String;Ljava/lang/String;I)Ljava/lang/String;`.
                    let res = unsafe {
                        env.call_method_unchecked(
                            self.target.as_obj(),
                            method,
                            ReturnType::Object,
                            &args,
                        )
                    };
                    if clear_pending_exception(env) {
                        return Ok(String::new());
                    }
                    let Ok(val) = res else {
                        return Ok(String::new());
                    };
                    let Ok(obj) = val.l() else {
                        return Ok(String::new());
                    };
                    if obj.is_null() {
                        return Ok(String::new());
                    }
                    // SAFETY: method return type is `java/lang/String`.
                    let jstr = unsafe { JString::from_raw(env, obj.into_raw()) };
                    Ok(read_utf8_jstring(env, &jstr))
                })
            })
            .unwrap_or_default()
    }
}

fn outcome_ok<T, E>(outcome: Outcome<T, E>) -> Option<T> {
    match outcome {
        Outcome::Ok(value) => Some(value),
        _ => None,
    }
}

fn return_utf8_jstring(mut unowned_env: EnvUnowned<'_>, value: &str) -> jstring {
    let res = unowned_env.with_env(|env| -> Result<jstring, jni::errors::Error> {
        Ok(new_utf8_jstring(env, value)
            .map(JString::into_raw)
            .unwrap_or(std::ptr::null_mut()))
    });
    outcome_ok(res.into_outcome()).unwrap_or(std::ptr::null_mut())
}

// ---------------------------------------------------------------------------
// JNI_OnLoad
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnLoad(vm_ptr: *mut jni::sys::JavaVM, _reserved: *mut c_void) -> jint {
    let outcome = catch_unwind(AssertUnwindSafe(|| -> Result<jint, jni::errors::Error> {
        if vm_ptr.is_null() {
            return Ok(JNI_ERR);
        }
        // SAFETY: JVM guarantees `vm_ptr` is a valid `JavaVM*` during `JNI_OnLoad`.
        let vm = unsafe { JavaVM::from_raw(vm_ptr) };
        let cached = vm.attach_current_thread(|env| -> Result<CachedJni, jni::errors::Error> {
            let c_string_local = env.find_class(jni_str!("java/lang/String"))?;
            let m_string_init_bytes = env.get_method_id(
                &c_string_local,
                jni_str!("<init>"),
                jni_sig!("([BLjava/nio/charset/Charset;)V"),
            )?;
            let m_string_get_bytes = env.get_method_id(
                &c_string_local,
                jni_str!("getBytes"),
                jni_sig!("(Ljava/nio/charset/Charset;)[B"),
            )?;
            let c_string = env.new_global_ref(&c_string_local)?;

            let c_charsets = env.find_class(jni_str!("java/nio/charset/StandardCharsets"))?;
            let utf8_val = env.get_static_field(
                &c_charsets,
                jni_str!("UTF_8"),
                jni_sig!("Ljava/nio/charset/Charset;"),
            )?;
            let utf8_obj = utf8_val.l()?;
            let utf8_charset = env.new_global_ref(&utf8_obj)?;

            let c_tun = env.find_class(jni_str!("com/follow/clashx/core/TunInterface"))?;
            let m_tun_protect = env.get_method_id(&c_tun, jni_str!("protect"), jni_sig!("(I)V"))?;
            let m_tun_resolve_process = env.get_method_id(
                &c_tun,
                jni_str!("resolverProcess"),
                jni_sig!("(ILjava/lang/String;Ljava/lang/String;I)Ljava/lang/String;"),
            )?;
            let m_tun_connection_owner = env.get_method_id(
                &c_tun,
                jni_str!("connectionOwner"),
                jni_sig!("(ILjava/lang/String;Ljava/lang/String;I)Ljava/lang/String;"),
            )?;

            let c_invoke = env.find_class(jni_str!("com/follow/clashx/core/InvokeInterface"))?;
            let m_invoke_on_result = env.get_method_id(
                &c_invoke,
                jni_str!("onResult"),
                jni_sig!("(Ljava/lang/String;)V"),
            )?;

            Ok(CachedJni {
                vm: vm.clone(),
                c_string,
                utf8_charset,
                m_string_init_bytes,
                m_string_get_bytes,
                m_tun_protect,
                m_tun_resolve_process,
                m_tun_connection_owner,
                m_invoke_on_result,
            })
        })?;
        let _ = JNI_CACHE.set(cached);
        // Eagerly touch the static runtime so thread pool creation happens cleanly.
        let _ = runtime();
        Ok(JNI_VERSION_1_6)
    }));

    match outcome {
        Ok(Ok(ver)) => ver,
        _ => JNI_ERR,
    }
}

// ---------------------------------------------------------------------------
// 9 JNI methods mapped 1:1 to com.follow.clashx.core.Core
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_follow_clashx_core_Core_nativeStartTun<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _obj: JObject<'local>,
    fd: jint,
    cb: JObject<'local>,
) -> jboolean {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // Adopt the detached TUN descriptor immediately so any subsequent JNI failure or
        // panic still closes it deterministically (FlVpnService.kt transferred ownership).
        let owned_fd = if fd > 0 {
            // SAFETY: FlVpnService.kt transfers exclusive ownership of the detached TUN fd to nativeStartTun.
            Some(unsafe { OwnedFd::from_raw_fd(fd) })
        } else {
            None
        };

        let global_cb = outcome_ok(
            unowned_env
                .with_env(
                    |env| -> Result<Option<Global<JObject<'static>>>, jni::errors::Error> {
                        if cb.is_null() {
                            Ok(None)
                        } else {
                            match env.new_global_ref(&cb) {
                                Ok(global) => Ok(Some(global)),
                                Err(err) => {
                                    clear_pending_exception(env);
                                    Err(err)
                                }
                            }
                        }
                    },
                )
                .into_outcome(),
        );
        // Never start TUN without a valid TunInterface bridge when Java supplied one.
        let Some(global_cb) = global_cb else {
            return JNI_FALSE;
        };

        let bridge: Option<Arc<dyn TunCallbackBridge>> = global_cb.map(|target| {
            let b: Arc<dyn TunCallbackBridge> = Arc::new(JniTunCallbacks { target });
            b
        });

        let ok = runtime().start_tun_owned_fd(owned_fd, bridge);
        if ok { JNI_TRUE } else { JNI_FALSE }
    }));
    outcome.unwrap_or(JNI_FALSE)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_follow_clashx_core_Core_stopTun<'local>(
    _unowned_env: EnvUnowned<'local>,
    _obj: JObject<'local>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        runtime().stop_tun();
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_follow_clashx_core_Core_invokeAction<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _obj: JObject<'local>,
    data: JString<'local>,
    cb: JObject<'local>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let extracted =
            outcome_ok(
                unowned_env
                    .with_env(
                        |env| -> Result<
                            (String, Option<Global<JObject<'static>>>),
                            jni::errors::Error,
                        > {
                            let text = read_utf8_jstring(env, &data);
                            let global = if cb.is_null() {
                                None
                            } else {
                                match env.new_global_ref(&cb) {
                                    Ok(global) => Some(global),
                                    Err(err) => {
                                        clear_pending_exception(env);
                                        return Err(err);
                                    }
                                }
                            };
                            Ok((text, global))
                        },
                    )
                    .into_outcome(),
            );

        let Some((text, global_cb)) = extracted else {
            return;
        };
        runtime().spawn_action(text, move |reply| {
            if let Some(target) = global_cb {
                call_invoke_on_result(&target, &reply);
                // `target` (GlobalRef) drops here immediately after one-shot delivery.
            }
        });
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_follow_clashx_core_Core_setEventListener<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _obj: JObject<'local>,
    cb: JObject<'local>,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if cb.is_null() {
            runtime().set_event_listener(None);
            return;
        }
        let global_cb = outcome_ok(
            unowned_env
                .with_env(
                    |env| -> Result<Global<JObject<'static>>, jni::errors::Error> {
                        match env.new_global_ref(&cb) {
                            Ok(global) => Ok(global),
                            Err(err) => {
                                clear_pending_exception(env);
                                Err(err)
                            }
                        }
                    },
                )
                .into_outcome(),
        );
        if let Some(target) = global_cb {
            let shared = Arc::new(target);
            runtime().set_event_listener(Some(Arc::new(move |payload: &str| {
                call_invoke_on_result(&shared, payload);
            })));
        }
    }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_follow_clashx_core_Core_getTraffic<'local>(
    unowned_env: EnvUnowned<'local>,
    _obj: JObject<'local>,
) -> jstring {
    catch_unwind(AssertUnwindSafe(|| {
        let value = runtime().get_traffic();
        return_utf8_jstring(unowned_env, &value)
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_follow_clashx_core_Core_getTotalTraffic<'local>(
    unowned_env: EnvUnowned<'local>,
    _obj: JObject<'local>,
) -> jstring {
    catch_unwind(AssertUnwindSafe(|| {
        let value = runtime().get_total_traffic();
        return_utf8_jstring(unowned_env, &value)
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_follow_clashx_core_Core_getRunTime<'local>(
    unowned_env: EnvUnowned<'local>,
    _obj: JObject<'local>,
) -> jstring {
    catch_unwind(AssertUnwindSafe(|| {
        let value = runtime().get_run_time();
        return_utf8_jstring(unowned_env, &value)
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_follow_clashx_core_Core_getCurrentProfileName<'local>(
    unowned_env: EnvUnowned<'local>,
    _obj: JObject<'local>,
) -> jstring {
    catch_unwind(AssertUnwindSafe(|| {
        let value = runtime().get_current_profile_name();
        return_utf8_jstring(unowned_env, &value)
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_follow_clashx_core_Core_getAndroidVpnOptions<'local>(
    unowned_env: EnvUnowned<'local>,
    _obj: JObject<'local>,
) -> jstring {
    catch_unwind(AssertUnwindSafe(|| {
        let value = runtime().get_android_vpn_options();
        return_utf8_jstring(unowned_env, &value)
    }))
    .unwrap_or(std::ptr::null_mut())
}
