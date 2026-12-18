//! The writer: one task per tenant that makes every commit.
//!
//! A request does not commit; it hands its batch to the tenant's writer and
//! waits for the answer. The writer takes what is queued, up to one group,
//! and commits the group as one: each batch is settled in turn against the
//! current state with the group's earlier writes laid over it, all the
//! records are appended at once, all their writes are applied at once with
//! the new watermark, and only then is anyone answered. The append is the
//! commit point. A caller that stops waiting changes nothing: its batch is
//! committed all the same, and asking again under the same operation id
//! gets the receipt.
//!
//! The writer holds the tenant's lease on the log and looks after it between
//! groups: it renews the lease it holds, and asks for the tenant when it
//! holds none, so a tenant whose writer is gone is taken over without
//! anyone having to write first. Without the lease every batch is refused
//! as `not_writer`. Whether a writer still is the writer is never decided
//! by its own clock: the log checks the lease in the append itself.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use engram_contract::{
    ErrorCode, ItemId, OperationId, Position, SubmitResult, TenantId, Warning, WarningCode,
};
use engram_kernel::constraint::Covenant;
use engram_kernel::policy::Policy;
use engram_kernel::{ActiveModel, Batch, SYSTEM_DOMAIN};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::authorize::Caller;
use crate::commit::{Accepted, Answer, Asked, Deciding, IdSource, Landed, Settled};
use crate::domain;
use crate::fold::{self, catch_up};
use crate::keyring::{Keyring, KeyringError};
use crate::model::{self, Based};
use crate::offset;
use crate::overlay::Overlay;
use crate::ports::{
    AcquireError, ContentStore, KeySubject, Lease, LogError, LogStore, StateError, StateStore,
    StateView, Write,
};
use crate::project::Projector;
use crate::record::{LogRecord, RecordedEffect};
use crate::seal::{BlockingOpener, prepare};

/// The bounds a writer keeps.
#[derive(Clone, Copy, Debug)]
pub struct WriterLimits {
    /// The most batches committed together.
    pub group: usize,
    /// The most batches waiting for the writer.
    pub queue: usize,
    /// How long a batch waits for room in a full queue before it is refused
    /// as `writer_busy`.
    pub wait: Duration,
    /// How long a lease lasts when it is not renewed.
    pub lease: Duration,
    /// How often the writer looks after its lease between groups: renews
    /// the one it holds, asks for the tenant when it holds none.
    pub renew: Duration,
}

impl Default for WriterLimits {
    fn default() -> Self {
        Self {
            group: 64,
            queue: 1024,
            wait: Duration::from_secs(5),
            lease: Duration::from_secs(10),
            renew: Duration::from_secs(3),
        }
    }
}

/// The storage roles a writer commits through.
#[derive(Clone)]
pub struct Stores {
    pub log: Arc<dyn LogStore>,
    pub states: Arc<dyn StateStore>,
    /// The content role, when the composition has one. Without it a batch
    /// that registers media is refused by name.
    pub content: Option<Arc<dyn ContentStore>>,
    /// The keyword side-band, advanced after each group when there is one.
    pub projector: Option<Arc<Projector>>,
    /// Where every key is taken from.
    pub keyring: Arc<Keyring>,
}

// The ports are trait objects with no Debug of their own.
impl std::fmt::Debug for Stores {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stores")
            .field("projector", &self.projector.is_some())
            .finish_non_exhaustive()
    }
}

/// Why a writer did not start.
#[derive(Debug)]
pub enum StartError {
    /// The log could not be read or mended.
    Log(LogError),
    /// The tenant's key could not be made or unwrapped.
    Keys(KeyringError),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Log(error) => write!(f, "the log cannot be used: {error:?}"),
            Self::Keys(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for StartError {}

/// One tenant's writer, as a request sees it: a queue to hand a batch to.
pub struct Writer {
    queue: mpsc::Sender<Message>,
    /// The position the last group this writer committed ends at. A read
    /// that waits for a change watches it.
    landed: watch::Receiver<u64>,
    /// Whether the task holds the tenant's lease, as of its last group.
    holds_lease: Arc<AtomicBool>,
    wait: Duration,
    model: ActiveModel,
    ids: Arc<dyn IdSource>,
}

// The id source is a trait object with no Debug of its own.
impl std::fmt::Debug for Writer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writer").finish_non_exhaustive()
    }
}

