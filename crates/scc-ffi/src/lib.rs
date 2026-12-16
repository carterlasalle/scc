//! Minimal stable C ABI over [`scc_engine::invoke`].
//!
//! Three functions, JSON over raw pointers — every FFI-capable language
//! embeds SCC without a per-language native ABI. Ownership: returned
//! strings are heap-allocated via `CString::into_raw` and MUST be released
//! with [`scc_string_free`]. Input pointers are borrowed for the call only.
//! NULL inputs yield a JSON error string (never NULL, never UB).

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};

// trace:exempt reason=internal-detail
fn to_json_string(value: &serde_json::Value) -> *mut c_char {
    match CString::new(value.to_string()) {
        Ok(s) => s.into_raw(),
        Err(_) => CString::new(r#"{"error":"output contained NUL"}"#)
            .unwrap()
            .into_raw(),
    }
}

// trace:exempt reason=internal-detail
fn panic_json(payload: Box<dyn std::any::Any + Send>) -> *mut c_char {
    let message = if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    };
    to_json_string(&serde_json::json!({"error": format!("panic: {message}")}))
}

// trace:exempt reason=internal-detail
unsafe fn c_str(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr).to_str().ok().map(|s| s.to_string()) }
}

/// Invoke any registered engine operation as JSON.
/// Returns heap JSON the caller frees with [`scc_string_free`]:
/// success `{"output": ...}`, failure `{"error": "..."}`.
///
/// # Safety
///
/// Non-NULL pointer arguments must point to valid NUL-terminated C strings
/// that remain alive for the duration of the call.
#[no_mangle]
// trace:v1 id=impl.scc-ffi.invoke work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub unsafe extern "C" fn scc_invoke_json(
    root: *const c_char,
    operation: *const c_char,
    input_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        let Some(root) = (unsafe { c_str(root) }) else {
            return to_json_string(&serde_json::json!({"error": "NULL root"}));
        };
        let Some(operation) = (unsafe { c_str(operation) }) else {
            return to_json_string(&serde_json::json!({"error": "NULL operation"}));
        };
        let input: serde_json::Value = match unsafe { c_str(input_json) } {
            None => serde_json::json!({}),
            Some(s) if s.trim().is_empty() => serde_json::json!({}),
            Some(s) => match serde_json::from_str(&s) {
                Ok(v) => v,
                Err(e) => return to_json_string(&serde_json::json!({"error": format!("invalid input JSON: {e}")})),
            },
        };
        match scc_engine::invoke(std::path::Path::new(&root), &operation, input) {
            Ok(output) => to_json_string(&serde_json::json!({"output": output})),
            Err(e) => to_json_string(&serde_json::json!({"error": e.to_string()})),
        }
    })) {
        Ok(p) => p,
        Err(p) => panic_json(p),
    }
}

/// Release a string returned by [`scc_invoke_json`] or [`scc_operations_json`].
///
/// # Safety
///
/// `s` must be a pointer returned by this crate (or null); anything else is
/// undefined behavior. The trace marker stays directly above the item per
/// the adjacency rule.
#[no_mangle]
// trace:v1 id=impl.scc-ffi.free work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub unsafe extern "C" fn scc_string_free(s: *mut c_char) {
    if !s.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
            drop(CString::from_raw(s));
        }));
    }
}

/// Opaque engine handle for the spec §11 C ABI (`scc_engine_open` /
/// `scc_engine_invoke` / `scc_engine_close`). The handle owns an
/// [`scc_engine::facade::SccEngine`]; invoke reuses the same operation
/// registry as every other transport (no per-transport behavior).
// trace:exempt reason=internal-detail
pub struct SccEngineHandle {
    engine: std::sync::Mutex<scc_engine::facade::SccEngine>,
}

// trace:exempt reason=internal-detail
unsafe fn options_root(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return Some(".".to_string());
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().ok()?.to_string();
    if s.trim().is_empty() {
        return Some(".".to_string());
    }
    let value: serde_json::Value = serde_json::from_str(&s).ok()?;
    let root = value.get("root")?.as_str()?;
    if root.trim().is_empty() {
        return None;
    }
    Some(root.to_string())
}

