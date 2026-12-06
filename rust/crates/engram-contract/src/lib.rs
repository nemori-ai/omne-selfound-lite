//! Wire types for the engram v1 contract.
//!
//! The single source of truth is `contracts/engram/v1/*.schema.json`; the types
//! below are rendered by `cargo run -p contract-gen` and committed. Do not edit
//! `generated.rs` by hand.

include!("generated.rs");

/// The seven agent tool definitions with their input schemas fully inlined.
///
/// `engram-mcp` hands each `input_schema` to the protocol layer unchanged.
pub const TOOL_SCHEMAS: &str = include_str!("tool_schemas.json");
