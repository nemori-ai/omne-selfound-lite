//! The system types are numbered once, in a range of their own.
//!
//! Property guarded: the type and field numbers of the system types are
//! written into the log with every grant and boundary, so they are part of
//! the record format. A store written by one build is read by the next only
//! if both number `_grant` and `_boundary` the same way; a renumbered field
//! would read back as no grant at all. The numbers also lie apart from the
//! built-in types and from any number a domain's own counter reaches.
//! Moving the range, renumbering a field, or reordering the fields turns
//! this red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

use engram_kernel::{BOUNDARY_TYPE, BUILT_IN, GRANT_TYPE, Schema, TypeKind, reserved_name};

const BASE: u64 = 1 << 62;

/// `(type number, [(field number, name, required)])` as the log holds them.
fn numbered(schema: &Schema, name: &str) -> (u64, Vec<(u64, String, bool)>) {
    let decl = schema.find(name).unwrap();
    assert_eq!(decl.kind, TypeKind::Node, "{name} is a node type");
    (
        decl.number,
        decl.fields
            .iter()
            .map(|field| (field.number, field.name.clone(), field.required))
            .collect(),
    )
}

#[test]
fn the_grant_and_boundary_types_keep_the_numbers_the_log_was_written_with() {
    let system = Schema::system();
    let field =
        |offset: u64, name: &str, required: bool| (BASE + offset, name.to_owned(), required);
    assert_eq!(
        numbered(&system, GRANT_TYPE),
        (
            BASE,
            vec![
                field(0, "holder_kind", true),
                field(1, "holder", true),
                field(2, "scope_kind", true),
                field(3, "scope_domain", false),
                field(4, "scope_value", false),
                field(5, "verb", true),
            ]
        )
    );
    assert_eq!(
        numbered(&system, BOUNDARY_TYPE),
        (
            BASE + 1,
            vec![field(6, "domain", true), field(7, "prefix", true)]
        )
    );
}

#[test]
fn system_numbers_lie_apart_from_built_in_and_declared_ones() {
    let system = Schema::system();
    // Types and fields are numbered by two counters: each number once
    // within its own kind.
    let (mut types, mut fields) = (
        std::collections::BTreeSet::new(),
        std::collections::BTreeSet::new(),
    );
    for decl in &system.types {
        assert!(
            reserved_name(&decl.name),
            "{} is a reserved name",
            decl.name
        );
        assert!(decl.number >= BASE, "{} below the range", decl.name);
        assert!(types.insert(decl.number), "type {} twice", decl.number);
        for field in &decl.fields {
            assert!(field.number >= BASE, "{} below the range", field.name);
            assert!(fields.insert(field.number), "field {} twice", field.number);
        }
    }
    assert!(system.next_type > system.types.iter().map(|decl| decl.number).max().unwrap());
    let fields = system.types.iter().flat_map(|decl| &decl.fields);
    assert!(system.next_field > fields.map(|field| field.number).max().unwrap());
    assert!(BUILT_IN.iter().all(|(_, number)| *number < BASE));
    let empty = Schema::empty();
    assert!(empty.next_type < BASE && empty.next_field < BASE);
}
