//! NTNT (Intent) Programming Language
//!
//! A programming language designed for AI-driven development with
//! first-class contracts, a static type system, and human-in-the-loop governance.

pub mod ast;
#[cfg(test)]
#[path = "../tests/support/bounded_output.rs"]
mod bounded_output;
pub mod config;
pub mod contracts;
pub mod control_socket;
pub mod error;
#[cfg(test)]
#[path = "../tests/support/http_peer.rs"]
mod http_peer;
pub mod ial;
pub mod intent;
pub mod interpreter;
pub mod lexer;
pub mod migrations;
pub mod native_test;
pub mod parser;
mod secret;
#[cfg(test)]
mod session_journey_tests;
pub mod source;
#[cfg(test)]
mod std_secrets_tests;
pub mod stdlib;
#[cfg(test)]
#[path = "../tests/support/system_fixture.rs"]
mod system_fixture;
pub mod typechecker;
pub mod types;

pub use error::{IntentError, Result};

/// The standard library's documentation, made by build.rs from `// @ntnt`
/// comments.
pub const DOC_DATA: &str = include_str!(concat!(env!("OUT_DIR"), "/doc_data.json"));
