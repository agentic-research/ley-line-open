//! The daemon's side of a run's workspace share (ADR-0044 V5, bead
//! `ley-line-open-f210c2`).
//!
//! The libkrun backend asks [`DaemonShares`] for the run's granted
//! workspace before it spawns the VMM worker, and answers the worker's
//! share requests with the [`StoreShare`] it returns. That share is a
//! [`StoreFs`] over the daemon's own context: reads on its reader pool,
//! proposals on its one writer, each landed proposal written into its
//! checkout and published to its arena, as the socket's `propose` op does.

use std::collections::BTreeSet;
use std::sync::Arc;

use leyline_cli_lib::daemon::{ContextSlot, DaemonContext};
use leyline_cli_lib::source_write::Grant;
use leyline_cli_lib::source_write::batch::{Landed, Proposal};
use leyline_cli_lib::store_root::DerivedFrom;
use leyline_runtime::backends::libkrun::share::{FsService, WorkspaceShares};
use leyline_runtime::{ErrorCode, ExecutionError, WorkspaceGrant, WorkspaceOperation};

use crate::{Checkout, Derived, Freshness, Options, Scope, Store, StoreFs, StoreShare};

/// The daemon's living database: the share reads on its reader pool and
/// proposes on its one writer, the same connections the socket's `propose`
/// and `read_source` use. It reads the manifest and the bytes, never the
/// projection, so it does not wait for one that is behind (ADR-0050 W3) as
/// [`DaemonContext::with_read`] does.
impl Store for DaemonContext {
    fn with_read<T>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        Store::with_read(&self.live_db, f)
    }

    fn with_write<T>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        Store::with_write(&self.live_db, f)
    }

    fn propose(&self, proposal: Proposal) -> anyhow::Result<Landed> {
        DaemonContext::propose(self, proposal)
    }

    /// Ask the daemon's publisher to publish the living database, as the
    /// socket's `propose` op does after its commit (bead
    /// `ley-line-open-8c8ded`).
    fn request_publish(&self) {
        self.live_db.request_publish();
    }
}

/// What a grant lets the guest do. `read` and `list` let it see the whole
/// tree (reads are governed by the grant's `graphRoot`). `mutate` and
/// `commit` let it propose, and only inside the grant's `writeScope` (bead
/// `ley-line-open-483134`): exact files, directory trees, or `/` for the
/// whole workspace. `query` names no file operation.
///
/// A grant that permits a write and names no scope proposes nothing.
/// Authorization refuses that grant before a share is ever opened for it;
/// this is the same answer for a grant built some other way.
pub fn scope_for(grant: &WorkspaceGrant) -> Scope {
    let any = |wanted: [WorkspaceOperation; 2]| {
        grant
            .operations
            .iter()
            .any(|operation| wanted.contains(operation))
    };
    let nothing = || Grant::Paths(BTreeSet::new());
    Scope {
        see: if any([WorkspaceOperation::Read, WorkspaceOperation::List]) {
            Grant::Whole
        } else {
            nothing()
        },
        propose: if any([WorkspaceOperation::Mutate, WorkspaceOperation::Commit]) {
            Grant::from_write_scope(&grant.write_scope)
        } else {
            nothing()
        },
    }
}

/// Serves each run's granted workspace from the daemon's store.
pub struct DaemonShares {
    daemon: ContextSlot,
    freshness: Freshness,
}

impl DaemonShares {
    /// Shares from the daemon whose context `daemon` will hold once it has
    /// started, answering with `freshness`'s timeouts.
    pub fn new(daemon: ContextSlot, freshness: Freshness) -> Self {
        Self { daemon, freshness }
    }
}

fn refused(code: ErrorCode, retryable: bool, detail: String) -> ExecutionError {
    ExecutionError {
        code,
        retryable,
        detail,
    }
}

impl WorkspaceShares for DaemonShares {
    /// A share of the store, scoped by the grant's operations, when the
    /// store's `storeRoot` (ADR-0047 D-ii: the parser-free directory Merkle
    /// root of `_tree`) is the grant's `graphRoot`: the run starts from the
    /// store it was authorized against, and a parser upgrade does not
    /// invalidate the grant. Once open, the share serves the live
    /// store: another writer's proposals are visible at the next open, and
    /// an edit against bytes another writer moved is refused (ADR-0044 V3).
    ///
    /// A grant's `expectedGeneration` is ADR-0041 S1's commit `seq` within
    /// the grant's epoch. The store records no `(epoch, seq)`, so a grant
    /// that claims a generation (any value but zero) names an authority
    /// nothing here can check, and is refused rather than run unchecked.
    /// Zero claims no generation; the `graphRoot` pins the run.
    fn open(
        &self,
        run_id: &str,
        grant: &WorkspaceGrant,
    ) -> Result<Arc<dyn FsService>, ExecutionError> {
        if grant.expected_generation != 0 {
            return Err(refused(
                ErrorCode::IdentityPolicyMismatch,
                false,
                format!(
                    "workspace {:?} is granted at expectedGeneration {}, and the store \
                     records no commit generation to verify it against (ADR-0041 S1); \
                     a grant pinned by graphRoot alone carries expectedGeneration 0",
                    grant.name, grant.expected_generation
                ),
            ));
        }
        let ctx = self.daemon.get().ok_or_else(|| {
            refused(
                ErrorCode::NotProvisioned,
                true,
                "the daemon serving workspace shares has not started".into(),
            )
        })?;
        // The projection's root is the store's: this waits until it is.
        let store_root = DaemonContext::with_read(ctx, |conn| {
            Ok(DerivedFrom::read(conn)?.map(|derived| derived.store_root))
        })
        .map_err(|error| {
            refused(
                ErrorCode::Internal,
                false,
                format!("read the store's tree root: {error:#}"),
            )
        })?;
        let held = store_root.map(|root| format!("blake3-256:{root}"));
        if held.as_deref() != Some(grant.graph_root.as_str()) {
            return Err(refused(
                ErrorCode::IdentityPolicyMismatch,
                false,
                format!(
                    "workspace {:?} is granted at graph root {}, and the store holds {}",
                    grant.name,
                    grant.graph_root,
                    held.as_deref().unwrap_or("no tree root")
                ),
            ));
        }
        let options = Options {
            freshness: self.freshness,
            checkout: ctx.source_dir.clone().map(|dir| Checkout {
                dir,
                lang_filter: ctx.lang_filter.clone(),
            }),
            // This run's build output and tool state (ADR-0045 T9), removed
            // with its share.
            derived: Some(Derived::in_temp_dir()),
        };
        log::info!(
            "run {run_id}: serving workspace {:?} at {} ({:?})",
            grant.name,
            grant.graph_root,
            grant.operations
        );
        Ok(Arc::new(StoreShare::new(StoreFs::new(
            Arc::clone(ctx),
            scope_for(grant),
            options,
        ))))
    }
}
