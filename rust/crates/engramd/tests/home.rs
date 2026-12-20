//! Guards F-5 (a generated token never leaves its file except through
//! `engramd token`) and F-6 (an explicitly configured deployment is untouched:
//! no home directory is read or created).
//!
//! Every cell of table six in `04-formal-guard.md` is one test here, plus the
//! five rows of the `token` subcommand, the 0600 mode and the create race.
#![expect(
    clippy::unwrap_used,
    reason = "test setup failures should abort the test"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use engram_boundary::identity::{GrantEntry, PrefixScope, ScopeEntry, VerbName};
use engram_data::{IdSource, UuidIds};
use engramd::home::{
    Env, Issue, ProcessEnv, StartupError, TokenSource, issue_identity, list_identities,
    load_tokens, owner_token, prepare, resolve, revoke_identity,
};

const VALID: &str =
    r#"{"tokens":{"given-secret":{"tenant":"default","subject":"ops","verbs":["read"]}}}"#;
const TWO: &str = r#"{"tokens":{
    "secret-alpha":{"tenant":"default","subject":"a","verbs":["read"]},
    "secret-beta":{"tenant":"default","subject":"b","verbs":["read","write"]}}}"#;
const BROKEN: &str = "{\"tokens\": not json";

/// A directory under the system temp dir, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("engramd-home-{}", UuidIds.item_id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn write_tokens_file(home: &Path, text: &str) -> PathBuf {
    fs::create_dir_all(home).unwrap();
    let path = home.join("tokens.json");
    fs::write(&path, text).unwrap();
    path
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

// --- resolve: the home directory and the token source ---------------------

#[test]
fn both_variables_given_leave_the_home_alone() {
    let scratch = Scratch::new();
    let home = scratch.home();
    let data = scratch.path().join("data");
    let vars = env(&[
        ("ENGRAM_HOME", path_str(&home)),
        ("ENGRAM_DATA_ROOT", path_str(&data)),
        ("ENGRAM_TOKENS", VALID),
    ]);
    let startup = resolve(&vars).unwrap();
    prepare(&startup).unwrap();
    let tokens = load_tokens(&startup.tokens).unwrap();
    assert_eq!(tokens.table().entries().len(), 1);
    assert_eq!(startup.data_root, data);
    assert_eq!(startup.home, None);
    assert!(!home.exists(), "the home directory must not be created");
}

#[test]
fn both_variables_given_need_no_home_at_all() {
    let vars = env(&[
        ("ENGRAM_DATA_ROOT", "/nonexistent/engram-data"),
        ("ENGRAM_TOKENS", VALID),
    ]);
    let startup = resolve(&vars).unwrap();
    assert_eq!(startup.home, None);
}

#[test]
fn home_resolution_prefers_engram_home_then_xdg_then_home() {
    let all = env(&[
        ("ENGRAM_HOME", "/a/engram"),
        ("XDG_DATA_HOME", "/b/share"),
        ("HOME", "/c"),
    ]);
    assert_eq!(
        resolve(&all).unwrap().home,
        Some(PathBuf::from("/a/engram"))
    );
    let xdg = env(&[("XDG_DATA_HOME", "/b/share"), ("HOME", "/c")]);
    assert_eq!(
        resolve(&xdg).unwrap().home,
        Some(PathBuf::from("/b/share/engram"))
    );
    let plain = env(&[("HOME", "/c")]);
    assert_eq!(
        resolve(&plain).unwrap().home,
        Some(PathBuf::from("/c/.local/share/engram"))
    );
}

#[test]
fn an_empty_variable_counts_as_unset() {
    let vars = env(&[("ENGRAM_HOME", ""), ("XDG_DATA_HOME", ""), ("HOME", "/c")]);
    assert_eq!(
        resolve(&vars).unwrap().home,
        Some(PathBuf::from("/c/.local/share/engram"))
    );
}

#[test]
fn no_home_anywhere_is_refused_and_names_what_to_set() {
    let error = resolve(&env(&[])).unwrap_err();
    assert!(matches!(error, StartupError::NoHome), "{error:?}");
    let message = error.to_string();
    for name in ["ENGRAM_HOME", "XDG_DATA_HOME", "HOME"] {
        assert!(message.contains(name), "{message}");
    }
}

