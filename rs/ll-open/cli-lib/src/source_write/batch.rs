//! ADR-0050 W2: proposals that wait for the writer together land in one
//! pass.
//!
//! [`Queue::submit`] is how a daemon proposes. Whoever finds nobody leading
//! leads: it takes the writer, then everything that has queued by then, and
//! lands it as one transaction, one parse pass, one durable commit and one
//! checkout pass ([`land`]). There is no timer. A batch is whatever arrived
//! while the last one ran, so a lone writer waits for nothing and makes the
//! pass it always made.
//!
//! Each proposal keeps the outcome it would have had alone, in the order they
//! arrived, because a batch only holds proposals that cannot see each other:
//!
//! - no path of one is a path of another, or above or below one, so no check
//!   reads what another member changes ([`Claims`]), and none was made from
//!   bytes another is about to store;
//! - no path of one is another's under a second spelling, so the alias check
//!   of the checkout's file system reads nothing another member makes;
//! - a proposal that would break either waits, and so does every later one
//!   that overlaps it, so two edits of one file land in the order they came.
//!
//! What this takes for granted is that the source directory holds no edit the
//! store has not taken up: a member's checkout pass can take one up, and the
//! members after it are checked before that rather than after.
//!
//! A refused member leaves the batch with its own refusal. When the shared
//! pass fails, it has rolled back (a step that fails or panics after the
//! commit is not a failure of the pass, `Accepted::post_commit_error`), and
//! each member runs alone, so only the one at fault fails.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;

use anyhow::{Result, anyhow};
use leyline_core::{ContentAddressed, Hash};
use parking_lot::{Condvar, Mutex};
use rusqlite::Connection;

use super::{Accepted, Base, Change, Checked, Grant, Proposed};
use crate::checkout::{Reconciled, alias};

/// The most paths one batch writes, unless one proposal alone names more.
pub const MAX_PATHS: usize = 256;

/// The most bytes one batch writes, unless one proposal alone holds more.
pub const MAX_BYTES: usize = 16 << 20;

/// A checkout an accepted proposal is materialized into (ADR-0043 phase 0,
/// [`crate::checkout`]): the daemon's source directory and its `--language`
/// filter.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Checkout {
    pub dir: PathBuf,
    pub lang_filter: Option<String>,
}

/// A condition of the proposer's own, decided on the writer before anything
/// else: nothing lands between it and the proposal. It may read the paths
/// the proposal writes and no others.
pub type Precheck = Box<dyn Fn(&Connection, &[Proposed]) -> Result<()> + Send>;

/// A proposal and what landing it takes besides.
pub struct Proposal {
    pub grant: Grant,
    pub writes: Vec<Proposed>,
    pub precheck: Option<Precheck>,
    /// Where the accepted files are written, before the outcome is answered.
    pub checkout: Option<Checkout>,
    /// The paths of the checkout that are brought up to the proposal.
    pub scope: Vec<String>,
    /// The outcome does not wait for the projection (ADR-0050 W3): the
    /// proposal is accepted, durably, and whoever reads the projection next
    /// waits for it ([`crate::behind`]). Only for a proposer that answers
    /// nothing about the projection. A batch with a member that needs it is
    /// projected whole.
    pub ahead: bool,
}

/// A proposal that landed.
#[derive(Debug)]
pub struct Landed {
    pub accepted: Accepted,
    /// What the checkout holds otherwise than the store in the proposal's
    /// scope, in one line; `Err` when it could not be brought up to it at
    /// all. The proposal is applied either way.
    pub checkout: Result<Option<String>, String>,
}

/// Whether the proposal landed is not known: the thread that carried it was
/// lost. Any other error means that nothing of it did.
#[derive(Debug)]
pub struct Lost;

impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the batch that carried this proposal ended without its outcome")
    }
}

impl std::error::Error for Lost {}

/// Run `f`, a panic of its as an error: what one member of a batch does to
/// the thread that leads it must not reach the others.
fn caught<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|panic| {
        let why = (panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        Err(anyhow!("the proposal's pass panicked: {why}"))
    })
}