enum Message {
    Batch(Box<Job>),
    /// Give the lease up and refuse every batch from here on.
    Stop(oneshot::Sender<()>),
}

/// The domain a batch is judged in: a domain of the tenant, by name, or
/// the system domain, where grants, inheritance boundaries and the
/// tenant's domains are kept.
#[derive(Clone)]
enum JudgedIn {
    /// A domain of the tenant. A governing batch changes the domain's
    /// definition: it alone may write the domain's covenant and changesets,
    /// and, when it says what it was based on, is answered `stale` unless
    /// the definition still stands there.
    Domain {
        name: String,
        writes: Writes,
    },
    System,
}

/// What a batch judged in a domain writes.
#[derive(Clone, Copy)]
enum Writes {
    /// Items, nodes, edges and declarations of types.
    Content,
    /// The domain's definition, judged against the one it was based on when
    /// it says.
    Definition(Option<Based>),
}

struct Job {
    operation: Option<OperationId>,
    batch: Batch,
    caller: Caller,
    judged_in: JudgedIn,
    answer: oneshot::Sender<Answer>,
}

fn not_servable(code: ErrorCode, message: impl Into<String>) -> Answer {
    Answer::NotServable {
        code,
        message: message.into(),
    }
}

impl Writer {
    /// Start the tenant's writer on the running runtime.
    ///
    /// It asks for the tenant's lease at once, so a log that was left
    /// mid-append is mended before anything is served. A tenant another
    /// writer holds is not an error: this writer refuses batches as
    /// `not_writer` and asks again when one comes. A log that cannot be
    /// mended is an error, and no writer is started over it. A writer that
    /// holds the lease makes sure of the tenant's key: one it cannot unwrap
    /// is an error too, so a deployment without its master key is not
    /// served.
    pub async fn start(
        tenant: TenantId,
        stores: Stores,
        model: ActiveModel,
        ids: Arc<dyn IdSource>,
        limits: WriterLimits,
    ) -> Result<Self, StartError> {
        let (queue, inbox) = mpsc::channel(limits.queue.max(1));
        let (landed, watched) = watch::channel(0);
        let mut task = Task {
            tenant,
            stores,
            model: model.clone(),
            limits,
            holder: format!("{}-{}", std::process::id(), uuid::Uuid::new_v4()),
            lease: None,
            holds_lease: Arc::new(AtomicBool::new(false)),
            landed,
            stopped: false,
            covenants: std::sync::Mutex::new(std::collections::HashMap::new()),
        };
        let holds_lease = Arc::clone(&task.holds_lease);
        // A log that keeps a copy of what records hold opens them with the
        // keys this writer seals with; it does so before the lease, which
        // brings that copy up to the log.
        task.stores
            .log
            .open_records_with(Arc::new(BlockingOpener::new(Arc::clone(
                &task.stores.keyring,
            ))));
        match task.acquire().await {
            Ok(()) => {
                task.stores
                    .keyring
                    .ensure_tenant_key(&task.tenant)
                    .await
                    .map_err(StartError::Keys)?;
            }
            Err(AcquireError::Held { .. }) => {}
            Err(AcquireError::Log(error)) => return Err(StartError::Log(error)),
        }
        tokio::spawn(task.run(inbox));
        Ok(Self {
            queue,
            landed: watched,
            holds_lease,
            wait: limits.wait,
            model,
            ids,
        })
    }

    /// A watch on the position this writer's last committed group ends at.
    /// Take it before reading: a group that lands after the watch was taken
    /// is seen as a change, so a reader that then waits is not left asleep.
    pub fn landed(&self) -> watch::Receiver<u64> {
        let mut watched = self.landed.clone();
        watched.mark_unchanged();
        watched
    }

    pub fn model(&self) -> &ActiveModel {
        &self.model
    }

    pub fn mint_item_id(&self) -> String {
        self.ids.item_id()
    }

    /// Whether this process is the tenant's writer, as far as it knows: it
    /// was granted the lease and has not since been refused under it. A
    /// writer that was taken over learns so at its next append.
    pub fn holds_lease(&self) -> bool {
        self.holds_lease.load(Ordering::SeqCst)
    }