#[test]
fn the_data_root_defaults_under_the_home_and_yields_to_the_variable() {
    let vars = env(&[("ENGRAM_HOME", "/h")]);
    let startup = resolve(&vars).unwrap();
    assert_eq!(startup.data_root, PathBuf::from("/h/data"));
    assert_eq!(
        startup.tokens,
        TokenSource::File(PathBuf::from("/h/tokens.json"))
    );
    let vars = env(&[("ENGRAM_HOME", "/h"), ("ENGRAM_DATA_ROOT", "/elsewhere")]);
    assert_eq!(
        resolve(&vars).unwrap().data_root,
        PathBuf::from("/elsewhere")
    );
}

#[test]
fn a_given_token_table_is_the_source_even_with_a_home() {
    let vars = env(&[("ENGRAM_HOME", "/h"), ("ENGRAM_TOKENS", VALID)]);
    let startup = resolve(&vars).unwrap();
    assert_eq!(startup.tokens, TokenSource::Inline(VALID.to_owned()));
    assert_eq!(startup.data_root, PathBuf::from("/h/data"));
}

// --- table six: ENGRAM_TOKENS given and parseable -------------------------

#[test]
fn given_parseable_and_no_file_uses_the_variable_and_writes_nothing() {
    let scratch = Scratch::new();
    let home = scratch.home();
    let vars = env(&[("ENGRAM_HOME", path_str(&home)), ("ENGRAM_TOKENS", VALID)]);
    let startup = resolve(&vars).unwrap();
    prepare(&startup).unwrap();
    let tokens = load_tokens(&startup.tokens).unwrap();
    assert_eq!(tokens.sole_secret().as_deref(), Some("given-secret"));
    assert!(!home.join("tokens.json").exists(), "no file is generated");
}

#[test]
fn given_parseable_and_a_parseable_file_uses_the_variable() {
    let scratch = Scratch::new();
    let home = scratch.home();
    write_tokens_file(&home, TWO);
    let vars = env(&[("ENGRAM_HOME", path_str(&home)), ("ENGRAM_TOKENS", VALID)]);
    let tokens = load_tokens(&resolve(&vars).unwrap().tokens).unwrap();
    assert_eq!(tokens.sole_secret().as_deref(), Some("given-secret"));
}

#[test]
fn given_parseable_and_a_broken_file_uses_the_variable() {
    let scratch = Scratch::new();
    let home = scratch.home();
    let file = write_tokens_file(&home, BROKEN);
    let vars = env(&[("ENGRAM_HOME", path_str(&home)), ("ENGRAM_TOKENS", VALID)]);
    let startup = resolve(&vars).unwrap();
    prepare(&startup).unwrap();
    let tokens = load_tokens(&startup.tokens).unwrap();
    assert_eq!(tokens.sole_secret().as_deref(), Some("given-secret"));
    assert_eq!(fs::read_to_string(file).unwrap(), BROKEN);
}

// --- table six: ENGRAM_TOKENS given but unparseable -----------------------

#[test]
fn given_unparseable_is_refused_whatever_the_file() {
    for file in [None, Some(VALID), Some(BROKEN)] {
        let scratch = Scratch::new();
        let home = scratch.home();
        if let Some(text) = file {
            write_tokens_file(&home, text);
        }
        let vars = env(&[("ENGRAM_HOME", path_str(&home)), ("ENGRAM_TOKENS", BROKEN)]);
        let error = load_tokens(&resolve(&vars).unwrap().tokens).unwrap_err();
        assert!(
            matches!(error, StartupError::BadTokens { .. }),
            "file {file:?}: {error:?}"
        );
        assert!(error.to_string().contains("ENGRAM_TOKENS"), "{error}");
        if file.is_none() {
            assert!(!home.join("tokens.json").exists(), "no file is generated");
        }
    }
}

// --- table six: ENGRAM_TOKENS not given -----------------------------------

