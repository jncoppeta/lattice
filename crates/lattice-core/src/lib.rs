pub mod domain;
pub mod sha256;
pub mod terminal;
pub mod utc;
pub mod validate;

pub const PROTOCOL_VERSION: &str = "lattice.ipc/v1";
pub const BUNDLE_API_VERSION: &str = "lattice.dev/v1";
pub const STORAGE_SCHEMA_VERSION: i64 = 2;

pub fn sha256_hex(bytes: &[u8]) -> String {
    sha256::sha256_hex(bytes)
}
