//! The file backend's own copy of the texts, as files a person can open.
//!
//! Under a tenant's directory, `files/<path>` holds the body of the text
//! item at `<path>`. It is a derived copy: it is folded from the log, record
//! by record, behind a watermark of its own; it can be removed and built
//! again; nothing reads from it. Media is not copied here.
//!
//! A path that cannot safely be a file name is not copied. The item is as
//! readable as any other; it is entered in `files.skipped.json` with the
//! reason. A file that was changed from outside is never taken for the
//! truth and never written over without being asked: the item's next write
//! leaves it alone and enters it in the same list, a check reports it, and
//! a rebuild, which is asked for by name, puts the log's text back.
//!
//! What the copy knows about itself is kept beside it in `files.meta/`:
//! the watermark, where each item's file is and what was written to it,
//! and which item owns each file name. Every step touches a handful of
//! small files, however many items there are.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use engram_data::keys::DEFAULT_DOMAIN;
use engram_data::record::{LogRecord, RecordedEffect, RecordedValue, Sha256Hex, sha256_hex};
use engram_data::revision::{Replay, Replayed};
use serde::{Deserialize, Serialize};

const FILES: &str = "files";
const META: &str = "files.meta";
const SKIPPED_LIST: &str = "files.skipped.json";

/// The longest file name a component of a path may become.
const MAX_NAME_BYTES: usize = 255;

/// Why an item's text is not in the copy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Unplaced {
    /// The path starts at the root of the file system.
    Absolute,
    /// A component of the path is `..`.
    ParentComponent,
    /// A component of the path is empty or `.`.
    EmptyComponent,
    /// A component of the path is longer than a file name may be.
    NameTooLong,
    /// A component of the path holds a control character.
    ControlCharacter,
    /// On a file system that does not tell upper from lower case, the path
    /// names the file of another item.
    CaseCollision { with: String },
    /// A file stands where the path needs a directory, or a directory where
    /// it needs a file: the path of another item.
    Obstructed,
    /// The file at the path is not what was last written to it.
    ChangedOutside,
}

impl std::fmt::Display for Unplaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absolute => f.write_str("the path is absolute"),
            Self::ParentComponent => f.write_str("the path has a `..` component"),
            Self::EmptyComponent => f.write_str("the path has an empty or `.` component"),
            Self::NameTooLong => f.write_str("a component is longer than a file name may be"),
            Self::ControlCharacter => f.write_str("a component holds a control character"),
            Self::CaseCollision { with } => write!(
                f,
                "it differs only in case from `{with}`, which this file system cannot keep apart"
            ),
            Self::Obstructed => {
                f.write_str("another item's file or directory stands where it would go")
            }
            Self::ChangedOutside => f.write_str(
                "the file was changed from outside; it is left as it is until a rebuild",
            ),
        }
    }
}

/// Where under `files/` the text at `path` goes, or why it has no place.
/// Decided from the path alone.
pub fn placement(path: &str) -> Result<PathBuf, Unplaced> {
    if path.starts_with('/') {
        return Err(Unplaced::Absolute);
    }
    let mut place = PathBuf::new();
    for component in path.split('/') {
        match component {
            "" | "." => return Err(Unplaced::EmptyComponent),
            ".." => return Err(Unplaced::ParentComponent),
            name if name.chars().any(char::is_control) => {
                return Err(Unplaced::ControlCharacter);
            }
            name if name.len() > MAX_NAME_BYTES => return Err(Unplaced::NameTooLong),
            name => place.push(name),
        }
    }
    Ok(place)
}

/// Whether a file system keeps apart names that differ only in case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    /// `A.md` and `a.md` are two files.
    Told,
    /// `A.md` and `a.md` are one file.
    Folded,
}

/// The name two paths share when the file system cannot keep them apart.
pub fn folded(path: &str, case: Case) -> String {
    match case {
        Case::Told => path.to_owned(),
        Case::Folded => path.to_lowercase(),
    }
}

/// An item whose text is not in the copy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skipped {
    pub path: String,
    pub item_id: String,
    #[serde(flatten)]
    pub why: Unplaced,
}