#[test]
fn not_given_and_no_file_generates_one_owner_only_token() {
    let scratch = Scratch::new();
    let home = scratch.home();
    let vars = env(&[("ENGRAM_HOME", path_str(&home))]);
    let startup = resolve(&vars).unwrap();
    prepare(&startup).unwrap();
    let tokens = load_tokens(&startup.tokens).unwrap();
    let file = home.join("tokens.json");
    assert_eq!(mode_of(&file), 0o600, "the token file is owner-only");
    assert_eq!(mode_of(&home), 0o700, "the home is owner-only");
    assert!(startup.data_root.is_dir(), "the data directory exists");
    let table = tokens.table();
    let [owner] = table.entries() else {
        panic!("one identity is generated");
    };
    assert_eq!(owner.tenant, "default");
    assert_eq!(owner.principal, "owner");
    assert_eq!(owner.kind.0, engram_access::Kind::Human);
    assert_eq!(owner.grants.len(), 5, "every verb on the whole tenant");
    let secret = tokens.sole_secret().unwrap();
    assert_eq!(secret.len(), 36, "a hyphenated uuid: {}", secret.len());
    assert_eq!(secret.chars().nth(14), Some('4'), "version four");
    assert_eq!(secret, secret.to_lowercase());
    let leftovers: Vec<_> = fs::read_dir(&home)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != "tokens.json" && name != "data")
        .collect();
    assert!(
        leftovers.is_empty(),
        "no temporary file is left: {leftovers:?}"
    );
}

#[test]
fn not_given_and_a_parseable_file_uses_the_file_unchanged() {
    let scratch = Scratch::new();
    let home = scratch.home();
    let file = write_tokens_file(&home, TWO);
    let vars = env(&[("ENGRAM_HOME", path_str(&home))]);
    let tokens = load_tokens(&resolve(&vars).unwrap().tokens).unwrap();
    assert_eq!(tokens.table().entries().len(), 2);
    assert_eq!(fs::read_to_string(file).unwrap(), TWO);
}

#[test]
fn not_given_and_a_broken_file_is_refused_and_not_overwritten() {
    let scratch = Scratch::new();
    let home = scratch.home();
    let file = write_tokens_file(&home, BROKEN);
    let vars = env(&[("ENGRAM_HOME", path_str(&home))]);
    let error = load_tokens(&resolve(&vars).unwrap().tokens).unwrap_err();
    assert!(matches!(error, StartupError::BadTokens { .. }), "{error:?}");
    assert!(error.to_string().contains("tokens.json"), "{error}");
    assert_eq!(fs::read_to_string(file).unwrap(), BROKEN, "bytes unchanged");
}

#[test]
fn a_second_start_reuses_the_generated_token() {
    let scratch = Scratch::new();
    let home = scratch.home();
    let vars = env(&[("ENGRAM_HOME", path_str(&home))]);
    let source = resolve(&vars).unwrap().tokens;
    let first = owner_token(&source).unwrap();
    let second = owner_token(&source).unwrap();
    assert_eq!(first, second);
}

#[test]
fn concurrent_first_starts_agree_on_one_token() {
    for _ in 0..20 {
        let scratch = Scratch::new();
        let home = scratch.home();
        let source = TokenSource::File(home.join("tokens.json"));
        let secrets: Vec<String> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| owner_token(&source).unwrap()))
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        assert!(
            secrets.iter().all(|secret| secret == &secrets[0]),
            "every racer reads the winner's token"
        );
        let names: Vec<_> = fs::read_dir(&home)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec!["tokens.json"], "one file, no leftovers");
    }
}

// --- the `token` subcommand -----------------------------------------------

#[test]
fn token_refuses_when_the_table_comes_from_the_environment() {
    let vars = env(&[("ENGRAM_HOME", "/h"), ("ENGRAM_TOKENS", VALID)]);
    let error = owner_token(&resolve(&vars).unwrap().tokens).unwrap_err();
    assert!(
        matches!(error, StartupError::TokensFromEnvironment),
        "{error:?}"
    );
    assert!(!error.to_string().contains("given-secret"), "{error}");
}

#[test]
fn token_prints_the_only_token_in_the_file() {
    let scratch = Scratch::new();
    let home = scratch.home();
    let one = r#"{"tokens":{"only-one":{"tenant":"default","subject":"x","verbs":["read"]}}}"#;
    write_tokens_file(&home, one);
    let source = TokenSource::File(home.join("tokens.json"));
    assert_eq!(owner_token(&source).unwrap(), "only-one");
}