    /// Submit a batch that writes one item and wait for its answer in the
    /// shape the item tools give.
    pub async fn submit(
        &self,
        operation: Option<OperationId>,
        batch: &Batch,
        caller: &Caller,
    ) -> SubmitResult {
        self.settle(operation, batch, caller).await.into()
    }

    /// Commit one batch for `caller`, or say why not. The answer comes once
    /// the batch's group is durable; dropping this future does not take the
    /// batch back. What the batch would change must be within the caller's
    /// grants as they stand at the batch's place in the commit order.
    pub async fn settle(
        &self,
        operation: Option<OperationId>,
        batch: &Batch,
        caller: &Caller,
    ) -> Answer {
        let name = self.model.domain.clone();
        self.enqueue(
            operation,
            batch,
            caller,
            JudgedIn::Domain {
                name,
                writes: Writes::Content,
            },
        )
        .await
    }

    /// Commit one batch in the domain `domain` for `caller`, as [`settle`]
    /// does in the default one. A domain the tenant does not have is
    /// answered `domain_not_found`.
    ///
    /// [`settle`]: Self::settle
    pub async fn settle_in(
        &self,
        domain: &str,
        operation: Option<OperationId>,
        batch: &Batch,
        caller: &Caller,
    ) -> Answer {
        self.enqueue(
            operation,
            batch,
            caller,
            JudgedIn::Domain {
                name: domain.to_owned(),
                writes: Writes::Content,
            },
        )
        .await
    }

    /// Commit one batch that changes the definition of the domain `domain`
    /// for `caller`: the only kind of batch that writes the domain's
    /// covenant and changesets. With `based`, it is answered `stale` unless
    /// the domain's schema and covenant versions are still those at its
    /// place in the commit order.
    pub(crate) async fn govern_in(
        &self,
        domain: &str,
        based: Option<Based>,
        batch: &Batch,
        caller: &Caller,
    ) -> Answer {
        self.enqueue(
            None,
            batch,
            caller,
            JudgedIn::Domain {
                name: domain.to_owned(),
                writes: Writes::Definition(based),
            },
        )
        .await
    }

    /// Commit one batch of the system domain for `caller`: grants and
    /// inheritance boundaries, kept as its nodes.
    pub async fn govern(
        &self,
        operation: Option<OperationId>,
        batch: &Batch,
        caller: &Caller,
    ) -> Answer {
        self.enqueue(operation, batch, caller, JudgedIn::System)
            .await
    }

    async fn enqueue(
        &self,
        operation: Option<OperationId>,
        batch: &Batch,
        caller: &Caller,
        judged_in: JudgedIn,
    ) -> Answer {
        if batch.envelopes.is_empty() {
            return not_servable(
                ErrorCode::InvalidRequest,
                "a batch carries at least one envelope",
            );
        }
        let (answer, answered) = oneshot::channel();
        let job = Message::Batch(Box::new(Job {
            operation,
            batch: batch.clone(),
            caller: caller.clone(),
            judged_in,
            answer,
        }));
        let gone = || not_servable(ErrorCode::Internal, "the tenant's writer is not running");
        match self.queue.try_send(job) {
            Ok(()) => {}
            Err(TrySendError::Closed(_)) => return gone(),
            Err(TrySendError::Full(job)) => {
                match tokio::time::timeout(self.wait, self.queue.send(job)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return gone(),
                    Err(_) => {
                        return not_servable(
                            ErrorCode::WriterBusy,
                            format!(
                                "the writer's queue stayed full for {} ms",
                                self.wait.as_millis()
                            ),
                        );
                    }
                }
            }
        }
        answered.await.unwrap_or_else(|_| gone())
    }

    /// Give the tenant's lease up. Batches already queued are committed
    /// first; every batch after this is refused as `not_writer`.
    pub async fn shutdown(&self) {
        let (done, stopped) = oneshot::channel();
        if self.queue.send(Message::Stop(done)).await.is_ok() {
            let _ = stopped.await;
        }
    }
}

