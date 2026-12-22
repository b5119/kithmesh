//! Nexus Android Browser: skeleton of the JNI bridge for Layer 2, feature B
//! (a Linux laptop mounting a phone's storage).
//!
//! **Not implemented yet.** Every export returns [`NOT_IMPLEMENTED`] (or null),
//! so a caller can never mistake the skeleton for a successful operation. No
//! Kotlin class calls these yet.
//!
//! Planned shape: an implementation of `nexus_agent::storage::Storage` over
//! Android's Storage Access Framework, exposed to a Kotlin class
//! `com.vectorzero.nexus.documents.StorageBridge`. See ADR 0017.

mod jni_io;
mod native_host;
pub use jni_io::JniSafIo;
pub use native_host::self_test;

use std::ffi::{c_char, c_int, c_void};

/// Returned by every export until the bridge is implemented.
pub const NOT_IMPLEMENTED: c_int = -1;

/// Initialize the bridge.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_documents_StorageBridge_init(
    _env: *mut c_void,
    _thiz: *mut c_void,
) -> c_int {
    NOT_IMPLEMENTED
}

/// List documents available through the provider.
///
/// Corresponds to the Android `onGetChildDocuments()` callback.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_documents_StorageBridge_listDocuments(
    _env: *mut c_void,
    _thiz: *mut c_void,
) -> c_int {
    NOT_IMPLEMENTED
}

/// Create a directory at `path`, carrying the creator's vector clock.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_documents_StorageBridge_mkdirFile(
    _env: *mut c_void,
    _thiz: *mut c_void,
    _path: *const c_char,
    _clock: *const u8,
    _clock_len: usize,
    _writer_device_id: *const c_char,
) -> c_int {
    NOT_IMPLEMENTED
}

/// Delete `path`, carrying the deleter's vector clock.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_documents_StorageBridge_deleteFile(
    _env: *mut c_void,
    _thiz: *mut c_void,
    _path: *const c_char,
    _clock: *const u8,
    _clock_len: usize,
    _writer_device_id: *const c_char,
) -> c_int {
    NOT_IMPLEMENTED
}

/// Write `data` to `path`, carrying the writer's vector clock.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_documents_StorageBridge_writeFile(
    _env: *mut c_void,
    _thiz: *mut c_void,
    _path: *const c_char,
    _data: *const u8,
    _data_len: usize,
    _clock: *const u8,
    _clock_len: usize,
    _writer_device_id: *const c_char,
) -> c_int {
    NOT_IMPLEMENTED
}

/// Rename `old_path` to `new_path`, carrying the writer's clock.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_documents_StorageBridge_renameFile(
    _env: *mut c_void,
    _thiz: *mut c_void,
    _old_path: *const c_char,
    _new_path: *const c_char,
    _clock: *const u8,
    _clock_len: usize,
    _writer_device_id: *const c_char,
) -> c_int {
    NOT_IMPLEMENTED
}

/// Read `length` bytes at `offset` from `path`.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_documents_StorageBridge_readFile(
    _env: *mut c_void,
    _thiz: *mut c_void,
    _path: *const c_char,
    _offset: u64,
    _length: u64,
) -> *const u8 {
    std::ptr::null()
}

/// Get the size of a file at `path`.
#[no_mangle]
pub extern "system" fn Java_com_vectorzero_nexus_documents_StorageBridge_statFile(
    _env: *mut c_void,
    _thiz: *mut c_void,
    _path: *const c_char,
) -> c_int {
    NOT_IMPLEMENTED
}
