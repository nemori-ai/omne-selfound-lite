//! The registry of mutation kinds: what an envelope may name, how its
//! payload is read, and the spelling a request's fingerprint is taken over.
//!
//! Property guarded: an envelope is data until the registry reads it. A
//! kind that is not registered, a payload that does not read, and a payload
//! of another kind's form are each refused by name and never judged. The
//! canonical spelling of the five text and media requests is the one the
//! earlier releases fingerprinted; the expected strings below are literal,
//! so reordering a field, renaming one, or writing an absent claim as
//! `null` turns a case red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::num::NonZeroU64;

use engram_contract::{ErrorCode, ItemId, Path, Version};
use engram_kernel::{
    ActiveModel, Attribution, Batch, ContentNeed, Envelope, History, Limits, Policy, Step,
    Supplied, Target, Verdict, canonical_request, content_needs, kind_names, start,
};
use serde_json::{Value, json};

const DIGEST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn envelope(kind: &str, payload: Value, based_on: Option<u64>) -> Envelope {
    Envelope {
        kind: kind.to_owned(),
        target: Target::Path {
            path: Path::try_from("notes/a.md").unwrap(),
            item_id: ItemId::try_from("minted-1").unwrap(),
        },
        payload,
        based_on: based_on.map(|version| Version::from(NonZeroU64::new(version).unwrap())),
        attribution: Attribution {
            initiated_by: "agent-a".to_owned(),
            intent: "test".to_owned(),
            occurred_at: "unix:1".to_owned(),
            parent_tx: None,
        },
    }
}

fn model() -> ActiveModel {
    ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1024,
            media_bytes: 1024,
            sources_per_item: 16,
        },
        policy: Policy {
            text_history: History::Versioned,
            media_bytes_immutable: true,
        },
        covenant: engram_kernel::constraint::Covenant::default(),
    }
}

/// The one violation a session gives an envelope it cannot read, without
/// ever asking the host for anything.
fn refused(envelope: Envelope) -> (ErrorCode, String) {
    let batch = Batch {
        envelopes: vec![envelope],
    };
    match start(&model(), &batch).step(Supplied::Missing) {
        Step::Done(Verdict::Reject { mut violations }) => {
            assert_eq!(violations.len(), 1, "one envelope, one violation");
            let violation = violations.remove(0);
            assert_eq!(
                violation.path.map(String::from).as_deref(),
                Some("notes/a.md"),
                "the violation names the envelope's path"
            );
            (violation.code, violation.message)
        }
        other => panic!("an unreadable envelope must be refused at once, got {other:?}"),
    }
}

#[test]
fn the_registry_holds_every_kind_by_name() {
    assert_eq!(
        kind_names().collect::<Vec<_>>(),
        [
            "text_put",
            "text_append",
            "media_put",
            "item_move",
            "item_delete",
            "type_declare",
            "node_put",
            "edge_put",
            "text_edit"
        ]
    );
}

#[test]
fn a_kind_that_is_not_registered_is_refused_and_told_the_kinds() {
    let (code, message) = refused(envelope("text_delete", json!({"form": "delete"}), None));
    assert_eq!(code, ErrorCode::InvalidRequest);
    assert!(message.contains("`text_delete`"), "{message}");
    for known in kind_names() {
        assert!(message.contains(known), "{message}");
    }
}

#[test]
fn a_payload_that_does_not_read_is_refused_by_name() {
    for payload in [
        json!({"form": "text"}),
        json!({"form": "text", "body": 7}),
        json!({"form": "text", "body": "x", "extra": true}),
        json!({"body": "x"}),
        json!("x"),
        json!({"form": "text", "body": "x", "derivation": {"kind": "k", "processor": "p"}}),
    ] {
        let (code, message) = refused(envelope("text_put", payload.clone(), None));
        assert_eq!(code, ErrorCode::InvalidRequest, "{payload}");
        assert!(message.contains("`text_put`"), "{message}");
    }
    let reversed = json!({
        "form": "text",
        "body": "x",
        "derivation": {
            "kind": "k",
            "processor": "p",
            "sources": [{"item_id": "s", "version": 1, "range": null, "at": {"start": 4, "end": 1}}]
        }
    });
    let (code, message) = refused(envelope("text_put", reversed, None));
    assert_eq!(code, ErrorCode::InvalidRequest);
    assert!(message.contains("start is after its end"), "{message}");
}