/// Land each of `batch`, answering each its own outcome in order. The
/// members must not overlap ([`next_batch`] picks ones that do not). `conn`
/// is the store's writer.
pub fn land(conn: &Connection, batch: Vec<Proposal>) -> Vec<Result<Landed>> {
    let alone = batch.len() == 1;
    let mut batch: Vec<Option<Proposal>> = batch.into_iter().map(Some).collect();
    let mut outcomes: Vec<Option<Result<Landed>>> = batch.iter().map(|_| None).collect();
    // One pass has one tree root and one checkout: the first accepted
    // member's. From one of another on, each runs after it, alone, on what
    // the ones before it left.
    let mut pass: Option<(PathBuf, Option<Checkout>)> = None;
    let mut members = Vec::new();
    let mut plans = Vec::new();
    for (i, proposal) in batch.iter_mut().flatten().enumerate() {
        match caught(|| check(conn, proposal, alone)) {
            Err(e) => outcomes[i] = Some(Err(e)),
            Ok(checked) => {
                let (root, checkout) =
                    pass.get_or_insert_with(|| (checked.root.clone(), proposal.checkout.clone()));
                if *root != checked.root || *checkout != proposal.checkout {
                    break;
                }
                members.push(i);
                plans.push(checked);
            }
        }
    }
    if let Some((root, checkout)) = pass {
        let ahead = members
            .iter()
            .all(|&i| batch[i].as_ref().is_some_and(|p| p.ahead));
        let landed = caught(|| {
            // Where the two sides last agreed is before this lands. An index
            // first made after it takes what lands for that, and the
            // directory's older bytes for an edit to it.
            if checkout.is_some() && !crate::checkout::has_index(conn)? {
                crate::checkout::ensure_tables(conn)?;
            }
            super::land_checked(conn, &root, plans, ahead)
        });
        match landed {
            Ok(accepted) => {
                let scopes: Vec<&[String]> = members
                    .iter()
                    .filter_map(|&i| batch[i].as_ref().map(|p| &p.scope[..]))
                    .collect();
                let checkouts = bring_up(conn, checkout.as_ref(), &scopes);
                for ((i, accepted), checkout) in members.into_iter().zip(accepted).zip(checkouts) {
                    outcomes[i] = Some(Ok(Landed { accepted, checkout }));
                }
            }
            Err(e) if members.len() == 1 => outcomes[members[0]] = Some(Err(e)),
            Err(e) => log::warn!(
                "{} proposals did not land together, so each runs alone: {e:#}",
                members.len()
            ),
        }
    }
    outcomes
        .into_iter()
        .zip(&mut batch)
        .map(|(outcome, proposal)| {
            outcome
                .or_else(|| land(conn, vec![proposal.take()?]).pop())
                .expect("a proposal run alone has an outcome")
        })
        .collect()
}

/// Everything that can refuse `proposal`, on its own.
fn check(conn: &Connection, proposal: &mut Proposal, alone: bool) -> Result<Checked> {
    if let Some(precheck) = &proposal.precheck {
        precheck(conn, &proposal.writes)?;
    }
    // A path the checkout's file system folds onto another entry is refused
    // before anything commits (bead `ley-line-open-23a26c`).
    if let Some(Checkout { dir, .. }) = &proposal.checkout {
        crate::checkout::refuse_aliases(conn, dir, alias::Fold::of(dir)?, &proposal.writes)?;
    }
    // A member of a larger batch may have to run again, alone.
    let writes = if alone {
        std::mem::take(&mut proposal.writes)
    } else {
        proposal.writes.clone()
    };
    super::checked(conn, &proposal.grant, writes)
}

/// Bring the checkout up to what landed, answering each member (named by its
/// scope) what is left out of step in its own scope.
fn bring_up(
    conn: &Connection,
    checkout: Option<&Checkout>,
    scopes: &[&[String]],
) -> Vec<Result<Option<String>, String>> {
    let Some(Checkout { dir, lang_filter }) = checkout else {
        return scopes.iter().map(|_| Ok(None)).collect();
    };
    let reconcile = |scope: &[String]| {
        caught(|| crate::checkout::reconcile(conn, dir, lang_filter.as_deref(), Some(scope)))
    };
    let own = |reconciled: &Reconciled, scope: &[String]| {
        reconciled.problems_at(|path| scope.iter().any(|p| p == path))
    };
    match reconcile(&scopes.concat()) {
        Ok(reconciled) => scopes.iter().map(|s| Ok(own(&reconciled, s))).collect(),
        // What stopped one member's paths must not leave another's behind.
        Err(_) => scopes
            .iter()
            .map(|s| match reconcile(s) {
                Ok(reconciled) => Ok(own(&reconciled, s)),
                Err(e) => Err(format!("{e:#}")),
            })
            .collect(),
    }
}

/// The paths a batch's members and those waiting for the next one write, and
/// the directories above them, each under the name every file system's folding
/// gives it.
#[derive(Default)]
struct Claims {
    /// Folded path → its spelling, and whether nothing else may be below it:
    /// a proposal writes it, or two spell it differently. Else it is a
    /// directory above a path one writes.
    names: HashMap<String, (String, bool)>,
    /// The hashes of the bytes they write.
    blobs: HashSet<Hash>,
}

impl Claims {
    /// Two paths some file system takes for one have one key, whether or not
    /// [`alias::Fold`] knows the pair: by upper case too, `ſ` is `s` and `ς`
    /// is `σ`. A pair too many only waits. The rule is applied twice since
    /// folding case can undo normalization.
    fn key(path: &str) -> String {
        const EVERY: alias::Fold = alias::Fold {
            case: true,
            normalization: true,
        };
        EVERY.key(&EVERY.key(path).to_uppercase())
    }