#[test]
fn token_refuses_a_file_with_more_than_one_token() {
    let scratch = Scratch::new();
    let home = scratch.home();
    write_tokens_file(&home, TWO);
    let error = owner_token(&TokenSource::File(home.join("tokens.json"))).unwrap_err();
    assert!(
        matches!(error, StartupError::NotOneToken { count: 2 }),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(
        !message.contains("secret-"),
        "no secret in the message: {message}"
    );
}

#[test]
fn token_generates_the_file_when_it_is_missing() {
    let scratch = Scratch::new();
    let home = scratch.home();
    let source = TokenSource::File(home.join("tokens.json"));
    let secret = owner_token(&source).unwrap();
    assert_eq!(mode_of(&home.join("tokens.json")), 0o600);
    assert_eq!(
        load_tokens(&source).unwrap().sole_secret().as_deref(),
        Some(secret.as_str())
    );
}

#[test]
fn token_refuses_a_broken_file_and_leaves_it() {
    let scratch = Scratch::new();
    let home = scratch.home();
    let file = write_tokens_file(&home, BROKEN);
    let error = owner_token(&TokenSource::File(file.clone())).unwrap_err();
    assert!(matches!(error, StartupError::BadTokens { .. }), "{error:?}");
    assert_eq!(fs::read_to_string(file).unwrap(), BROKEN);
}

// --- what the daemon shows about itself ----------------------------------

#[test]
fn the_process_environment_is_read_as_it_is() {
    let path = std::env::var("PATH").unwrap();
    assert_eq!(ProcessEnv.var("PATH"), Some(OsString::from(path)));
    let unset = format!("ENGRAM_TEST_UNSET_{}", UuidIds.item_id().replace('-', "_"));
    assert_eq!(ProcessEnv.var(&unset), None);
}

#[test]
fn the_origin_line_names_the_home_or_the_environment() {
    let startup = resolve(&env(&[("ENGRAM_HOME", "/h")])).unwrap();
    assert_eq!(startup.origin(), "HOME /h");
    let explicit = resolve(&env(&[
        ("ENGRAM_DATA_ROOT", "/d"),
        ("ENGRAM_TOKENS", VALID),
    ]))
    .unwrap();
    assert_eq!(explicit.origin(), "CONFIGURED BY ENVIRONMENT");
}

#[test]
fn an_inline_table_renders_without_its_secrets() {
    let rendered = format!("{:?}", TokenSource::Inline(VALID.to_owned()));
    assert_eq!(rendered, format!("Inline({} bytes)", VALID.len()));
    assert!(!rendered.contains("given-secret"), "{rendered}");
}

#[test]
fn an_unwritable_home_is_refused_naming_the_token_file() {
    let scratch = Scratch::new();
    let home = scratch.home();
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o500)).unwrap();
    let file = home.join("tokens.json");
    let error = load_tokens(&TokenSource::File(file.clone())).unwrap_err();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        matches!(&error, StartupError::Io { path, .. } if path == &file),
        "{error:?}"
    );
    assert!(!file.exists(), "nothing was placed");
}

// --- values that are not UTF-8 ---------------------------------------------

/// An environment whose values are raw bytes, as a process environment's are.
struct Raw(BTreeMap<&'static str, OsString>);

impl Env for Raw {
    fn var(&self, name: &str) -> Option<OsString> {
        self.0.get(name).cloned()
    }
}

#[test]
fn a_home_that_is_not_utf8_is_used_byte_for_byte() {
    let home = OsString::from_vec(b"/tmp/engram-\xff-home".to_vec());
    let raw = Raw(BTreeMap::from([("ENGRAM_HOME", home.clone())]));
    let startup = resolve(&raw).unwrap();
    assert_eq!(startup.home, Some(PathBuf::from(&home)));
    assert_eq!(startup.data_root, PathBuf::from(&home).join("data"));
}

#[test]
fn a_token_table_that_is_not_utf8_is_refused_by_name() {
    let raw = Raw(BTreeMap::from([
        ("ENGRAM_HOME", OsString::from("/h")),
        ("ENGRAM_TOKENS", OsString::from_vec(b"{\xff}".to_vec())),
    ]));
    let error = resolve(&raw).unwrap_err();
    assert!(matches!(error, StartupError::BadTokens { .. }), "{error:?}");
    assert!(error.to_string().contains("ENGRAM_TOKENS"), "{error}");
}

#[test]
fn an_io_failure_keeps_its_cause() {
    let scratch = Scratch::new();
    let home = scratch.home();
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o500)).unwrap();
    let error = load_tokens(&TokenSource::File(home.join("tokens.json"))).unwrap_err();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let cause = std::error::Error::source(&error).expect("an io failure names its cause");
    assert!(
        cause.downcast_ref::<std::io::Error>().is_some(),
        "{cause:?}"
    );
}

