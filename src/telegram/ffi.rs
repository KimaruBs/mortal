//! Raw bindings to TDLib's JSON interface (`tdjson`).
//!
//! We talk to TDLib over its JSON client API rather than pulling in a Rust wrapper crate:
//! TDLib's JSON protocol is the one interface that's stable across TDLib versions, it's what
//! the official docs document first, and it means exactly one native dependency (`libtdjson` /
//! `tdjson.dll`) instead of a wrapper crate that itself vendors or re-links the same library.
//!
//! Every function here is `unsafe` at the FFI boundary; `client.rs` is the only place that calls
//! into this module, and it owns making the C strings/lifetimes correct.

use std::os::raw::{c_double, c_int};

#[allow(non_camel_case_types)]
pub type td_json_client = std::ffi::c_void;

extern "C" {
    // Creates a new TDLib client instance. Must be matched by exactly one
    // td_json_client_destroy. Thread-safe to call from any thread.
    pub fn td_json_client_create() -> *mut td_json_client;

    // Destroys a client instance created by td_json_client_create.
    pub fn td_json_client_destroy(client: *mut td_json_client);

    // Sends a request to TDLib. `request` must be a NUL-terminated UTF-8 JSON string.
    // Returns immediately; TDLib processes the request asynchronously.
    pub fn td_json_client_send(client: *mut td_json_client, request: *const std::os::raw::c_char);

    // Blocks for up to `timeout` seconds waiting for an incoming update or a response to a
    // previous request. Returns a NUL-terminated UTF-8 JSON string owned by TDLib (valid until
    // the next call to td_json_client_receive/execute on the SAME client, or until destroy) or
    // a null pointer if nothing arrived within the timeout. MUST be called from a single
    // dedicated thread per client - this is why client.rs runs it on its own blocking thread.
    pub fn td_json_client_receive(
        client: *mut td_json_client,
        timeout: c_double,
    ) -> *const std::os::raw::c_char;

    // Synchronous calls that don't need the full client (e.g. setLogVerbosityLevel). Safe to
    // call with a null client for those specific "local" methods TDLib documents as such.
    pub fn td_json_client_execute(
        client: *mut td_json_client,
        request: *const std::os::raw::c_char,
    ) -> *const std::os::raw::c_char;

    // Sets the path to the directory that will contain TDLib's own log file. Returns 0 on
    // failure, nonzero on success.
    #[allow(dead_code)]
    pub fn td_set_log_file_path(file_path: *const std::os::raw::c_char) -> c_int;

    // -3 = fatal errors only ... 1024 = everything. We use this once at startup from main.rs.
    #[allow(dead_code)]
    pub fn td_set_log_verbosity_level(new_verbosity_level: c_int);
}