/// The task behind a [`Writer`]: the only place a tenant's commits are made.
struct Task {
    tenant: TenantId,
    stores: Stores,
    model: ActiveModel,
    limits: WriterLimits,
    /// Who this writer is to the log's lease.
    holder: String,
    lease: Option<Lease>,
    /// What [`Writer::holds_lease`] reads: whether `lease` is set.
    holds_lease: Arc<AtomicBool>,
    /// Where the last committed group ends, for [`Writer::landed`].
    landed: watch::Sender<u64>,
    stopped: bool,
    /// Each domain's covenant as last compiled, by what compiling read:
    /// the covenant's version and the schema version it was compiled
    /// against. Every entry comes from records that landed, so a version
    /// names one covenant and one schema.
    covenants: std::sync::Mutex<std::collections::HashMap<String, CompiledCovenant>>,
}

/// A domain's covenant compiled against its schema, with its policy, and
/// the two versions it was compiled from.
#[derive(Clone)]
struct CompiledCovenant {
    covenant_version: u64,
    schema_version: u64,
    covenant: Covenant,
    policy: Policy,
}

/// One batch of a group, settled and waiting for the group to land.
enum Outcome {
    /// Stands whatever becomes of the group.
    Answered(Answer),
    /// True once the group's earlier records have landed.
    Decided(Answer),
    /// The batch's own record is in the group, at this index; and where
    /// its range edits landed.
    Accepted(usize, Vec<Landed>),
}

/// A group, settled: what each batch answers, and what is to be committed.
#[derive(Default)]
struct Group {
    outcomes: Vec<Outcome>,
    records: Vec<LogRecord>,
    writes: Vec<Write>,
}

impl Group {
    /// The answers when the group's records are in the log.
    fn landed(self, warnings: &[Warning]) -> Vec<Answer> {
        let Self {
            outcomes, records, ..
        } = self;
        outcomes
            .into_iter()
            .map(|outcome| match outcome {
                Outcome::Answered(answer) | Outcome::Decided(answer) => answer,
                Outcome::Accepted(index, landed) => {
                    let mut receipt = records[index].receipt.clone();
                    receipt.warnings.extend_from_slice(warnings);
                    Answer::Applied { receipt, landed }
                }
            })
            .collect()
    }

    /// The answers when the group's records did not land: nobody gets a
    /// receipt, and nothing decided against them stands.
    fn lost(self, refusal: &Answer) -> Vec<Answer> {
        self.outcomes
            .into_iter()
            .map(|outcome| match outcome {
                Outcome::Answered(answer) => answer,
                Outcome::Decided(_) | Outcome::Accepted(..) => refusal.clone(),
            })
            .collect()
    }
}

impl Task {
    /// The writer's loop: take a group, commit it, answer it; between
    /// groups, look after the lease. Only the order is here; each step is a
    /// function below.
    async fn run(mut self, mut inbox: mpsc::Receiver<Message>) {
        let period = self.limits.renew.max(Duration::from_millis(1));
        let mut due = Instant::now() + period;
        loop {
            // Checked before each group too, so a writer that is never idle
            // still renews.
            if Instant::now() >= due {
                self.look_after_the_lease().await;
                due = Instant::now() + period;
            }
            let Ok(message) = tokio::time::timeout_at(due, inbox.recv()).await else {
                continue;
            };
            let Some(first) = message else {
                break;
            };
            let (jobs, stop) = self.take_group(first, &mut inbox);
            if !jobs.is_empty() {
                let answers = match self.commit(&jobs).await {
                    Ok(answers) => answers,
                    Err(refusal) => vec![refusal; jobs.len()],
                };
                for (job, answer) in jobs.into_iter().zip(answers) {
                    // A caller that stopped waiting is not an error.
                    let _ = job.answer.send(answer);
                }
            }
            if let Some(done) = stop {
                self.step_down().await;
                let _ = done.send(());
            }
        }
        self.step_down().await;
    }

    /// What is queued already, up to one group, starting with `first`. It
    /// never waits for more. A stop ends the group and is handed back.
    fn take_group(
        &self,
        first: Message,
        inbox: &mut mpsc::Receiver<Message>,
    ) -> (Vec<Job>, Option<oneshot::Sender<()>>) {
        let mut jobs = Vec::new();
        let mut next = Some(first);
        while let Some(message) = next {
            match message {
                Message::Batch(job) => jobs.push(*job),
                Message::Stop(done) => return (jobs, Some(done)),
            }
            next = (jobs.len() < self.limits.group.max(1))
                .then(|| inbox.try_recv().ok())
                .flatten();
        }
        (jobs, None)
    }

