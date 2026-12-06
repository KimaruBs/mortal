// Copy this file to src/private_credentials.rs and fill in your own values.
// build.rs compiles that file into every debug/release binary.
// The filled-in file is gitignored and must not be published.
//
// Get API credentials at https://my.telegram.org.

pub const API_ID: Option<i32> = Some(123456);
pub const API_HASH: Option<&str> = Some("0123456789abcdef0123456789abcdef");
