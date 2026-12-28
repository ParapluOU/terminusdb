//! A pollable diff log: TerminusDB's commits as an append-only feed.
//!
//! A reactive cache wants to follow a database the way a consumer follows a
//! Kafka topic — ask "anything after offset N?" as often as it likes, cheaply,
//! with a latency that does not grow with history. `/api/log` cannot do that:
//! it is unbounded by default and costs `O(depth)` (467 ms at depth 261,
//! growing), and it carries no diffs. The commit-graph GraphQL endpoint is
//! fast but likewise has no diffs, because the per-commit document sets
//! `ref.json` declares are never populated.
//!
//! The data was already there. Every commit is an immutable delta layer whose
//! additions and removals *are* the diff, and the commit chain is already an
//! append-only sequence. This module serves it:
//!
//! - entirely in Rust, in the webserver already running inside the process;
//! - entirely off the Prolog path, read and write both — the only Prolog
//!   involvement is one handshake at startup that hands over the store handle;
//! - at `O(triples the commit changed)` per record, and `O(1)` for a poll with
//!   nothing to report.
//!
//! See [`feed`] for why the offsets are stable and what the bounds are (caches,
//! not retention), [`resolve`] for the pure-Rust path from a database name to
//! its commit chain, [`record`] for the extraction and its measured cost, and
//! [`route`] for the HTTP surface and its deliberately coarse authorization.

use std::sync::{Arc, RwLock};

use lazy_static::lazy_static;
use swipl::prelude::*;
use terminusdb_store_prolog::store::WrappedStore;
use terminusdb_store_prolog::terminus_store::store::sync::SyncStore;

pub mod auth;
pub mod feed;
pub mod graphql;
pub mod moves;
pub mod record;
pub mod resolve;
pub mod route;

#[cfg(test)]
mod tests;

use feed::Feed;

/// Default number of branches indexed at once. Each index is a `Vec` of
/// commit metadata, so a branch costs roughly its own history in a couple of
/// hundred bytes per commit; this bounds how many of those exist, not how far
/// back any of them goes. A client that follows more databases than this has
/// every poll walk a history again, because the least recently polled is always
/// the next one it asks for: so far more than anybody follows.
const DEFAULT_MAX_LOGS: usize = 16_384;
/// Default number of rendered deltas retained. A delta is the expensive thing
/// to produce and the cheap thing to re-produce, which is what a cache is for.
const DEFAULT_MAX_DELTAS: usize = 256;

/// How many times a warm-up looks for the commit it was told about, and how
/// long it waits between tries. Short: the transaction is finishing as this
/// runs, and a miss is self-correcting.
const WARM_ATTEMPTS: usize = 5;
const WARM_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(20);

/// Everything the routes need once a store is attached: the log index and the
/// authorizer, which read the same store.
pub struct Attached {
    pub feed: Arc<Feed>,
    pub authorizer: Arc<auth::Authorizer>,
}

lazy_static! {
    static ref FEED: RwLock<Option<Attached>> = RwLock::new(None);
}

pub enum FeedState {
    Attached(Arc<Feed>, Arc<auth::Authorizer>),
    Detached,
}

/// The feed, if a store has been handed over.
pub fn feed_handle() -> FeedState {
    match FEED
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
    {
        Some(attached) => {
            FeedState::Attached(attached.feed.clone(), attached.authorizer.clone())
        }
        None => FeedState::Detached,
    }
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

/// Attach a store to the feed. Idempotent in effect: the last store wins,
/// which is what a test that opens a fresh store in the same process needs.
pub fn attach(store: SyncStore) {
    let feed = Feed::new(
        store.clone(),
        env_usize("TERMINUSDB_FEED_MAX_LOGS", DEFAULT_MAX_LOGS),
        env_usize("TERMINUSDB_FEED_MAX_DELTAS", DEFAULT_MAX_DELTAS),
    );
    let attached = Attached {
        feed: Arc::new(feed),
        authorizer: Arc::new(auth::Authorizer::new(store)),
    };
    *FEED
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(attached);
}

predicates! {
    #[module("$difflog")]
    /// Hand the process's store to the diff-log feed.
    ///
    /// Signature: `difflog_attach_store(+Store)`.
    ///
    /// This is the feed's ONLY contact with Prolog, and it happens once, at
    /// startup, before the listener is bound. Everything after it — resolving
    /// a database, walking a chain, reading a delta, answering a query — is
    /// Rust reading immutable layers, so no amount of polling touches the
    /// Prolog solver or the write path.
    pub semidet fn difflog_attach_store(_context, store_term) {
        let store: WrappedStore = store_term.get_ex()?;
        attach((*store).clone());
        Ok(())
    }
}

/// The diff log as a consumer of commits.
///
/// Warming is strictly optional: `Feed::poll` refreshes the index itself, so a
/// dropped event, a failed warm-up or a restart costs the next reader one
/// chain walk and nothing more. That is what lets this hook be best-effort.
struct DiffLogHook;

impl terminusdb_webserver::commit_hooks::CommitHook for DiffLogHook {
    fn name(&self) -> &'static str {
        "difflog"
    }

    fn on_commit(
        &self,
        event: &terminusdb_webserver::commit_hooks::CommitEvent,
    ) -> Result<(), String> {
        let FeedState::Attached(feed, _) = feed_handle() else {
            // No store yet: nothing to warm, and the next read will do it.
            return Ok(());
        };
        let key = feed::BranchKey {
            org: event.organization.clone(),
            db: event.database.clone(),
            branch: event.branch.clone(),
        };
        // Pre-render this commit's own delta first: the layer exists as soon
        // as it is written, independently of the branch head moving, and it is
        // the delta a consumer following the log is about to ask for.
        if let Some(layer) = event.instance_layer.as_deref() {
            feed.warm_delta(layer).map_err(|error| error.to_string())?;
        }

        // The event arrives from inside the transaction that produced it, so
        // the branch head can still be invisible to us for a moment. Give it
        // a few brief tries rather than reporting a watermark we have not
        // reached — this is a worker thread, so waiting here costs the commit
        // path nothing.
        for attempt in 0..WARM_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(WARM_RETRY_DELAY);
            }
            if feed
                .warm_through(&key, &event.commit_id)
                .map_err(|error| error.to_string())?
            {
                return Ok(());
            }
        }
        // Still not visible. The index is warm up to the previous commit and
        // a reader will pick this one up itself, so the only thing that must
        // not happen is the watermark advancing past it.
        Err(format!(
            "commit {} is not visible to the feed yet",
            event.commit_id
        ))
    }
}

/// Register the feed: its Prolog handshake predicate, its routes with the
/// webserver, and its interest in commits.
pub fn register() {
    register_difflog_attach_store();
    terminusdb_webserver::server::register_router(route::router());
    terminusdb_webserver::commit_hooks::register_hook(Arc::new(DiffLogHook));
}
