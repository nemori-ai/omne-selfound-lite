//! The identity file: both shapes, the refusals, and reading it again.
//!
//! Guards C2: a credential authenticates as the identity its entry names;
//! the earlier token shape reads as a human with its verbs on the tenant
//! (and `define` with `write`); a party acted for brings the deployment's
//! grants of its own entries; a changed file is read again without a
//! restart, and a file that no longer parses leaves the last good one in
//! force. Reading the file only at start, or letting a broken file replace
//! the table, turns these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

use std::time::Duration;

use engram_access::{Grant, Holder, Kind, Scope, Verb};
use engram_boundary::identity::{IdentityEntry, IdentityTable};
use engram_boundary::{Tokens, authorize};
use http::HeaderMap;

fn bearer(secret: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        format!("Bearer {secret}").parse().unwrap(),
    );
    headers
}

const CURRENT: &str = r#"{"identities": [
  {"name": "lin-laptop", "secret": "s-lin", "tenant": "acme", "principal": "lin", "kind": "human",
   "groups": ["team"], "grants": [{"scope": {"domain": "default", "prefix": "notes/"}, "verb": "write"},
                                  {"scope": "tenant", "verb": "read"}]},
  {"name": "lin-agent", "secret": "s-agent", "tenant": "acme", "principal": "helper", "kind": "agent",
   "on_behalf_of": {"principal": "lin", "groups": ["team"]},
   "grants": [{"scope": {"domain": "default", "type": "task"}, "verb": "write"}]}
]}"#;

#[test]
fn a_credential_authenticates_as_the_identity_its_entry_names() {
    let tokens = Tokens::from_json(CURRENT).unwrap();
    let lin = tokens.authenticate(&bearer("s-lin")).unwrap();
    assert_eq!(lin.tenant.to_string(), "acme");
    assert_eq!(lin.identity.actor.name, "lin");
    assert_eq!(lin.identity.kind, Kind::Human);
    assert!(lin.identity.actor.groups.contains("team"));
    assert_eq!(lin.identity.on_behalf_of, None);
    assert!(lin.initial.contains(&Grant {
        holder: Holder::Principal("lin".into()),
        scope: Scope::Prefix {
            domain: "default".into(),
            prefix: "notes/".into()
        },
        verb: Verb::Write,
    }));
    assert!(tokens.authenticate(&bearer("nobody")).is_err());
    assert!(tokens.authenticate(&HeaderMap::new()).is_err());
}

#[test]
fn an_agent_brings_the_grants_of_the_party_it_acts_for() {
    let tokens = Tokens::from_json(CURRENT).unwrap();
    let agent = tokens.authenticate(&bearer("s-agent")).unwrap();
    assert_eq!(agent.identity.kind, Kind::Agent);
    assert_eq!(agent.identity.on_behalf_of.as_ref().unwrap().name, "lin");
    let holders: Vec<&Holder> = agent.initial.iter().map(|grant| &grant.holder).collect();
    assert!(holders.contains(&&Holder::Principal("helper".into())));
    assert!(holders.contains(&&Holder::Principal("lin".into())));
    // The agent may read the tenant only where both may: lin reads it, the
    // agent's own grants do not, so the tenant-wide read is refused.
    assert!(authorize(&agent, Verb::Read).is_err());
}

#[test]
fn the_earlier_shape_reads_as_a_human_holding_its_verbs_on_the_tenant() {
    let tokens = Tokens::from_json(
        r#"{"tokens": {"w": {"tenant": "t", "subject": "ann", "verbs": ["read", "write"]},
                       "r": {"tenant": "t", "subject": "bob", "verbs": ["read"]}}}"#,
    )
    .unwrap();
    let writer = tokens.authenticate(&bearer("w")).unwrap();
    assert_eq!(writer.identity.kind, Kind::Human);
    assert!(writer.identity.actor.groups.is_empty());
    assert_eq!(
        writer.tenant_verbs(),
        vec![Verb::Read, Verb::Write, Verb::Define]
    );
    let reader = tokens.authenticate(&bearer("r")).unwrap();
    assert_eq!(reader.tenant_verbs(), vec![Verb::Read]);
}