/// What a check of the copy against the log found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Drift {
    /// The log position the copy stands at.
    pub through: u64,
    /// Files whose bytes are not the text the log gives.
    pub changed: Vec<String>,
    /// Files the log gives that are not there.
    pub missing: Vec<String>,
    /// Files that are there and that the log does not give.
    pub unexpected: Vec<String>,
}

impl Drift {
    pub fn is_none(&self) -> bool {
        self.changed.is_empty() && self.missing.is_empty() && self.unexpected.is_empty()
    }
}

/// Where an item's text was last put, and what was written there.
#[derive(Debug, Serialize, Deserialize)]
struct Placed {
    path: String,
    /// SHA-256 of the body written; `None` when nothing was.
    wrote: Option<String>,
}

/// The item whose file a name is.
#[derive(Debug, Serialize, Deserialize)]
struct Owner {
    item_id: String,
    path: String,
}

/// What stands at a place, against what the copy wrote there.
enum Standing {
    Nothing,
    Ours,
    Other,
}

/// One tenant's copy, in the directory `base`.
#[derive(Debug)]
pub struct Mirror {
    base: PathBuf,
    case: Case,
    /// The domain whose texts the copy holds; records of other domains
    /// only move its mark on.
    domain: String,
    /// The log position the copy stands at.
    mark: AtomicU64,
}

fn key(name: &str) -> String {
    sha256_hex(name.as_bytes())
}

/// SHA-256 of a file's bytes, read a buffer at a time: a file somebody put
/// in the copy may be of any size.
fn digest_of(file: &Path) -> io::Result<String> {
    let mut file = fs::File::open(file)?;
    let mut hasher = Sha256Hex::default();
    let mut buffer = vec![0_u8; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(hasher.finish());
        }
        hasher.update(&buffer[..read]);
    }
}

fn absent_is_none<T>(read: io::Result<T>) -> io::Result<Option<T>> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

impl Mirror {
    /// Open the default domain's copy under `base`, asking the file system
    /// whether it tells upper from lower case.
    pub fn open(base: &Path) -> io::Result<Self> {
        Self::open_domain(base, DEFAULT_DOMAIN)
    }

    /// Open the copy of `domain`'s texts under `base`, as [`open`] does.
    ///
    /// [`open`]: Self::open
    pub fn open_domain(base: &Path, domain: &str) -> io::Result<Self> {
        let meta = base.join(META);
        fs::create_dir_all(&meta)?;
        let probe = meta.join("CaseProbe");
        fs::write(&probe, b"")?;
        let case = if meta.join("caseprobe").exists() {
            Case::Folded
        } else {
            Case::Told
        };
        fs::remove_file(&probe)?;
        Self::open_domain_as(base, domain, case)
    }

    /// Open the default domain's copy under `base`, treating names as the
    /// caller says.
    pub fn open_as(base: &Path, case: Case) -> io::Result<Self> {
        Self::open_domain_as(base, DEFAULT_DOMAIN, case)
    }

