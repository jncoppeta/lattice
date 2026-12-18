//! Optional browser bridge for Lattice.
//!
//! `latticed` owns every PTY and both Unix sockets. This process is a same-UID
//! client of those sockets and the only thing a browser talks to. See ADR-0021.

mod access;
mod codec;
pub mod machines;
mod pty;
mod server;

pub use server::{ServeConfig, default_state_dir, serve, serve_listener};