/// Each kind takes its own form and no other: the form inside the payload
/// cannot turn one kind into another.
#[test]
fn a_payload_of_another_kinds_form_is_refused() {
    let forms = [
        ("text_put", json!({"form": "text", "body": "x"})),
        (
            "text_append",
            json!({"form": "text_append", "addition": "x"}),
        ),
        (
            "media_put",
            json!({"form": "media", "media_type": "image/png", "size": 4, "digest": DIGEST, "title": null}),
        ),
        ("item_move", json!({"form": "move", "to": "b.md"})),
        ("item_delete", json!({"form": "delete"})),
    ];
    for (kind, _) in &forms {
        for (other, payload) in &forms {
            let request = canonical_request(&envelope(kind, payload.clone(), None));
            assert_eq!(
                request.is_ok(),
                kind == other,
                "{kind} given the form of {other}"
            );
            if kind != other {
                let (code, message) = refused(envelope(kind, payload.clone(), None));
                assert_eq!(code, ErrorCode::InvalidRequest);
                assert!(message.contains(kind), "{message}");
            }
        }
    }
}

#[test]
fn the_canonical_spelling_of_each_request_is_the_recorded_one() {
    let claim = json!({
        "kind": "transcript",
        "processor": "agent-a",
        "sources": [
            {"item_id": "s1", "version": 2},
            {"version": 3, "item_id": "s2", "at": {"end": 4, "start": 1}, "range": {"end": 9, "start": 0, "unit": "ms"}}
        ]
    });
    let cases = [
        (
            envelope("text_put", json!({"body": "hi", "form": "text"}), None),
            r#"{"kind":"text_put","path":"notes/a.md","payload":{"form":"text","body":"hi"},"based_on":null}"#,
        ),
        (
            envelope(
                "text_put",
                json!({"form": "text", "body": "hi", "derivation": claim}),
                Some(3),
            ),
            r#"{"kind":"text_put","path":"notes/a.md","payload":{"form":"text","body":"hi","derivation":{"kind":"transcript","processor":"agent-a","sources":[{"item_id":"s1","version":2,"range":null,"at":null},{"item_id":"s2","version":3,"range":{"unit":"ms","start":0,"end":9},"at":{"start":1,"end":4}}]}},"based_on":3}"#,
        ),
        (
            envelope(
                "text_append",
                json!({"form": "text_append", "addition": " more"}),
                None,
            ),
            r#"{"kind":"text_append","path":"notes/a.md","payload":{"form":"text_append","addition":" more"},"based_on":null}"#,
        ),
        (
            envelope(
                "media_put",
                json!({"form": "media", "media_type": "image/png", "size": 4, "digest": DIGEST}),
                None,
            ),
            r#"{"kind":"media_put","path":"notes/a.md","payload":{"form":"media","media_type":"image/png","size":4,"digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","title":null},"based_on":null}"#,
        ),
        (
            envelope("item_move", json!({"form": "move", "to": "b.md"}), Some(1)),
            r#"{"kind":"item_move","path":"notes/a.md","payload":{"form":"move","to":"b.md"},"based_on":1}"#,
        ),
        (
            envelope("item_delete", json!({"form": "delete"}), None),
            r#"{"kind":"item_delete","path":"notes/a.md","payload":{"form":"delete"},"based_on":null}"#,
        ),
    ];
    for (envelope, expected) in cases {
        assert_eq!(canonical_request(&envelope).unwrap(), expected);
    }
}

/// Who asked and which identifier was minted never enter the spelling:
/// the same request asked again is the same request.
#[test]
fn the_canonical_spelling_leaves_out_who_asked_and_what_was_minted() {
    let first = envelope("text_put", json!({"form": "text", "body": "hi"}), None);
    let mut again = first.clone();
    again.attribution.initiated_by = "someone else".to_owned();
    again.target = Target::Path {
        path: Path::try_from("notes/a.md").unwrap(),
        item_id: ItemId::try_from("minted-2").unwrap(),
    };
    assert_eq!(
        canonical_request(&first).unwrap(),
        canonical_request(&again).unwrap()
    );

    let mut elsewhere = first.clone();
    elsewhere.target = Target::Path {
        path: Path::try_from("notes/b.md").unwrap(),
        item_id: ItemId::try_from("minted-1").unwrap(),
    };
    assert_ne!(
        canonical_request(&first).unwrap(),
        canonical_request(&elsewhere).unwrap()
    );
}

/// Only a media write depends on stored bytes, and it says which.
#[test]
fn a_media_write_names_the_content_it_needs_and_nothing_else_does() {
    let media = envelope(
        "media_put",
        json!({"form": "media", "media_type": "image/png", "size": 4, "digest": DIGEST, "title": "t"}),
        None,
    );
    let needs = content_needs(&media);
    assert_eq!(needs.len(), 1);
    let ContentNeed { digest, size } = &needs[0];
    assert_eq!((String::from(digest.clone()).as_str(), *size), (DIGEST, 4));

    for (kind, payload) in [
        ("text_put", json!({"form": "text", "body": "x"})),
        ("media_put", json!({"form": "media"})),
        ("no_such_kind", json!({"form": "media"})),
    ] {
        assert_eq!(content_needs(&envelope(kind, payload, None)), [], "{kind}");
    }
}
