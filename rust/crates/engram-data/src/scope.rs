//! What one read may see.
//!
//! A read is built one [`ReadScope`] from the caller and the grants in
//! force in the view it reads, and every read module asks it before it
//! returns, counts or pages anything: an item is seen when the caller may
//! `read` it at the address it has now. Paths are narrowed before they
//! are scanned, to the prefixes the caller's grants reach; each item found
//! is still asked about, because a boundary cuts holes a prefix does not
//! show. Nodes and edges are seen by their type. The system domain's
//! grants and boundaries are never seen by a general read.

use engram_access::{
    Address, Area, Decision, GrantSet, Identity, Missing, Scope, Target, Verb, Wanted, areas,
    decide, reach, reads_in,
};
use engram_contract::{ErrorCode, ItemId, Path};
use engram_kernel::reserved_name;

use crate::authorize::{Caller, in_force, no_grant};
use crate::keys;
use crate::ports::{Seen, StateError, StateView};
use crate::read::ReadError;
use crate::state::{self, ItemKind};
use crate::structure;

/// What one read may see: who asks, and the grants and boundaries in
/// force where it reads.
#[derive(Clone, Debug)]
pub struct ReadScope {
    identity: Identity,
    grants: GrantSet,
    /// The domain the read is in: every address it judges is there.
    domain: String,
    /// Whether the caller reads every path and every type of the domain,
    /// worked out once: such a read asks nothing per item.
    everything: bool,
}

/// The type name an item of a kind is judged under.
pub fn kind_name(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Text => "text",
        ItemKind::Media => "media",
    }
}

impl ReadScope {
    /// The scope of a read of `view` by `caller`.
    ///
    /// # Errors
    /// The view's grants cannot be read.
    pub async fn of(
        view: &dyn StateView,
        caller: &Caller,
        domain: &str,
    ) -> Result<Self, StateError> {
        Ok(Self::new(
            caller.identity.clone(),
            in_force(view, caller).await?,
            domain,
        ))
    }

    fn new(identity: Identity, grants: GrantSet, domain: &str) -> Self {
        let mut scope = Self {
            identity,
            grants,
            domain: domain.to_owned(),
            everything: false,
        };
        scope.everything = scope.sees_every_path(ItemKind::Text)
            && scope.sees_every_path(ItemKind::Media)
            && scope.decide(
                Verb::Read,
                Target::Scope(Scope::Domain(scope.domain.clone())),
            ) == Decision::Allowed;
        scope
    }

    /// The scope the deployment's grants alone give `caller`, before any
    /// grant is kept in the store.
    pub fn initial(caller: &Caller, domain: &str) -> Self {
        Self::new(
            caller.identity.clone(),
            GrantSet::new(caller.initial.iter().cloned(), []),
            domain,
        )
    }

    /// The domain the read is in.
    pub fn domain(&self) -> &str {
        &self.domain
    }