// --- engramd identity issue | revoke | list ------------------------------

fn bearer(secret: &str) -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        format!("Bearer {secret}").parse().unwrap(),
    );
    headers
}

/// C2: an identity issued into the file authenticates with the secret
/// printed once; the earlier entries are kept, in the current shape; the
/// file stays owner-only; revoking it takes it out; list shows no secret.
#[test]
fn an_issued_identity_authenticates_and_a_revoked_one_does_not() {
    let scratch = Scratch::new();
    let home = scratch.home();
    let file = write_tokens_file(&home, TWO);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let source = TokenSource::File(file.clone());
    let issue = Issue {
        name: "helper".into(),
        tenant: "default".into(),
        principal: "helper-agent".into(),
        kind: "agent".into(),
        groups: vec!["team".into()],
        on_behalf_of: Some("a".into()),
        on_behalf_of_groups: Vec::new(),
        grants: vec![GrantEntry {
            scope: ScopeEntry::Prefix(PrefixScope {
                domain: "default".into(),
                prefix: "notes/".into(),
            }),
            verb: VerbName(engram_access::Verb::Write),
        }],
    };
    let secret = issue_identity(&source, issue.clone()).unwrap();
    assert_eq!(mode_of(&file), 0o600, "the rewritten file is owner-only");
    let tokens = load_tokens(&source).unwrap();
    assert_eq!(
        tokens.table().entries().len(),
        3,
        "the two earlier entries are kept"
    );
    let helper = tokens.authenticate(&bearer(&secret)).unwrap();
    assert_eq!(helper.identity.kind, engram_access::Kind::Agent);
    assert_eq!(helper.identity.on_behalf_of.unwrap().name, "a");
    assert!(
        tokens.authenticate(&bearer("secret-alpha")).is_ok(),
        "an earlier token still works"
    );

    assert!(
        issue_identity(&source, issue)
            .unwrap_err()
            .to_string()
            .contains("already exists")
    );
    let listed = list_identities(&source).unwrap();
    assert_eq!(listed.len(), 3);
    assert!(
        listed
            .iter()
            .all(|line| !line.contains(&secret) && !line.contains("secret-alpha"))
    );
    assert!(
        listed
            .iter()
            .any(|line| line.starts_with("helper\tdefault\thelper-agent\tagent\tfor a"))
    );

    revoke_identity(&source, "helper").unwrap();
    let tokens = load_tokens(&source).unwrap();
    assert!(tokens.authenticate(&bearer(&secret)).is_err());
    assert!(
        revoke_identity(&source, "helper")
            .unwrap_err()
            .to_string()
            .contains("no identity")
    );
}

#[test]
fn identities_from_the_environment_cannot_be_changed() {
    let source = TokenSource::Inline(VALID.to_owned());
    let issue = Issue {
        name: "x".into(),
        tenant: "t".into(),
        principal: "p".into(),
        kind: "human".into(),
        ..Issue::default()
    };
    assert!(matches!(
        issue_identity(&source, issue),
        Err(StartupError::TokensFromEnvironment)
    ));
    assert!(matches!(
        revoke_identity(&source, "x"),
        Err(StartupError::TokensFromEnvironment)
    ));
    assert_eq!(list_identities(&source).unwrap().len(), 1);
}

#[test]
fn upload_grace_reads_default_trimmed_value_and_refuses_bad_input() {
    let empty = BTreeMap::new();
    assert_eq!(
        engramd::home::upload_grace(&empty).unwrap(),
        std::time::Duration::from_hours(24)
    );
    let set = BTreeMap::from([("ENGRAM_UPLOAD_SECONDS".to_owned(), " 90 ".to_owned())]);
    assert_eq!(
        engramd::home::upload_grace(&set).unwrap(),
        std::time::Duration::from_secs(90)
    );
    let bad = BTreeMap::from([("ENGRAM_UPLOAD_SECONDS".to_owned(), "abc".to_owned())]);
    assert!(engramd::home::upload_grace(&bad).is_err());
}
