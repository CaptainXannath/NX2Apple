//! C-ABI entry points for `NXBuilderIOS.xcframework` consumed by Swift (`ShellBuilder`).

pub mod extract;
pub mod inspect;
pub mod macho_fw;
pub mod pipeline;
pub mod rewrite;
pub mod romfs_pack;
pub mod shaders;

use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;

use crate::inspect::{InspectRequest, inspect};
use crate::pipeline::{BuildRequest, SynthesizeFrameworkRequest, run_build, synthesize_framework};

/// C progress callback signature matching `nxbuilder_ios.h`.
pub type ProgressCallback = Option<unsafe extern "C" fn(*const c_char, *mut c_void)>;

static VERSION: &[u8] = b"0.1.0-ios\0";

fn write_cstring(slot: *mut *mut c_char, s: &str) {
    if slot.is_null() {
        return;
    }
    let clean = s.replace('\0', "");
    if let Ok(cs) = CString::new(clean) {
        unsafe {
            *slot = cs.into_raw();
        }
    }
}

fn read_str(ptr: *const c_char) -> Result<String, String> {
    if ptr.is_null() {
        return Err("null request JSON pointer".into());
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map(str::to_string)
        .map_err(|e| format!("invalid UTF-8 in request JSON: {e}"))
}

#[unsafe(no_mangle)]
pub extern "C" fn nxbuilder_version() -> *const c_char {
    VERSION.as_ptr() as *const c_char
}

#[unsafe(no_mangle)]
pub extern "C" fn nxbuilder_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        unsafe {
            let _ = CString::from_raw(ptr);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nxbuilder_inspect(
    request_json: *const c_char,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    if !out_json.is_null() {
        unsafe { *out_json = ptr::null_mut() };
    }
    if !out_err.is_null() {
        unsafe { *out_err = ptr::null_mut() };
    }

    let res = catch_unwind(|| -> Result<String, String> {
        let raw = read_str(request_json)?;
        let req: InspectRequest =
            serde_json::from_str(&raw).map_err(|e| format!("parse InspectRequest: {e}"))?;
        let out = inspect(&req)?;
        serde_json::to_string(&out).map_err(|e| e.to_string())
    });

    match res {
        Ok(Ok(json)) => {
            write_cstring(out_json, &json);
            0
        }
        Ok(Err(e)) => {
            write_cstring(out_err, &e);
            1
        }
        Err(_) => {
            write_cstring(out_err, "nxbuilder_inspect panicked");
            2
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nxbuilder_synthesize_framework(
    request_json: *const c_char,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    if !out_json.is_null() {
        unsafe { *out_json = ptr::null_mut() };
    }
    if !out_err.is_null() {
        unsafe { *out_err = ptr::null_mut() };
    }

    let res = catch_unwind(|| -> Result<String, String> {
        let raw = read_str(request_json)?;
        let req: SynthesizeFrameworkRequest = serde_json::from_str(&raw)
            .map_err(|e| format!("parse SynthesizeFrameworkRequest: {e}"))?;
        let out = synthesize_framework(&req)?;
        serde_json::to_string(&out).map_err(|e| e.to_string())
    });

    match res {
        Ok(Ok(json)) => {
            write_cstring(out_json, &json);
            0
        }
        Ok(Err(e)) => {
            write_cstring(out_err, &e);
            1
        }
        Err(_) => {
            write_cstring(out_err, "nxbuilder_synthesize_framework panicked");
            2
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nxbuilder_build_game(
    request_json: *const c_char,
    progress_cb: ProgressCallback,
    cancel_flag: *const i32,
    user_ctx: *mut c_void,
    out_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    if !out_json.is_null() {
        unsafe { *out_json = ptr::null_mut() };
    }
    if !out_err.is_null() {
        unsafe { *out_err = ptr::null_mut() };
    }

    let ctx_addr = user_ctx as usize;
    let cancel_addr = cancel_flag as usize;

    let res = catch_unwind(AssertUnwindSafe(|| -> Result<String, String> {
        let raw = read_str(request_json)?;
        let req: BuildRequest =
            serde_json::from_str(&raw).map_err(|e| format!("parse BuildRequest: {e}"))?;

        let is_cancelled = || -> bool {
            if cancel_addr == 0 {
                false
            } else {
                unsafe { std::ptr::read_volatile(cancel_addr as *const i32) != 0 }
            }
        };

        let out = run_build(&req, &is_cancelled, |ev| {
            if let Some(cb) = progress_cb {
                if let Ok(json) = serde_json::to_string(&ev) {
                    if let Ok(cs) = CString::new(json.replace('\0', "")) {
                        unsafe {
                            cb(cs.as_ptr(), ctx_addr as *mut c_void);
                        }
                    }
                }
            }
        })?;
        serde_json::to_string(&out).map_err(|e| e.to_string())
    }));

    match res {
        Ok(Ok(json)) => {
            write_cstring(out_json, &json);
            0
        }
        Ok(Err(e)) => {
            write_cstring(out_err, &e);
            1
        }
        Err(_) => {
            write_cstring(out_err, "nxbuilder_build_game panicked");
            2
        }
    }
}