    /// Commit one group: settle every batch, append the records, apply the
    /// writes, advance the side-band. `Err` is the one refusal every batch
    /// of the group gets when the group could not even be settled.
    async fn commit(&mut self, jobs: &[Job]) -> Result<Vec<Answer>, Answer> {
        let lease = self.standing().await?;
        // A tenant under maintenance is not served: neither a write nor an
        // erasure, and the refusal says why.
        if let Some(reason) = self
            .stores
            .log
            .maintenance(&self.tenant)
            .await
            .map_err(|error| {
                not_servable(
                    ErrorCode::Maintenance,
                    format!("cannot read the maintenance mark: {error:?}"),
                )
            })?
        {
            return Err(not_servable(ErrorCode::Maintenance, reason));
        }
        let head = self.stores.log.head(&self.tenant).await.map_err(|error| {
            not_servable(
                ErrorCode::Maintenance,
                format!("cannot read the log head: {error:?}"),
            )
        })?;
        let group = {
            let view = self.caught_up_view(&head).await?;
            self.settle(jobs, view.as_ref()).await
            // The view goes here: the apply below must not wait on it.
        };
        if group.records.is_empty() {
            return Ok(group.landed(&[]));
        }
        #[cfg(debug_assertions)]
        crate::crash::pause_at("before_append").await;

        if let Err(refusal) = self.append(&lease, &head, &group.records).await {
            // A covenant compiled from this group's view may name versions
            // that another group goes on to write with other contents.
            self.covenants
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            return Ok(group.lost(&refusal));
        }

        #[cfg(debug_assertions)]
        crate::crash::hold_at("after_append").await;

        // The records are durable: from here on a failure is a warning.
        // An erasure destroys the item's key before the state's watermark
        // passes the erasure; a failure leaves the state behind the log so
        // the next catch-up redoes the destruction.
        if let Err(warning) = self.destroy_erased(&group.records).await {
            return Ok(group.landed(&[warning]));
        }
        let through = Position::from(head.0 + offset::wire(group.records.len()));
        let mut warnings = Vec::new();
        warnings.extend(self.apply(&head, &through, &group.writes).await);
        // An erasure is promised of the copy on disk too: the state is
        // written down before anyone is told the erasure is applied.
        let erased = group.records.iter().any(|record| {
            record
                .effects
                .iter()
                .any(|effect| matches!(effect, RecordedEffect::Erase { .. }))
        });
        if erased {
            let settled = self.stores.states.settle(&self.tenant).await;
            if let Err(error) = settled {
                warnings.push(Warning {
                    code: WarningCode::try_from("state_behind").expect("the code is non-empty"),
                    message: format!("the state was not written down after an erasure: {error:?}"),
                });
            }
        }
        // The state has the group: whoever waits for a change may look now.
        self.landed.send_replace(through.0);
        warnings.extend(self.advance_records(&head, &through, &group.records).await);
        Ok(group.landed(&warnings))
    }