    /// Open the copy of `domain`'s texts under `base`, treating names as
    /// the caller says.
    pub fn open_domain_as(base: &Path, domain: &str, case: Case) -> io::Result<Self> {
        let mirror = Self {
            base: base.to_path_buf(),
            case,
            domain: domain.to_owned(),
            mark: AtomicU64::new(0),
        };
        mirror.make_dirs()?;
        let mark = absent_is_none(fs::read_to_string(mirror.meta("mark")))?
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0);
        mirror.mark.store(mark, Ordering::SeqCst);
        Ok(mirror)
    }

    fn make_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(self.base.join(FILES))?;
        for part in ["items", "names", "skipped", "tmp"] {
            fs::create_dir_all(self.meta(part))?;
        }
        Ok(())
    }

    fn meta(&self, part: &str) -> PathBuf {
        self.base.join(META).join(part)
    }

    fn files(&self) -> PathBuf {
        self.base.join(FILES)
    }

    /// Whether names that differ only in case are different files here.
    /// The domain whose texts the copy holds.
    pub fn domain(&self) -> &str {
        &self.domain
    }

    pub fn case(&self) -> Case {
        self.case
    }

    /// The log position the copy stands at; 0 for an empty one.
    pub fn mark(&self) -> u64 {
        self.mark.load(Ordering::SeqCst)
    }

    /// Remove the copy and everything it knows about itself.
    pub fn reset(&self) -> io::Result<()> {
        for part in [FILES, META] {
            absent_is_none(fs::remove_dir_all(self.base.join(part)))?;
        }
        absent_is_none(fs::remove_file(self.base.join(SKIPPED_LIST)))?;
        self.mark.store(0, Ordering::SeqCst);
        self.make_dirs()
    }

    /// Write `bytes` at `target` so the name never shows half of them.
    fn put(&self, target: &Path, bytes: &[u8]) -> io::Result<()> {
        let staging = self
            .meta("tmp")
            .join(uuid::Uuid::new_v4().simple().to_string());
        fs::write(&staging, bytes)?;
        fs::rename(&staging, target)
    }

    fn note<T: Serialize>(&self, part: &str, name: &str, value: &T) -> io::Result<()> {
        let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
        self.put(&self.meta(part).join(key(name)), &bytes)
    }

    /// What was noted under `name`; a note that does not parse counts as
    /// none, and a rebuild writes it again.
    fn noted<T: for<'a> Deserialize<'a>>(&self, part: &str, name: &str) -> io::Result<Option<T>> {
        let read = absent_is_none(fs::read(self.meta(part).join(key(name))))?;
        Ok(read.and_then(|bytes| serde_json::from_slice(&bytes).ok()))
    }

    /// Forget what was noted under `name`. Says whether there was a note.
    fn forget(&self, part: &str, name: &str) -> io::Result<bool> {
        Ok(absent_is_none(fs::remove_file(self.meta(part).join(key(name))))?.is_some())
    }

    /// Bring the copy from the record before `record` to `record`.
    /// `earlier` reads the record at a position of the log: a text version
    /// kept as a patch is read back whole through it.
    pub fn apply(
        &self,
        record: &LogRecord,
        earlier: &dyn Fn(u64) -> io::Result<LogRecord>,
    ) -> io::Result<()> {
        let effects: &[RecordedEffect] = if record.domain == self.domain {
            &record.effects
        } else {
            &[]
        };
        for effect in effects {
            match effect {
                RecordedEffect::PutNode {
                    item_id,
                    path,
                    value: RecordedValue::Text { body, .. },
                    ..
                } => self.put_text(item_id.as_str(), path.as_str(), body)?,
                RecordedEffect::PutNode {
                    item_id,
                    path,
                    version,
                    value: RecordedValue::TextPatch { .. },
                    ..
                } => {
                    let mut replay = Replay::of(item_id, version);
                    let mut read;
                    let mut holding = record;
                    let body = loop {
                        match replay.take(holding).map_err(io::Error::other)? {
                            Replayed::Whole { body, .. } => break body,
                            Replayed::Before(at) => {
                                read = earlier(at)?;
                                holding = &read;
                            }
                        }
                    };
                    self.put_text(item_id.as_str(), path.as_str(), &body)?;
                }
                // Media bytes live in the content store, once; a declared
                // type, a node and an edge are not texts. None has a file here.
                RecordedEffect::PutNode {
                    value: RecordedValue::Media { .. },
                    ..
                }
                | RecordedEffect::PutType { .. }
                | RecordedEffect::PutKeyedNode { .. }
                | RecordedEffect::PutEdge { .. }
                | RecordedEffect::DeleteStructure { .. } => {}
                RecordedEffect::DeleteNode { item_id, .. } => self.remove(item_id.as_str())?,
                RecordedEffect::Erase { item_id, .. } => self.erase(item_id.as_str())?,
            }
        }
        self.put(&self.meta("mark"), record.position.to_string().as_bytes())?;
        self.mark.store(record.position, Ordering::SeqCst);
        Ok(())
    }

    fn put_text(&self, item: &str, path: &str, body: &str) -> io::Result<()> {
        let before: Option<Placed> = self.noted("items", item)?;
        // An item that moved leaves its old place first.
        let here = match before {
            Some(placed) if placed.path == path => Some(placed),
            Some(elsewhere) => {
                self.leave(item, &elsewhere)?;
                None
            }
            None => None,
        };
        let last_wrote = here.and_then(|placed| placed.wrote);
        match self.place(item, path, body, last_wrote.as_deref())? {
            Ok(wrote) => {
                let placed = Placed {
                    path: path.to_owned(),
                    wrote: Some(wrote),
                };
                self.note("items", item, &placed)?;
                let owner = Owner {
                    item_id: item.to_owned(),
                    path: path.to_owned(),
                };
                self.note("names", &folded(path, self.case), &owner)?;
                self.unskip(item)
            }
            Err(why) => {
                // What was last written stays on record: the file is left
                // alone for as long as it is not that.
                let placed = Placed {
                    path: path.to_owned(),
                    wrote: last_wrote,
                };
                self.note("items", item, &placed)?;
                self.skip(item, path, why)
            }
        }
    }

    /// Write `body` where `path` goes, when it may go there. Gives the
    /// digest of what was written.
    fn place(
        &self,
        item: &str,
        path: &str,
        body: &str,
        last_wrote: Option<&str>,
    ) -> io::Result<Result<String, Unplaced>> {
        let place = match placement(path) {
            Ok(place) => place,
            Err(why) => return Ok(Err(why)),
        };
        let owner: Option<Owner> = self.noted("names", &folded(path, self.case))?;
        if let Some(owner) = owner
            && owner.item_id != item
            && owner.path != path
        {
            return Ok(Err(Unplaced::CaseCollision { with: owner.path }));
        }
        let target = self.files().join(&place);
        let mut above = place.parent();
        while let Some(directory) = above.filter(|directory| !directory.as_os_str().is_empty()) {
            let standing = absent_is_none(fs::metadata(self.files().join(directory)))?;
            if standing.is_some_and(|metadata| !metadata.is_dir()) {
                return Ok(Err(Unplaced::Obstructed));
            }
            above = directory.parent();
        }
        if absent_is_none(fs::metadata(&target))?.is_some_and(|metadata| metadata.is_dir()) {
            return Ok(Err(Unplaced::Obstructed));
        }
        let wrote = sha256_hex(body.as_bytes());
        // A file is replaced only when it is what was last written here, or
        // already what is being written: a step that is repeated after a
        // stop half way finds the latter.
        let ours = [last_wrote, Some(wrote.as_str())];
        if matches!(Self::standing(&target, &ours)?, Standing::Other) {
            return Ok(Err(Unplaced::ChangedOutside));
        }
        if let Some(directory) = target.parent() {
            fs::create_dir_all(directory)?;
        }
        self.put(&target, body.as_bytes())?;
        Ok(Ok(wrote))
    }

    /// Whether the file at `target` is one of the bodies the copy knows.
    fn standing(target: &Path, ours: &[Option<&str>]) -> io::Result<Standing> {
        let Some(digest) = absent_is_none(digest_of(target))? else {
            return Ok(Standing::Nothing);
        };
        Ok(if ours.contains(&Some(digest.as_str())) {
            Standing::Ours
        } else {
            Standing::Other
        })
    }

    /// Take an item's file away from where it was put. A file that is not
    /// what was written there is somebody else's now, and stays.
    fn leave(&self, item: &str, placed: &Placed) -> io::Result<()> {
        if let (Some(wrote), Ok(place)) = (&placed.wrote, placement(&placed.path)) {
            let target = self.files().join(&place);
            if matches!(
                Self::standing(&target, &[Some(wrote.as_str())])?,
                Standing::Ours
            ) {
                fs::remove_file(&target)?;
                // Directories the file leaves empty go with it.
                let mut above = place.parent();
                while let Some(directory) =
                    above.filter(|directory| !directory.as_os_str().is_empty())
                {
                    if fs::remove_dir(self.files().join(directory)).is_err() {
                        break;
                    }
                    above = directory.parent();
                }
            }
        }
        let name = folded(&placed.path, self.case);
        let owner: Option<Owner> = self.noted("names", &name)?;
        if owner.is_some_and(|owner| owner.item_id == item) {
            self.forget("names", &name)?;
        }
        self.unskip(item)
    }

    fn remove(&self, item: &str) -> io::Result<()> {
        let placed: Option<Placed> = self.noted("items", item)?;
        if let Some(placed) = placed {
            self.leave(item, &placed)?;
            self.forget("items", item)?;
        }
        Ok(())
    }

    /// Take an erased item's file and every note of it away. Unlike a
    /// delete, which keeps a tombstone and leaves a file someone else
    /// changed, nothing of the item may stand in the copy: the file goes
    /// whatever its bytes are.
    fn erase(&self, item: &str) -> io::Result<()> {
        let placed: Option<Placed> = self.noted("items", item)?;
        if let Some(placed) = placed {
            if let Ok(place) = placement(&placed.path) {
                let target = self.files().join(&place);
                if absent_is_none(fs::metadata(&target))?.is_some() {
                    fs::remove_file(&target)?;
                }
                let mut above = place.parent();
                while let Some(directory) =
                    above.filter(|directory| !directory.as_os_str().is_empty())
                {
                    if fs::remove_dir(self.files().join(directory)).is_err() {
                        break;
                    }
                    above = directory.parent();
                }
            }
            let name = folded(&placed.path, self.case);
            let owner: Option<Owner> = self.noted("names", &name)?;
            if owner.is_some_and(|owner| owner.item_id == item) {
                self.forget("names", &name)?;
            }
            self.forget("items", item)?;
        }
        self.unskip(item)
    }

    fn skip(&self, item: &str, path: &str, why: Unplaced) -> io::Result<()> {
        let skipped = Skipped {
            path: path.to_owned(),
            item_id: item.to_owned(),
            why,
        };
        self.note("skipped", item, &skipped)?;
        self.write_skipped_list()
    }

    fn unskip(&self, item: &str) -> io::Result<()> {
        if self.forget("skipped", item)? {
            self.write_skipped_list()?;
        }
        Ok(())
    }

    /// The items whose text is not in the copy, by path.
    pub fn skipped(&self) -> io::Result<Vec<Skipped>> {
        let mut skipped = Vec::new();
        for entry in fs::read_dir(self.meta("skipped"))? {
            let bytes = fs::read(entry?.path())?;
            if let Ok(one) = serde_json::from_slice::<Skipped>(&bytes) {
                skipped.push(one);
            }
        }
        skipped.sort_by(|a, b| (&a.path, &a.item_id).cmp(&(&b.path, &b.item_id)));
        Ok(skipped)
    }

    /// The list a person reads: rewritten whenever it changes, which is
    /// when an item is skipped or stops being.
    fn write_skipped_list(&self) -> io::Result<()> {
        let list = serde_json::to_vec_pretty(&self.skipped()?).map_err(io::Error::other)?;
        self.put(&self.base.join(SKIPPED_LIST), &list)
    }

    /// Every file in the copy, by its path under `files/`, with its bytes'
    /// digest.
    pub fn listing(&self) -> io::Result<BTreeMap<String, String>> {
        let mut found = BTreeMap::new();
        let mut pending = vec![PathBuf::new()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(self.files().join(&directory))? {
                let entry = entry?;
                let inside = directory.join(entry.file_name());
                if entry.file_type()?.is_dir() {
                    pending.push(inside);
                } else {
                    let name = inside.to_string_lossy().into_owned();
                    found.insert(name, digest_of(&entry.path())?);
                }
            }
        }
        Ok(found)
    }

    /// Compare this copy with `expected`, a copy folded from the same log
    /// to the same position that nobody touched.
    pub fn drift_from(&self, expected: &Self) -> io::Result<Drift> {
        let (here, wanted) = (self.listing()?, expected.listing()?);
        let mut drift = Drift {
            through: self.mark(),
            ..Drift::default()
        };
        for (name, digest) in &wanted {
            match here.get(name) {
                None => drift.missing.push(name.clone()),
                Some(found) if found != digest => drift.changed.push(name.clone()),
                Some(_) => {}
            }
        }
        drift.unexpected = here
            .keys()
            .filter(|name| !wanted.contains_key(*name))
            .cloned()
            .collect();
        Ok(drift)
    }
}