#[test]
fn a_bad_entry_refuses_the_whole_file_by_name() {
    let refused = |text: &str| IdentityTable::from_json(text).unwrap_err();
    assert!(refused(r#"{"identities": []}"#).contains("at least one"));
    assert!(refused(
        r#"{"identities": [{"name": "a", "secret": "x", "tenant": "t", "principal": "p", "kind": "robot"}]}"#
    )
    .contains("unknown kind"));
    assert!(refused(
        r#"{"identities": [{"name": "a", "secret": "x", "tenant": "t", "principal": "p", "kind": "human"},
                           {"name": "b", "secret": "x", "tenant": "t", "principal": "q", "kind": "human"}]}"#
    )
    .contains("reuses another identity's secret"));
    assert!(refused(
        r#"{"identities": [{"name": "a", "secret": "x", "tenant": "t", "principal": "p", "kind": "human"},
                           {"name": "a", "secret": "y", "tenant": "t", "principal": "q", "kind": "human"}]}"#
    )
    .contains("used twice"));
    assert!(refused(
        r#"{"identities": [{"name": "a", "secret": "", "tenant": "t", "principal": "p", "kind": "human"}]}"#
    )
    .contains("empty secret"));
    assert!(refused(
        r#"{"identities": [{"name": "a", "secret": "x", "tenant": "t", "principal": "p", "kind": "human",
                            "grants": [{"scope": {"domain": "d", "prefx": "a/"}, "verb": "read"}]}]}"#
    )
    .contains("identities"));
    assert!(refused(
        r#"{"identities": [{"name": "a", "secret": "x", "tenant": "t", "principal": "", "kind": "human"}]}"#
    )
    .contains("empty principal"));
    assert!(refused(
        r#"{"identities": [{"name": "a", "secret": "x", "tenant": "t", "principal": "p", "kind": "human",
                            "grants": [{"scope": {"domain": "d", "prefix": ""}, "verb": "read"}]}]}"#
    )
    .contains("empty domain, prefix or type"));
    assert!(refused(r#"{"identities": [{"name": "a", "secret": "x", "tenant": "t", "principal": "p", "kind": "human", "role": "x"}]}"#)
        .contains("unknown field"));
}

#[test]
fn a_changed_file_is_read_again_and_a_broken_one_leaves_the_last_good() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("tokens.json");
    let first = r#"{"identities": [{"name": "a", "secret": "s-a", "tenant": "t", "principal": "ann", "kind": "human"}]}"#;
    std::fs::write(&path, first).unwrap();
    let tokens = Tokens::from_file(path.clone(), first).unwrap();
    assert!(tokens.authenticate(&bearer("s-a")).is_ok());

    // A new identity, the first one revoked: in force within a second and a bit.
    std::thread::sleep(Duration::from_millis(1100));
    std::fs::write(
        &path,
        r#"{"identities": [{"name": "b", "secret": "s-b", "tenant": "t", "principal": "bob", "kind": "agent"}]}"#,
    )
    .unwrap();
    assert!(
        tokens.authenticate(&bearer("s-b")).is_ok(),
        "the new identity is known"
    );
    assert!(
        tokens.authenticate(&bearer("s-a")).is_err(),
        "the revoked one is not"
    );

    // A file that no longer parses: the table in force stays.
    std::thread::sleep(Duration::from_millis(1100));
    std::fs::write(&path, "{not json").unwrap();
    assert!(
        tokens.authenticate(&bearer("s-b")).is_ok(),
        "the last good table stays"
    );
    assert!(tokens.authenticate(&bearer("s-a")).is_err());
}

#[test]
fn a_party_acted_for_with_an_empty_name_is_refused() {
    let refused = |text: &str| IdentityTable::from_json(text).unwrap_err();
    // Empty where no name is: the principal, and any group of it. One bad
    // name refuses the file whether or not the other names are good.
    assert!(refused(
        r#"{"identities": [{"name": "a", "secret": "x", "tenant": "t", "principal": "p", "kind": "agent",
                            "on_behalf_of": {"principal": ""}}]}"#
    )
    .contains("on_behalf_of"));
    assert!(refused(
        r#"{"identities": [{"name": "a", "secret": "x", "tenant": "t", "principal": "p", "kind": "agent",
                            "on_behalf_of": {"principal": "ann", "groups": [""]}}]}"#
    )
    .contains("on_behalf_of"));
    assert!(refused(
        r#"{"identities": [{"name": "a", "secret": "x", "tenant": "t", "principal": "p", "kind": "agent",
                            "on_behalf_of": {"principal": "", "groups": [""]}}]}"#
    )
    .contains("on_behalf_of"));
    // Both names good: the file stands.
    IdentityTable::from_json(
        r#"{"identities": [{"name": "a", "secret": "x", "tenant": "t", "principal": "p", "kind": "agent",
                            "on_behalf_of": {"principal": "ann", "groups": ["team"]}}]}"#,
    )
    .expect("a party with names is well formed");
}

#[test]
fn a_file_is_read_again_no_more_often_than_its_recheck() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("tokens.json");
    let first = r#"{"identities": [{"name": "a", "secret": "s-a", "tenant": "t", "principal": "ann", "kind": "human"}]}"#;
    std::fs::write(&path, first).unwrap();
    let tokens = Tokens::from_file(path.clone(), first).unwrap();

    // Written over at once: the table just read stands until the recheck
    // interval passes, so the new secret is not known yet.
    std::fs::write(
        &path,
        r#"{"identities": [{"name": "b", "secret": "s-b", "tenant": "t", "principal": "bob", "kind": "human"}]}"#,
    )
    .unwrap();
    assert!(
        tokens.authenticate(&bearer("s-b")).is_err(),
        "read again before its interval"
    );
    assert!(tokens.authenticate(&bearer("s-a")).is_ok());
}