    /// Append the group's records after `head`, all or none. The refusal of
    /// an append that did not land says why; a lease that is no longer the
    /// tenant's is forgotten, so the next group asks for it again.
    async fn append(
        &mut self,
        lease: &Lease,
        head: &Position,
        records: &[LogRecord],
    ) -> Result<(), Answer> {
        // The keys the group's records take, in one call: the items it
        // writes for the first time have theirs made together. The record's
        // clear shape is read once and both phases use it.
        let prepared = records
            .iter()
            .map(prepare)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                not_servable(
                    ErrorCode::Maintenance,
                    format!("cannot seal the record: {error}"),
                )
            })?;
        let mut owners: Vec<KeySubject> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for record in &prepared {
            for subject in record.owners() {
                if seen.insert(subject.name()) {
                    owners.push(subject.clone());
                }
            }
        }
        let keys = self
            .stores
            .keyring
            .keys(&self.tenant, &owners)
            .await
            .map_err(|error| {
                not_servable(
                    ErrorCode::Maintenance,
                    format!("cannot take the keys the records are sealed with: {error}"),
                )
            })?;
        let sealed = prepared
            .into_iter()
            .map(|record| record.seal(&self.tenant, &keys))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
                not_servable(
                    ErrorCode::Maintenance,
                    format!("cannot seal the record: {error}"),
                )
            })?;
        match self
            .stores
            .log
            .append(&self.tenant, lease, head.clone(), &sealed)
            .await
        {
            Ok(_) => Ok(()),
            Err(LogError::NotWriter) => {
                self.hold(None);
                Err(not_servable(
                    ErrorCode::NotWriter,
                    "this process is no longer the tenant's writer",
                ))
            }
            Err(error) => Err(not_servable(
                ErrorCode::Maintenance,
                format!("cannot append the record: {error:?}"),
            )),
        }
    }

    /// Destroy the key of every item a record of the group erases. Each
    /// destruction is idempotent and names the position of the erasure's
    /// record.
    async fn destroy_erased(&self, records: &[LogRecord]) -> Result<(), Warning> {
        let erased: BTreeSet<ItemId> = records
            .iter()
            .flat_map(|record| record.effects.iter())
            .filter_map(|effect| match effect {
                RecordedEffect::Erase { item_id, .. } => Some(item_id.clone()),
                _ => None,
            })
            .collect();
        if erased.is_empty() {
            return Ok(());
        }
        let behind = |detail: String| Warning {
            code: WarningCode::try_from("state_behind").expect("the code is non-empty"),
            message: detail,
        };
        // What the erasure leaves to no one, read before the state stops
        // naming it: the runs of original bytes only these items cite.
        let view = self
            .stores
            .states
            .view(&self.tenant)
            .await
            .map_err(|error| behind(format!("the current state cannot be read: {error:?}")))?;
        let runs = fold::orphaned_bytes(view.as_ref(), &erased)
            .await
            .map_err(|error| behind(format!("the references cannot be read: {error:?}")))?;
        drop(view);
        for record in records {
            for effect in &record.effects {
                let RecordedEffect::Erase { item_id, .. } = effect else {
                    continue;
                };
                let mut subjects = vec![KeySubject::Item(item_id.clone())];
                subjects.extend(runs.iter().cloned().map(KeySubject::Blob));
                self.stores
                    .keyring
                    .destroy(&self.tenant, &subjects, Position::from(record.position))
                    .await
                    .map_err(|error| {
                        behind(format!(
                            "the key of item {} was not destroyed: {error}",
                            String::from(item_id.clone())
                        ))
                    })?;
            }
        }
        Ok(())
    }

    /// Apply the group's writes and its last position as the watermark. A
    /// state that does not take them is behind the log, which the next
    /// group finds out and mends before it is decided.
    async fn apply(
        &self,
        head: &Position,
        through: &Position,
        writes: &[Write],
    ) -> Option<Warning> {
        let from = Position::from(head.0 + 1);
        self.stores
            .states
            .apply(&self.tenant, from, through.clone(), writes)
            .await
            .err()
            .map(|error| Warning {
                code: WarningCode::try_from("state_behind").expect("the code is non-empty"),
                message: format!("the current state did not take the record: {error:?}"),
            })
    }

    /// Bring the keyword side-band up to `through` from the log, when there
    /// is one.
    async fn advance(&self, through: &Position) -> Option<Warning> {
        let projector = self.stores.projector.as_ref()?;
        projector
            .after_commit(
                &self.tenant,
                self.stores.log.as_ref(),
                self.stores.keyring.as_ref(),
                through,
            )
            .await
    }

    /// Bring the keyword side-band up to a group just committed, taking its
    /// records from the writer when the index stands at `head`.
    async fn advance_records(
        &self,
        head: &Position,
        through: &Position,
        records: &[LogRecord],
    ) -> Option<Warning> {
        let projector = self.stores.projector.as_ref()?;
        projector
            .after_records(
                &self.tenant,
                self.stores.log.as_ref(),
                self.stores.keyring.as_ref(),
                records,
                head,
                through,
            )
            .await
    }

    /// Settle each batch in turn. A later batch is decided against what the
    /// earlier ones of the group did: their writes are laid over the view
    /// and their records are at hand.
    async fn settle(&self, jobs: &[Job], view: &dyn StateView) -> Group {
        let system = ActiveModel {
            domain: SYSTEM_DOMAIN.to_owned(),
            ..self.model.clone()
        };
        let mut state = Overlay::new(view);
        let mut group = Group::default();
        for job in jobs {
            let (model, governing) = match &job.judged_in {
                JudgedIn::Domain { name, writes } => {
                    match self.model_in(&state, name, *writes).await {
                        Ok(model) => (model, matches!(writes, Writes::Definition(_))),
                        Err(answer) => {
                            group.outcomes.push(Outcome::Answered(answer));
                            continue;
                        }
                    }
                }
                JudgedIn::System => (system.clone(), false),
            };
            let asked = Asked {
                operation: job.operation.clone(),
                batch: &job.batch,
                caller: &job.caller,
            };
            let deciding = Deciding {
                tenant: &self.tenant,
                log: self.stores.log.as_ref(),
                keyring: self.stores.keyring.as_ref(),
                content: self.stores.content.as_deref(),
                model: &model,
                governing,
            };
            let settled = deciding.settle(&asked, &state, &group.records).await;
            group.outcomes.push(match settled {
                Settled::Answered(answer) => Outcome::Answered(answer),
                Settled::Decided(answer) => Outcome::Decided(answer),
                Settled::Accepted(accepted) => {
                    let Accepted {
                        record,
                        writes,
                        landed,
                    } = *accepted;
                    state.stage(&writes);
                    group.writes.extend(writes);
                    group.records.push(record);
                    Outcome::Accepted(group.records.len() - 1, landed)
                }
            });
        }
        group
    }

    /// The model a batch judged in the domain `name` is decided under, or
    /// what it is answered without being decided: the domain is not there,
    /// or the definition the batch was based on no longer stands at its
    /// place in the commit order.
    async fn model_in(
        &self,
        state: &dyn StateView,
        name: &str,
        writes: Writes,
    ) -> Result<ActiveModel, Answer> {
        match domain::exists(state, name).await {
            Ok(true) => {}
            Ok(false) => {
                return Err(not_servable(
                    ErrorCode::DomainNotFound,
                    format!("there is no domain `{name}`"),
                ));
            }
            Err(error) => {
                return Err(not_servable(
                    ErrorCode::Maintenance,
                    format!("cannot read the tenant's domains: {error:?}"),
                ));
            }
        }
        if let Writes::Definition(Some(based)) = writes {
            let now = model::based(state, name).await.map_err(|error| {
                not_servable(
                    ErrorCode::Maintenance,
                    format!("cannot read the domain's definition: {error:?}"),
                )
            })?;
            if now != based {
                return Err(Answer::Conflict {
                    code: ErrorCode::Stale,
                    message: format!(
                        "the change was based on schema version {} and covenant version {}; \
                         `{name}` now stands at {} and {}",
                        based.schema, based.covenant, now.schema, now.covenant
                    ),
                    details: std::collections::HashMap::new(),
                });
            }
        }
        let (covenant, policy) = self.covenant_in(state, name).await.map_err(|error| {
            not_servable(
                ErrorCode::Maintenance,
                format!("cannot read the domain's covenant: {error:?}"),
            )
        })?;
        Ok(ActiveModel {
            domain: name.to_owned(),
            covenant,
            policy,
            ..self.model.clone()
        })
    }

    /// The covenant that stands in `domain` in `state`, with its policy,
    /// compiled again whenever the covenant or the schema moved.
    async fn covenant_in(
        &self,
        state: &dyn StateView,
        domain: &str,
    ) -> Result<(Covenant, Policy), StateError> {
        let Based {
            schema: schema_version,
            covenant: covenant_version,
        } = model::based(state, domain).await?;
        let cached = self
            .covenants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(domain)
            .cloned();
        if let Some(compiled) = cached
            && compiled.covenant_version == covenant_version
            && compiled.schema_version == schema_version
        {
            return Ok((compiled.covenant, compiled.policy));
        }
        let (covenant_version, covenant, policy) = model::standing(state, domain).await?;
        self.covenants
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                domain.to_owned(),
                CompiledCovenant {
                    covenant_version,
                    schema_version,
                    covenant: covenant.clone(),
                    policy: policy.clone(),
                },
            );
        Ok((covenant, policy))
    }

    /// The lease this writer commits under, asked for when it has none.
    async fn standing(&mut self) -> Result<Lease, Answer> {
        if self.stopped {
            return Err(not_servable(
                ErrorCode::NotWriter,
                "this writer gave the tenant up",
            ));
        }
        if self.lease.is_none() {
            self.acquire().await.map_err(|error| match error {
                AcquireError::Held { .. } => not_servable(
                    ErrorCode::NotWriter,
                    "another writer holds this tenant; writes go to it",
                ),
                AcquireError::Log(error) => not_servable(
                    ErrorCode::Maintenance,
                    format!("cannot take the tenant's lease: {error:?}"),
                ),
            })?;
        }
        self.lease
            .clone()
            .ok_or_else(|| not_servable(ErrorCode::Internal, "the lease just granted is not held"))
    }

    /// Ask the log for the tenant's lease and keep it.
    async fn acquire(&mut self) -> Result<(), AcquireError> {
        let lease = self
            .stores
            .log
            .acquire(&self.tenant, &self.holder, self.limits.lease)
            .await?;
        self.hold(Some(lease));
        Ok(())
    }

    /// What the writer does about its lease when no group is being
    /// committed. Holding one, it renews it. A renewal the log refuses
    /// means another writer has the tenant: this one forgets its lease and
    /// refuses batches from here on. A renewal that fails for any other
    /// reason changes nothing: the lease stands or falls at the next append,
    /// where the log checks it. Holding none, it asks for the tenant, and
    /// on getting it makes ready to commit before a batch asks it to.
    async fn look_after_the_lease(&mut self) {
        if self.stopped {
            return;
        }
        let Some(lease) = self.lease.clone() else {
            if self.acquire().await.is_ok() {
                self.make_ready().await;
            }
            return;
        };
        match self
            .stores
            .log
            .renew(&self.tenant, &lease, self.limits.lease)
            .await
        {
            Ok(renewed) => {
                self.hold(Some(renewed));
            }
            Err(LogError::NotWriter) => {
                self.hold(None);
            }
            Err(_) => {}
        }
    }

    /// After taking a tenant over: redo the current state up to the log
    /// head and bring the side-band along. A failure here is not the
    /// takeover's: the first group does both again before it is decided.
    async fn make_ready(&self) {
        let Ok(head) = self.stores.log.head(&self.tenant).await else {
            return;
        };
        if self.caught_up_view(&head).await.is_ok() {
            self.advance(&head).await;
        }
    }

    /// Keep or forget the lease, and say so to whoever asks the writer.
    fn hold(&mut self, lease: Option<Lease>) -> Option<Lease> {
        self.holds_lease.store(lease.is_some(), Ordering::SeqCst);
        std::mem::replace(&mut self.lease, lease)
    }

    /// A view of current state that stands at the log head. A state left
    /// behind, by a failed apply or by a writer before this one, is redone
    /// from the log first; while that cannot be done, a batch is refused as
    /// not caught up.
    async fn caught_up_view(&self, head: &Position) -> Result<Box<dyn StateView>, Answer> {
        let unreadable = |error: StateError| {
            not_servable(
                ErrorCode::Maintenance,
                format!("the current state cannot be read: {error:?}"),
            )
        };
        let states = self.stores.states.as_ref();
        let view = states.view(&self.tenant).await.map_err(unreadable)?;
        if view.watermark().0 == head.0 {
            return Ok(view);
        }
        drop(view);
        let behind = |detail: String| {
            not_servable(
                ErrorCode::NotCaughtUp,
                format!(
                    "the current state is behind the log head {}: {detail}",
                    head.0
                ),
            )
        };
        catch_up(
            &self.tenant,
            self.stores.log.as_ref(),
            states,
            self.stores.keyring.as_ref(),
        )
        .await
        .map_err(|error| behind(format!("{error:?}")))?;
        let view = states.view(&self.tenant).await.map_err(unreadable)?;
        if view.watermark().0 == head.0 {
            Ok(view)
        } else {
            Err(behind(format!("it stands at {}", view.watermark().0)))
        }
    }

    /// Give the lease up and commit nothing more.
    async fn step_down(&mut self) {
        self.stopped = true;
        if let Some(lease) = self.hold(None) {
            // A lease that cannot be released runs out by itself.
            let _ = self.stores.log.release(&self.tenant, &lease).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::StartError;
    use crate::ports::LogError;

    #[test]
    fn a_writer_that_does_not_start_names_the_reason() {
        let error = StartError::Log(LogError::Io("disk full".to_owned()));
        assert_eq!(
            error.to_string(),
            "the log cannot be used: Io(\"disk full\")"
        );
    }
}
