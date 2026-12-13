pub mod domain;
pub mod terminal;
pub mod validate;

use sha2::{Digest, Sha256};

pub const PROTOCOL_VERSION: &str = "lattice.ipc/v1";
pub const BUNDLE_API_VERSION: &str = "lattice.dev/v1";
pub const STORAGE_SCHEMA_VERSION: i64 = 2;

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}