#[test]
fn two_credentials_of_one_principal_keep_their_own_grants() {
    let tokens = Tokens::from_json(
        r#"{"tokens": {"rw": {"tenant": "t", "subject": "ann", "verbs": ["read", "write"]},
                       "ro": {"tenant": "t", "subject": "ann", "verbs": ["read"]}}}"#,
    )
    .unwrap();
    assert_eq!(
        tokens.authenticate(&bearer("ro")).unwrap().tenant_verbs(),
        vec![Verb::Read]
    );
    assert_eq!(
        tokens.authenticate(&bearer("rw")).unwrap().tenant_verbs(),
        vec![Verb::Read, Verb::Write, Verb::Define]
    );
}

#[test]
fn the_renderings_leave_every_secret_out() {
    let table = IdentityTable::from_json(CURRENT).unwrap();
    let listed: Vec<String> = table.entries().iter().map(ToString::to_string).collect();
    assert_eq!(
        listed,
        [
            "lin-laptop\tacme\tlin\thuman",
            "lin-agent\tacme\thelper\tagent\tfor lin",
        ]
    );
    assert_eq!(format!("{table:?}"), "IdentityTable { identities: 2 }");
    for entry in table.entries() {
        let shown = format!("{entry:?}");
        assert!(!shown.contains(&entry.secret), "{shown}");
    }
    let tokens = Tokens::from_json(CURRENT).unwrap();
    assert_eq!(tokens.table().entries().len(), 2);
}

#[test]
fn a_table_written_back_reads_the_same_and_names_earlier_tokens_in_order() {
    let table = IdentityTable::from_json(
        r#"{"tokens": {"w": {"tenant": "t", "subject": "ann", "verbs": ["read", "write"]},
                       "r": {"tenant": "u", "subject": "bob", "verbs": ["read"]}}}"#,
    )
    .unwrap();
    let mut names: Vec<&str> = table
        .entries()
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["token-1", "token-2"]);
    let again = IdentityTable::from_json(&table.to_json()).unwrap();
    assert_eq!(again.to_json(), table.to_json());
    let tenants: Vec<String> = table
        .tenants()
        .iter()
        .map(|tenant| tenant.to_string())
        .collect();
    assert_eq!(tenants, ["t", "u"]);
}

#[test]
fn the_party_acted_for_brings_only_the_grants_of_its_own_entries() {
    let tokens = Tokens::from_json(
        r#"{"identities": [
  {"name": "lin", "secret": "s-lin", "tenant": "acme", "principal": "lin", "kind": "human",
   "grants": [{"scope": "tenant", "verb": "read"}]},
  {"name": "lin-elsewhere", "secret": "s-lin-b", "tenant": "beta", "principal": "lin", "kind": "human",
   "grants": [{"scope": "tenant", "verb": "write"}]},
  {"name": "mira", "secret": "s-mira", "tenant": "acme", "principal": "mira", "kind": "human",
   "grants": [{"scope": "tenant", "verb": "share"}]},
  {"name": "helper", "secret": "s-helper", "tenant": "acme", "principal": "helper", "kind": "agent",
   "on_behalf_of": {"principal": "lin"}}
]}"#,
    )
    .unwrap();
    let agent = tokens.authenticate(&bearer("s-helper")).unwrap();
    assert_eq!(
        agent.initial,
        vec![Grant {
            holder: Holder::Principal("lin".into()),
            scope: Scope::Tenant,
            verb: Verb::Read,
        }]
    );
}

#[test]
fn issuing_and_revoking_check_the_name() {
    let table = IdentityTable::from_json(CURRENT).unwrap();
    let copy = table.entries()[0].clone();
    assert!(
        table
            .with(copy.clone())
            .unwrap_err()
            .contains("already exists")
    );
    let renamed = IdentityEntry {
        name: "lin-phone".into(),
        secret: "s-phone".into(),
        ..copy
    };
    let grown = table.with(renamed).unwrap();
    assert_eq!(grown.entries().len(), 3);
    assert!(
        grown
            .without("nobody")
            .unwrap_err()
            .contains("no identity is named")
    );
    let shrunk = grown.without("lin-phone").unwrap();
    let names: Vec<&str> = shrunk
        .entries()
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, ["lin-laptop", "lin-agent"]);
    let last = shrunk.without("lin-agent").unwrap();
    assert!(
        last.without("lin-laptop")
            .unwrap_err()
            .contains("last identity")
    );
}

#[test]
fn an_identity_added_without_a_name_or_a_tenant_is_refused() {
    let table = IdentityTable::from_json(
        r#"{"identities": [{"name": "a", "secret": "x", "tenant": "t", "principal": "p", "kind": "human"}]}"#,
    )
    .unwrap();
    let base = table.entries()[0].clone();
    // The file loader refuses both; adding one at a time must refuse
    // them too, or a later restart refuses the file it wrote.
    let nameless = IdentityEntry {
        name: String::new(),
        secret: "y".into(),
        ..base.clone()
    };
    assert!(table.with(nameless).unwrap_err().contains("name"));
    let tenantless = IdentityEntry {
        name: "b".into(),
        secret: "z".into(),
        tenant: String::new(),
        ..base
    };
    assert!(table.with(tenantless).unwrap_err().contains("tenant"));
}
