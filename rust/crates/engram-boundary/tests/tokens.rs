//! The token table never prints its secrets.
//!
//! Property guarded: a `Debug` rendering of the table does not contain a
//! bearer token, so a table that ends up in a log line or a panic message
//! gives nothing away. Deriving `Debug` on `Tokens` turns this red.

use engram_boundary::Tokens;

#[test]
fn debug_output_does_not_carry_a_token() {
    let secret = "s3cr3t-bearer-token";
    let table = format!(
        r#"{{"tokens":{{"{secret}":{{"tenant":"tenant-a","subject":"agent","verbs":["read"]}}}}}}"#
    );
    let tokens = Tokens::from_json(&table).expect("the table parses");

    let rendered = format!("{tokens:?}");

    assert!(
        !rendered.contains(secret),
        "the token leaked into {rendered}"
    );
    assert_eq!(rendered, "Tokens { identities: 1 }");
}

#[test]
fn the_sole_secret_is_given_only_for_a_one_token_table() {
    let one = r#"{"tokens":{"only":{"tenant":"t","subject":"s","verbs":["read"]}}}"#;
    let two = r#"{"tokens":{
        "a":{"tenant":"t","subject":"s","verbs":["read"]},
        "b":{"tenant":"t","subject":"s","verbs":["read"]}}}"#;
    let one = Tokens::from_json(one).expect("the table parses");
    let two = Tokens::from_json(two).expect("the table parses");

    assert_eq!(one.sole_secret().as_deref(), Some("only"));
    assert_eq!(two.sole_secret(), None);
}