    /// Whether the caller reads anything in the read's domain: one who does
    /// not is told no more about it than about a domain that does not exist.
    pub fn reads_in_domain(&self) -> bool {
        reads_in(&self.identity, &self.domain, &self.grants)
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    fn decide(&self, verb: Verb, at: Target) -> Decision {
        decide(&self.identity, &Wanted::Act { verb, at }, &self.grants)
    }

    fn reads(&self, at: Target) -> Result<(), Missing> {
        match self.decide(Verb::Read, at) {
            Decision::Allowed => Ok(()),
            Decision::Refused(missing) => Err(missing),
        }
    }

    fn at_path(&self, kind: &str, path: &Path) -> Target {
        Target::Address(Address {
            domain: self.domain.clone(),
            type_name: kind.to_owned(),
            path: Some(path.as_str().to_owned()),
        })
    }

    /// Whether the text or media item of `kind` at `path` is seen.
    pub fn sees_item(&self, kind: ItemKind, path: &Path) -> bool {
        self.everything || self.reads(self.at_path(kind_name(kind), path)).is_ok()
    }

    /// Whether the nodes or edges of the declared type `type_name` are seen.
    /// A system type's never are.
    pub fn sees_type(&self, type_name: &str) -> bool {
        !reserved_name(type_name)
            && (self.everything
                || self
                    .reads(Target::Address(Address {
                        domain: self.domain.clone(),
                        type_name: type_name.to_owned(),
                        path: None,
                    }))
                    .is_ok())
    }

    /// Refuse a read that names `path` when the caller may read neither a
    /// text nor a media item there: the refusal does not depend on what is
    /// at the path.
    ///
    /// # Errors
    /// `no_grant`, saying whose grant falls short.
    pub fn admit_path(&self, path: &Path) -> Result<(), ReadError> {
        let text = self.reads(self.at_path("text", path));
        let media = self.reads(self.at_path("media", path));
        match (text, media) {
            (Ok(()), _) | (_, Ok(())) => Ok(()),
            (Err(missing), Err(_)) => Err(self.refusal(&missing)),
        }
    }

    /// Refuse a read of the item of `kind` at `path` that the caller may
    /// not read.
    ///
    /// # Errors
    /// `no_grant`, saying whose grant falls short.
    pub fn admit_item(&self, kind: ItemKind, path: &Path) -> Result<(), ReadError> {
        self.reads(self.at_path(kind_name(kind), path))
            .map_err(|missing| self.refusal(&missing))
    }

    /// Refuse a read that names a node by the declared type `type_name`.
    ///
    /// # Errors
    /// `no_grant`, saying whose grant falls short.
    pub fn admit_type(&self, type_name: &str) -> Result<(), ReadError> {
        if reserved_name(type_name) {
            return Err(ReadError::new(
                ErrorCode::TypeNotFound,
                format!("`{type_name}` is not a declared node type"),
            ));
        }
        self.reads(Target::Address(Address {
            domain: self.domain.clone(),
            type_name: type_name.to_owned(),
            path: None,
        }))
        .map_err(|missing| self.refusal(&missing))
    }

    fn refusal(&self, missing: &Missing) -> ReadError {
        ReadError::new(
            ErrorCode::NoGrant,
            no_grant(&self.identity, missing, &self.grants),
        )
    }

    /// The prefixes to scan for the paths under `requested` that may be
    /// seen, in path order, none under another.
    pub fn scan(&self, requested: &str) -> Vec<String> {
        reach(
            &self.identity,
            Verb::Read,
            &self.domain,
            &["text", "media"],
            &self.grants,
        )
        .within(requested)
    }

    /// The areas of the domain's paths where items of `kind` are seen: for
    /// each party that must be allowed, the areas its grants reach.
    pub fn areas(&self, kind: ItemKind) -> Vec<Vec<Area>> {
        areas(
            &self.identity,
            Verb::Read,
            &self.domain,
            kind_name(kind),
            &self.grants,
        )
    }

    /// Whether the item an identifier names is seen, at the address it has
    /// now: a text or media item by its path, a node or an edge by its
    /// type. An identifier that names nothing is seen: what a read answers
    /// for it is that it is not there.
    ///
    /// # Errors
    /// The view cannot be read.
    pub async fn sees(&self, view: &dyn StateView, item_id: &ItemId) -> Result<bool, StateError> {
        // An item of another domain is not in this read's.
        if let Some(entry) = state::item(view, item_id).await? {
            return Ok(entry.domain == self.domain && self.sees_item(entry.kind, &entry.path));
        }
        let Some(entry) = structure::entry(view, item_id).await? else {
            return Ok(true);
        };
        if entry.domain != self.domain {
            return Ok(false);
        }
        let schema = state::schema(view, &self.domain).await?;
        Ok(schema
            .types
            .iter()
            .find(|decl| decl.number == entry.type_number)
            .is_some_and(|decl| self.sees_type(&decl.name)))
    }

    /// Whether the caller sees every path of the domain where items of
    /// `kind` are: some grant of each party reaches all of it and no
    /// boundary stops it.
    fn sees_every_path(&self, kind: ItemKind) -> bool {
        whole(&self.areas(kind))
    }

    /// Whether the caller reads a current media item whose bytes have
    /// `digest`: whom the content endpoint gives those bytes to. A caller
    /// who sees every path is not asked which.
    ///
    /// # Errors
    /// The view cannot be read.
    pub async fn sees_media(&self, view: &dyn StateView, digest: &str) -> Result<bool, StateError> {
        // Bytes are kept once for every domain, so only a caller who reads
        // the whole tenant, with no boundary anywhere, is not asked which
        // item holds them.
        if !self.grants.has_boundaries()
            && self.decide(Verb::Read, Target::Scope(Scope::Tenant)) == Decision::Allowed
        {
            return Ok(true);
        }
        // The references to the digest name each item that holds it. An
        // item that was deleted keeps its reference and is not a holder a
        // reader may fetch the bytes through.
        let mut referenced = false;
        for (key, bytes) in state::scan_all(view, keys::refs_of_digest(digest)).await? {
            let Some((named, item_id)) = keys::refs_of(&key) else {
                continue;
            };
            if named != digest {
                continue;
            }
            referenced = true;
            let held: u64 = state::decode("refs count", &bytes)?;
            if held == 0 {
                continue;
            }
            let Some(entry) = state::item(view, &item_id).await? else {
                continue;
            };
            let holds = entry
                .media
                .as_ref()
                .is_some_and(|media| media.digest == digest);
            if holds
                && !entry.deleted
                && self
                    .in_domain(&entry.domain)
                    .sees_item(ItemKind::Media, &entry.path)
            {
                return Ok(true);
            }
        }
        if referenced {
            return Ok(false);
        }
        // State written before the references were kept has no reference to
        // read: an item's own entry is asked instead. This is the only path
        // that looks at every item, and only a digest no reference names
        // takes it.
        for (_, bytes) in state::scan_all(view, keys::items()).await? {
            let entry = state::item_entry(&bytes)?;
            let holds = entry
                .media
                .as_ref()
                .is_some_and(|media| media.digest == digest);
            if holds
                && !entry.deleted
                && self
                    .in_domain(&entry.domain)
                    .sees_item(ItemKind::Media, &entry.path)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The same caller and grants reading in `domain`.
    fn in_domain(&self, domain: &str) -> Self {
        Self::new(self.identity.clone(), self.grants.clone(), domain)
    }

    /// Where the caller sees, as a keyword search filters by it: nothing to
    /// filter when it sees every path.
    pub fn seen(&self, kind: ItemKind) -> Seen {
        let areas = self.areas(kind);
        if whole(&areas) {
            Seen::Everything
        } else {
            Seen::Parties(areas)
        }
    }

    /// Whether a read sees everything, and so need not ask about each item.
    pub fn sees_everything(&self) -> bool {
        self.everything
    }

    /// Whether the caller may share where `scope` reaches: whom the changes
    /// of a grant there are shown to.
    pub fn shares(&self, scope: Scope) -> bool {
        self.decide(Verb::Share, Target::Scope(scope)) == Decision::Allowed
    }

    /// Whether the caller may set or remove a boundary at `scope`: share
    /// there, judged from above the boundaries. Whom the changes of a
    /// boundary there are shown to.
    pub fn bounds(&self, scope: Scope) -> bool {
        let wanted = Wanted::Act {
            verb: Verb::Share,
            at: Target::Scope(scope),
        };
        decide(&self.identity, &wanted, &self.grants.without_boundaries()) == Decision::Allowed
    }
}

/// Whether the areas of every party cover the whole domain.
fn whole(parties: &[Vec<Area>]) -> bool {
    parties.iter().all(|party| {
        party
            .iter()
            .any(|area| area.prefix.is_empty() && area.except.is_empty())
    })
}
