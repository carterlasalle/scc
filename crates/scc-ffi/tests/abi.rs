//! FFI contract tests: the C ABI in-process (same symbols the cdylib
//! exposes). Covers JSON round-trip, NULL-safety, and registry exposure.

use std::ffi::{CStr, CString};
use std::os::raw::c_char;

// trace:exempt reason=test-helper
fn call(root: &str, op: &str, input: &str) -> serde_json::Value {
    let r = CString::new(root).unwrap();
    let o = CString::new(op).unwrap();
    let i = CString::new(input).unwrap();
    let p = unsafe { scc_ffi::scc_invoke_json(r.as_ptr(), o.as_ptr(), i.as_ptr()) };
    assert!(!p.is_null());
    let s = unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() };
    unsafe { scc_ffi::scc_string_free(p); }
    serde_json::from_str(&s).unwrap()
}

// trace:exempt reason=internal-detail
fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("main.py"), "def hello():\n    return 1\n").unwrap();
    scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
    (dir, root)
}

#[test]
// trace:v1 id=test.scc-ffi.abi-round-trip verifies=REQ-SI-503JSBGP exercises=impl.scc-ffi.invoke
fn invoke_returns_output_envelope() {
    let (_dir, root) = fixture();
    let v = call(root.to_str().unwrap(), "workspace.status", "{}");
    assert!(v.get("output").is_some(), "{v}");
    assert!(v.get("error").is_none(), "{v}");
}

#[test]
// trace:v1 id=test.scc-ffi.null-safety verifies=REQ-SI-503JSBGP exercises=impl.scc-ffi.invoke
fn null_inputs_yield_error_json_never_null() {
    let p = unsafe { scc_ffi::scc_invoke_json(std::ptr::null(), c"workspace.status".as_ptr(), c"{}".as_ptr()) };
    assert!(!p.is_null());
    let s = unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() };
    unsafe { scc_ffi::scc_string_free(p); }
    let v: serde_json::Value = serde_json::from_str(&s).unwrap();
    assert!(v.get("error").is_some(), "{v}");
    let p = unsafe {
        scc_ffi::scc_invoke_json(
            CString::new(".").unwrap().as_ptr(),
            std::ptr::null() as *const c_char,
            std::ptr::null(),
        )
    };
    assert!(!p.is_null());
    let s = unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() };
    unsafe { scc_ffi::scc_string_free(p); }
    let v: serde_json::Value = serde_json::from_str(&s).unwrap();
    assert!(v.get("error").is_some(), "{v}");
}

// trace:exempt reason=test-helper
fn open_handle(root: &str) -> *mut scc_ffi::SccEngineHandle {
    let o = CString::new(format!("{{\"root\": \"{root}\"}}")).unwrap();
    let h = unsafe { scc_ffi::scc_engine_open(o.as_ptr()) };
    assert!(!h.is_null(), "engine open failed for {root}");
    h
}

// trace:exempt reason=test-helper
fn handle_call(h: *mut scc_ffi::SccEngineHandle, op: &str, input: &str) -> serde_json::Value {
    let o = CString::new(op).unwrap();
    let i = CString::new(input).unwrap();
    let p = unsafe { scc_ffi::scc_engine_invoke(h, o.as_ptr(), i.as_ptr()) };
    assert!(!p.is_null());
    let s = unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() };
    unsafe { scc_ffi::scc_string_free(p); }
    serde_json::from_str(&s).unwrap()
}

#[test]
// trace:v1 id=test.scc-ffi.engine-handle verifies=REQ-SI-503JSBGP exercises=impl.scc-ffi.engine-open
fn engine_handle_open_invoke_close() {
    let (_dir, root) = fixture();
    let h = open_handle(root.to_str().unwrap());
    let v = handle_call(h, "workspace.status", "{}");
    assert!(v.get("output").is_some(), "handle invoke: {v}");
    // NULL handle and NULL operation fail as error JSON, never NULL/UB.
    let p = unsafe { scc_ffi::scc_engine_invoke(std::ptr::null_mut(), c"workspace.status".as_ptr(), c"{}".as_ptr()) };
    assert!(!p.is_null());
    unsafe { scc_ffi::scc_string_free(p); }
    unsafe { scc_ffi::scc_engine_close(h); }
    unsafe { scc_ffi::scc_engine_close(std::ptr::null_mut()); }
}

#[test]
// trace:exempt reason=unit-test
fn invalid_options_return_null_handle() {
    for bad in ["{not json", "{}", "{\"root\": 7}", "[]"] {
        let o = CString::new(bad).unwrap();
        let h = unsafe { scc_ffi::scc_engine_open(o.as_ptr()) };
        assert!(h.is_null(), "invalid options {bad:?} must not open a handle");
    }
}

#[test]
// trace:exempt reason=unit-test
fn invalid_utf8_options_return_null_handle() {
    let bytes = [0x80u8, 0];
    let h = unsafe { scc_ffi::scc_engine_open(bytes.as_ptr() as *const c_char) };
    assert!(h.is_null(), "invalid UTF-8 options must not open the default root");
}

#[test]
// trace:exempt reason=unit-test
fn engine_handle_is_sync() {
    fn assert_sync<T: Sync>() {}
    assert_sync::<scc_ffi::SccEngineHandle>();
}

#[test]
// trace:v1 id=test.scc-ffi.registry verifies=REQ-SI-503JSBGP exercises=impl.scc-ffi.operations
fn operations_lists_registry() {
    let p = scc_ffi::scc_operations_json();
    assert!(!p.is_null());
    let s = unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() };
    unsafe { scc_ffi::scc_string_free(p); }
    let v: serde_json::Value = serde_json::from_str(&s).unwrap();
    let ops = v["operations"].as_array().unwrap();
    assert!(ops.len() >= 50, "{v}");
    // Spec §82: every entry carries its stability class so SDK codegen
    // can include stable+experimental without opting into internal.
    assert!(ops.iter().all(|o| o.get("stability").and_then(|x| x.as_str()).is_some()), "{v}");
    assert!(ops.iter().any(|o| o["stability"] == "Experimental"), "{v}");
}
