//! Wire types for the engram v1 contract.
//!
//! The single source of truth is `contracts/engram/v1/*.schema.json`; the types
//! below are rendered by `cargo run -p contract-gen` and committed. Do not edit
//! `generated.rs` by hand.

#[expect(
    clippy::allow_attributes,
    reason = "an expectation would break each time the generator's output changed"
)]
#[allow(
    clippy::all,
    clippy::pedantic,
    reason = "typify renders this module from the contract schemas; the lint table governs hand-written code"
)]
mod generated {
    include!("generated.rs");
}

pub use generated::*;

// `typify` renders `Version` without comparison derives even though its
// payload supports them. The kernel compares versions when it checks request
// determinism, so the comparison lives here rather than in the generated file.
impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for Version {}

/// The thirteen agent tool definitions with their input schemas fully inlined.
///
/// `engram-mcp` hands each `input_schema` to the protocol layer unchanged.
pub const TOOL_SCHEMAS: &str = include_str!("tool_schemas.json");