/// Open an owned engine handle from a JSON options object.
///
/// `options_json` is `{"root": "<repo-root>", ...}` (unknown keys
/// ignored; NULL/empty defaults the root to `"."`). Malformed JSON,
/// non-object options, or a missing/non-string/empty `root` returns NULL
/// without opening or creating any repository state. Returns an opaque
/// handle the caller releases with [`scc_engine_close`], or NULL when the
/// engine cannot be opened (unknown root, corrupt config, ...).
///
/// # Safety
///
/// A non-NULL `options_json` must point to a valid NUL-terminated C string
/// that remains alive for the duration of the call.
#[no_mangle]
// trace:v1 id=impl.scc-ffi.engine-open work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub unsafe extern "C" fn scc_engine_open(options_json: *const c_char) -> *mut SccEngineHandle {
    match catch_unwind(AssertUnwindSafe(|| {
        let Some(root) = (unsafe { options_root(options_json) }) else {
            return std::ptr::null_mut();
        };
        match scc_engine::facade::SccEngine::open(&root) {
            Ok(engine) => Box::into_raw(Box::new(SccEngineHandle {
                engine: std::sync::Mutex::new(engine),
            })),
            Err(_) => std::ptr::null_mut(),
        }
    })) {
        Ok(p) => p,
        Err(_) => std::ptr::null_mut(),
    }
}

/// Invoke any registered engine operation on an open handle.
///
/// Returns heap JSON the caller frees with [`scc_string_free`]:
/// success `{"output": ...}`, failure `{"error": "..."}`. NULL handle
/// or NULL operation yields an error string (never NULL, never UB).
/// # Safety
///
/// `engine` must be a handle returned by [`scc_engine_open`] (null yields
/// an error string); `operation`/`input_json` follow [`scc_invoke_json`].
#[no_mangle]
// trace:v1 id=impl.scc-ffi.engine-invoke work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub unsafe extern "C" fn scc_engine_invoke(
    engine: *mut SccEngineHandle,
    operation: *const c_char,
    input_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        if engine.is_null() {
            return to_json_string(&serde_json::json!({"error": "NULL engine handle"}));
        }
        let Some(operation) = (unsafe { c_str(operation) }) else {
            return to_json_string(&serde_json::json!({"error": "NULL operation"}));
        };
        let input: serde_json::Value = match unsafe { c_str(input_json) } {
            None => serde_json::json!({}),
            Some(s) if s.trim().is_empty() => serde_json::json!({}),
            Some(s) => match serde_json::from_str(&s) {
                Ok(v) => v,
                Err(e) => return to_json_string(&serde_json::json!({"error": format!("invalid input JSON: {e}")})),
            },
        };
        let handle = unsafe { &*engine };
        // Poison policy: recover the engine after a caught panic so a live
        // handle remains usable instead of permanently dead.
        let guard = match handle.engine.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        match guard.invoke(&operation, input) {
            Ok(output) => to_json_string(&serde_json::json!({"output": output})),
            Err(e) => to_json_string(&serde_json::json!({"error": e.to_string()})),
        }
    })) {
        Ok(p) => p,
        Err(p) => panic_json(p),
    }
}

/// Close an engine handle opened with [`scc_engine_open`].
///
/// # Safety
///
/// `engine` must be a handle returned by [`scc_engine_open`] (or null,
/// which is a no-op); anything else is undefined behavior.
// trace:exempt reason=internal-detail
#[no_mangle]
// trace:v1 id=impl.scc-ffi.engine-close work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub unsafe extern "C" fn scc_engine_close(engine: *mut SccEngineHandle) {
    if !engine.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
            drop(Box::from_raw(engine));
        }));
    }
}

/// The operation registry as JSON. Same ownership as [`scc_invoke_json`].
#[no_mangle]
// trace:v1 id=impl.scc-ffi.operations work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub extern "C" fn scc_operations_json() -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        let ops: Vec<serde_json::Value> = scc_engine::OPERATIONS
            .iter()
            .map(|d| {
                serde_json::json!({
                    "id": d.id,
                    "description": d.description,
                    "mutation": format!("{:?}", d.mutation),
                    "streaming": d.streaming,
                    "stability": format!("{:?}", d.stability),
                })
            })
            .collect();
        to_json_string(&serde_json::json!({
            "operations": ops,
            "api_version": scc_api::API_VERSION,
        }))
    })) {
        Ok(p) => p,
        Err(p) => panic_json(p),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{CStr, CString};
    use std::panic::{catch_unwind, AssertUnwindSafe};

    #[test]
// trace:exempt reason=unit-test
    fn poisoned_engine_mutex_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let engine = scc_engine::facade::SccEngine::open(dir.path()).unwrap();
        let mut handle = super::SccEngineHandle {
            engine: std::sync::Mutex::new(engine),
        };
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = handle.engine.lock().unwrap();
            panic!("intentional poison");
        }));
        assert!(handle.engine.is_poisoned());
        let op = CString::new("workspace.status").unwrap();
        let input = CString::new("{}").unwrap();
        let p = unsafe {
            super::scc_engine_invoke(&mut handle as *mut _, op.as_ptr(), input.as_ptr())
        };
        assert!(!p.is_null());
        let s = unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() };
        unsafe { super::scc_string_free(p) };
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert!(v.get("output").is_some(), "{v}");
    }
}