    /// Claim every path of `writes`, answering whether none of them overlaps
    /// one claimed before, or is based on bytes one claimed before stores:
    /// a merge finds its base in the store or not at all.
    fn claim(&mut self, writes: &[Proposed]) -> bool {
        let mut free = true;
        for w in writes {
            free &= !matches!(&w.base, Base::Blob(base) if self.blobs.contains(base));
            free &= !self.names.contains_key(&Self::key(&w.path));
            for dir in crate::tree::parents(&w.path) {
                free &= match self.names.get(&Self::key(dir)) {
                    None => true,
                    Some((spelled, held)) => spelled == dir && !held,
                };
            }
        }
        // After the whole proposal is judged: its own paths may be above one
        // another.
        for w in writes {
            if let Change::Write { bytes, .. } = &w.change {
                self.blobs.insert(bytes.as_slice().hash());
            }
            for dir in crate::tree::parents(&w.path) {
                let (spelled, held) =
                    (self.names.entry(Self::key(dir))).or_insert_with(|| (dir.to_owned(), false));
                // Under two spellings, which one is there first decides, so
                // everything below either waits.
                *held |= spelled != dir;
            }
            self.names
                .insert(Self::key(&w.path), (w.path.clone(), true));
        }
        free
    }
}

/// Take the next batch off the front of `waiting`: in the order they came,
/// each that overlaps none before it, up to [`MAX_PATHS`] and [`MAX_BYTES`].
/// The first is always taken.
fn next_batch(waiting: &mut VecDeque<(u64, Proposal)>) -> Vec<(u64, Proposal)> {
    // A lone proposal overlaps nothing: its bytes are not hashed for it.
    if waiting.len() == 1 {
        return waiting.drain(..).collect();
    }
    let mut claims = Claims::default();
    let mut batch = Vec::new();
    let mut later = VecDeque::new();
    let (mut paths, mut bytes) = (0, 0);
    while let Some((ticket, proposal)) = waiting.pop_front() {
        paths += proposal.writes.len();
        bytes += proposal
            .writes
            .iter()
            .map(|w| match &w.change {
                Change::Write { bytes, .. } => bytes.len(),
                _ => 0,
            })
            .sum::<usize>();
        if !batch.is_empty() && (paths > MAX_PATHS || bytes > MAX_BYTES) {
            waiting.push_front((ticket, proposal));
            break;
        }
        if claims.claim(&proposal.writes) {
            batch.push((ticket, proposal));
        } else {
            later.push_back((ticket, proposal));
        }
    }
    later.append(waiting);
    *waiting = later;
    batch
}

/// The proposals waiting for a store's writer.
#[derive(Default)]
pub struct Queue {
    state: Mutex<State>,
    /// An outcome was filed, or nobody leads.
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// The ticket of the next proposal.
    next: u64,
    waiting: VecDeque<(u64, Proposal)>,
    /// Outcomes their proposers have not taken yet.
    outcomes: BTreeMap<u64, Result<Landed>>,
    /// Whether some proposer is running a batch.
    led: bool,
}

impl Queue {
    /// Land `proposal` through `writer`, with whatever else is waiting for
    /// it. Blocks until the proposal has its outcome, as taking the writer
    /// does.
    pub fn submit(&self, writer: &Mutex<Connection>, proposal: Proposal) -> Result<Landed> {
        let mut state = self.state.lock();
        let ticket = state.next;
        state.next += 1;
        state.waiting.push_back((ticket, proposal));
        loop {
            if let Some(outcome) = state.outcomes.remove(&ticket) {
                return outcome;
            }
            if state.led {
                self.changed.wait(&mut state);
                continue;
            }
            state.led = true;
            drop(state);
            self.lead(writer);
            state = self.state.lock();
        }
    }

    /// Run one batch. The caller has set [`State::led`].
    fn lead(&self, writer: &Mutex<Connection>) {
        let mut lead = Lead {
            queue: self,
            tickets: Vec::new(),
        };
        let conn = writer.lock();
        // Taken once the writer is held: what queued while another write
        // held it is in this batch.
        let (tickets, proposals) = next_batch(&mut self.state.lock().waiting)
            .into_iter()
            .unzip();
        lead.tickets = tickets;
        let outcomes = land(&conn, proposals);
        drop(conn);
        let mut state = self.state.lock();
        for (ticket, outcome) in lead.tickets.drain(..).zip(outcomes) {
            state.outcomes.insert(ticket, outcome);
        }
    }

    /// Return once `n` proposals wait for a batch.
    #[cfg(test)]
    pub(crate) fn wait_for(&self, n: usize) {
        let start = std::time::Instant::now();
        while self.state.lock().waiting.len() < n {
            assert!(start.elapsed().as_secs() < 30, "{n} proposals never waited");
            std::thread::yield_now();
        }
    }
}

/// The leader's turn. It ends when this is dropped, however the batch ended,
/// so nobody waits for an outcome that will not come.
struct Lead<'q> {
    queue: &'q Queue,
    /// The proposals taken whose outcome is not filed.
    tickets: Vec<u64>,
}

impl Drop for Lead<'_> {
    fn drop(&mut self) {
        let mut state = self.queue.state.lock();
        for ticket in self.tickets.drain(..) {
            state.outcomes.insert(ticket, Err(Lost.into()));
        }
        state.led = false;
        self.queue.changed.notify_all();
    }
}

#[cfg(test)]
pub(crate) mod tests;
