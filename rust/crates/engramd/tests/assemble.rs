//! Where the composition comes from, and what a process opens for it.
//!
//! Property guarded: a deployment that names a composition gets that one or
//! does not start; one that names none gets the minimal composition; and
//! the process opens the backends the plan names and no others.

use std::collections::BTreeMap;
use std::path::PathBuf;

use engram_data::composition::{Capability, Composition};
use engram_data::ports::UploadLimits;
use engramd::assemble::{self, Source};
use engramd::home::{Startup, TokenSource};

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn startup(home: Option<&str>) -> Startup {
    Startup {
        data_root: PathBuf::from("/data"),
        tokens: TokenSource::Inline("{}".to_owned()),
        home: home.map(PathBuf::from),
    }
}

const SQLITE: &str = r#"{
    "backends": [{"name": "main", "kind": "sqlite", "path": "db/main.db"},
                 {"name": "files", "kind": "file"}],
    "roles": {"log": ["main"], "state": ["main"], "content": ["files"], "keys": ["main"]}
}"#;

/// `ENGRAM_COMPOSITION` names the file; without it a home's
/// `composition.json` is the place to look; without a home there is none.
/// An empty variable counts as unset.
#[test]
fn the_composition_comes_from_the_variable_then_the_home() {
    let named = env(&[("ENGRAM_COMPOSITION", "/etc/engram/composition.json")]);
    for home in [None, Some("/home/engram")] {
        assert_eq!(
            assemble::source(&named, &startup(home)),
            Source::Named(PathBuf::from("/etc/engram/composition.json"))
        );
    }
    for unset in [env(&[]), env(&[("ENGRAM_COMPOSITION", "")])] {
        assert_eq!(
            assemble::source(&unset, &startup(Some("/home/engram"))),
            Source::Home(PathBuf::from("/home/engram/composition.json"))
        );
        assert_eq!(assemble::source(&unset, &startup(None)), Source::Minimal);
    }
}

/// A named file must be there and must parse. A home without the file, and
/// a deployment that names none, get the minimal composition, with the
/// keyword side-band as the switch says. Falling back to the minimal
/// composition when a named file is missing turns this red.
#[test]
fn a_named_composition_is_read_or_the_start_fails() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("composition.json");
    let indexed = || Composition::minimal().with_keyword_index();
    let missing = assemble::load(&Source::Named(file.clone()), indexed()).unwrap_err();
    assert!(missing.contains("cannot read the composition"), "{missing}");

    for source in [Source::Home(file.clone()), Source::Minimal] {
        assert_eq!(assemble::load(&source, indexed()).unwrap(), indexed());
        assert_eq!(
            assemble::load(&source, Composition::minimal()).unwrap(),
            Composition::minimal()
        );
    }

    std::fs::write(&file, SQLITE).unwrap();
    for source in [Source::Named(file.clone()), Source::Home(file.clone())] {
        // The switch is an input of the minimal composition only.
        for otherwise in [indexed(), Composition::minimal()] {
            let read = assemble::load(&source, otherwise).unwrap();
            assert_eq!(read.roles.log, ["main"]);
            assert_eq!(read.roles.sideband, Vec::<String>::new());
        }
    }

    std::fs::write(&file, "{ not json").unwrap();
    for source in [Source::Named(file.clone()), Source::Home(file)] {
        let unreadable = assemble::load(&source, indexed()).unwrap_err();
        assert!(unreadable.contains("does not parse"), "{unreadable}");
    }
}

/// The process opens what the plan names: the SQLite backend's file at the
/// path its entry gives under the data root, once for both of its roles,
/// and nothing for a role the plan leaves out. A composition that is not
/// valid is refused with the rule.
#[test]
fn the_backends_the_plan_names_are_the_ones_opened() {
    let dir = tempfile::tempdir().unwrap();
    let composition: Composition = serde_json::from_str(SQLITE).unwrap();
    let plan = assemble::plan(&composition).unwrap();
    let assembled = assemble::assemble(plan, dir.path(), UploadLimits::default()).unwrap();
    assert!(
        dir.path().join("db/main.db").is_file(),
        "the database is where it was put"
    );
    assert!(assembled.content.is_some());
    assert!(assembled.keyword.is_none(), "no side-band was named");
    assert!(assembled.plan.provider(Capability::KeywordSearch).is_none());
    assert!(!dir.path().join("engram.db").exists());

    let minimal = assemble::plan(&Composition::minimal().with_keyword_index()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let assembled = assemble::assemble(minimal, dir.path(), UploadLimits::default()).unwrap();
    assert!(assembled.keyword.is_some());
    assert!(
        !dir.path().join("engram.db").exists(),
        "no database for a file composition"
    );

    let mut invalid = composition.clone();
    invalid.roles.state.clear();
    let refused = assemble::plan(&invalid).unwrap_err();
    assert!(
        refused.contains("not valid") && refused.contains("state role"),
        "{refused}"
    );
    // A composition that names no key role is refused by name: it is one
    // written before the key role, and it does not start.
    let mut without_keys = composition;
    without_keys.roles.keys.clear();
    let refused = assemble::plan(&without_keys).unwrap_err();
    assert!(
        refused.contains("not valid") && refused.contains("keys role"),
        "{refused}"
    );
}
