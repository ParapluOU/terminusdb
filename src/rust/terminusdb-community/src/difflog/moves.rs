//! Which databases of an organization changed: one question for all of them.
//!
//! `GET /api/v1/feed/moves/{org}?epoch=E&after=N&wait=S`
//!
//! The diff log answers for one database, so a client that follows every
//! database of an organization asks one question per database, and nearly every
//! answer is "nothing". This says which of them to ask. The request stays open
//! until something moved after position `N`, or for `S` seconds:
//!
//! ```json
//! {"epoch": "…", "position": 42, "reset": false, "databases": ["people"]}
//! ```
//!
//! It is not a log and needs none: what is kept is the last move of each
//! database, so a client that was away is told each once, however long that was.
//! What was done to a database is in its diff log.
//!
//! **What it promises.** Every write of a database through this process, by
//! whatever route, is reported to whoever may read that database. A database can
//! be named when nothing in it changed. What it cannot report, a client has to
//! look for itself, seldom: a write by another process on the same store, and
//! the deletion of a database to somebody who is not the super user, who may
//! read it no longer by the time they are told.
//!
//! **`reset`** says that the position is not one of this process: it restarted,
//! or the client has none yet. The client then takes the position given, looks
//! at everything it follows once, and goes on from there. In that order nothing
//! is missed.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use terminusdb_store_prolog::terminus_store::store::moves::Moves;
use tokio::time::Instant;

use super::auth::{Authorizer, Denied, Identity};
use super::resolve::decode_label;

/// How long a request stays open where the client does not say, and at most.
/// Below what a proxy in between usually allows.
const DEFAULT_WAIT: u64 = 25;
const MAX_WAIT: u64 = 55;

#[derive(Deserialize, Default, Debug)]
pub struct Params {
    pub epoch: Option<String>,
    #[serde(default)]
    pub after: u64,
    pub wait: Option<u64>,
}

impl Params {
    fn wait(&self) -> Duration {
        Duration::from_secs(self.wait.unwrap_or(DEFAULT_WAIT).min(MAX_WAIT))
    }
}

#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct Moved {
    pub epoch: String,
    pub position: u64,
    pub reset: bool,
    pub databases: Vec<String>,
}

/// The databases of `org` among `labels`.
fn of_organization(labels: Vec<String>, org: &str) -> Vec<String> {
    labels
        .iter()
        .filter_map(|label| {
            let name = decode_label(label)?;
            let (of, db) = name.split_once('|')?;
            (of == org && !db.is_empty()).then(|| db.to_string())
        })
        .collect()
}

/// Wait for a move in `org` that `identity` may know of.
///
/// Waiting is done here and holds no thread. Reading the store, to authorize, is
/// done on the blocking pool: see the rule in [`super::route`].
pub async fn follow(
    moves: Arc<Moves>,
    authorizer: Arc<Authorizer>,
    identity: Identity,
    org: String,
    params: Params,
) -> Result<Moved, Denied> {
    let answer = |position, reset, databases| Moved {
        epoch: moves.epoch().to_string(),
        position,
        reset,
        databases,
    };
    let mut position = params.after;
    // A position ahead of ours cannot have come from here either.
    if params.epoch.as_deref() != Some(moves.epoch()) || position > moves.position() {
        return Ok(answer(moves.position(), true, Vec::new()));
    }
    let until = Instant::now() + params.wait();
    loop {
        let (labels, now) = moves.since(position);
        position = now;
        let moved = of_organization(labels, &org);
        if !moved.is_empty() {
            let (authorizer, identity, org) = (authorizer.clone(), identity.clone(), org.clone());
            let readable = tokio::task::spawn_blocking(move || {
                let mut readable = Vec::new();
                for db in moved {
                    match authorizer.authorize(&identity, &org, &db) {
                        Ok(()) => readable.push(db),
                        Err(Denied::Forbidden | Denied::Unauthenticated) => {}
                        // Not known is not "no": the client has to ask again
                        // from where it was.
                        Err(unavailable) => return Err(unavailable),
                    }
                }
                Ok(readable)
            })
            .await
            .map_err(|error| Denied::Unavailable(format!("feed task failed: {error}")))??;
            if !readable.is_empty() {
                return Ok(answer(position, false, readable));
            }
        }
        if tokio::time::timeout_at(until, moves.after(position))
            .await
            .is_err()
        {
            return Ok(answer(position, false, Vec::new()));
        }
    }
}

#[cfg(test)]
mod tests {
    use terminusdb_store_prolog::terminus_store::store::sync::SyncStore;

    use super::super::auth::tests::{bob, system_store};
    use super::*;

    /// Someone who may read `admin/people` and nothing else, unless they are
    /// the super user.
    struct Following {
        store: SyncStore,
        authorizer: Arc<Authorizer>,
        runtime: tokio::runtime::Runtime,
    }

    impl Following {
        fn new() -> Self {
            let store = system_store("terminusdb://system/data/UserDatabase/abc123");
            Following {
                authorizer: Arc::new(Authorizer::new(store.clone())),
                store,
                runtime: tokio::runtime::Runtime::new().unwrap(),
            }
        }

        fn ask(
            &self,
            who: Identity,
            org: &str,
            epoch: Option<&str>,
            after: u64,
            wait: u64,
        ) -> tokio::task::JoinHandle<Result<Moved, Denied>> {
            self.runtime.spawn(follow(
                self.store.moves().clone(),
                self.authorizer.clone(),
                who,
                org.to_string(),
                Params {
                    epoch: epoch.map(str::to_string),
                    after,
                    wait: Some(wait),
                },
            ))
        }

        fn told(&self, who: Identity, org: &str, after: u64, wait: u64) -> Moved {
            let epoch = self.store.moves().epoch().to_string();
            let asked = self.ask(who, org, Some(&epoch), after, wait);
            self.runtime.block_on(asked).unwrap().unwrap()
        }
    }

    #[test]
    fn who_has_no_position_here_is_given_one_at_once() {
        let it = Following::new();
        let here = it.store.moves().position();
        let epoch = it.store.moves().epoch().to_string();
        for (epoch, after) in [(None, 0), (Some("another"), 0), (Some(&*epoch), here + 1)] {
            let asked = it.ask(Identity::SuperUser, "admin", epoch, after, 50);
            let moved = it.runtime.block_on(asked).unwrap().unwrap();
            assert!(moved.reset);
            assert_eq!(here, moved.position);
            assert_eq!(it.store.moves().epoch(), moved.epoch);
        }
    }

    #[test]
    fn a_database_that_moves_ends_the_wait() {
        let it = Following::new();
        let from = it.store.moves().position();
        let epoch = it.store.moves().epoch().to_string();
        let asked = it.ask(Identity::SuperUser, "admin", Some(&epoch), from, 50);
        std::thread::sleep(Duration::from_millis(50));
        assert!(!asked.is_finished());

        it.store.create("admin%7ca%20b").unwrap();
        let moved = it.runtime.block_on(asked).unwrap().unwrap();
        assert_eq!(vec!["a b"], moved.databases);
        assert!(!moved.reset);

        // From there, nothing is told twice.
        let quiet = it.told(Identity::SuperUser, "admin", moved.position, 0);
        assert!(quiet.databases.is_empty() && !quiet.reset);
    }

    #[test]
    fn what_moved_in_between_is_told_without_waiting_and_once() {
        let it = Following::new();
        let from = it.store.moves().position();
        for label in ["admin%7cone", "admin%7ctwo", "other%7cthree"] {
            it.store.create(label).unwrap();
        }
        it.store.delete("admin%7cone").unwrap();
        let moved = it.told(Identity::SuperUser, "admin", from, 50);
        assert_eq!(vec!["two", "one"], moved.databases);
    }

    #[test]
    fn somebody_is_told_of_what_they_may_read_and_the_rest_is_passed_over() {
        let it = Following::new();
        let from = it.store.moves().position();
        it.store.create("admin%7csecret").unwrap();
        it.store.create("other%7cpeople").unwrap();
        // Not a word of either, but the position is past them.
        let moved = it.told(bob(), "admin", from, 0);
        assert!(moved.databases.is_empty());
        assert_eq!(from + 2, moved.position);

        it.store.create("admin%7cpeople").unwrap();
        assert_eq!(vec!["people"], it.told(bob(), "admin", from, 50).databases);
    }

    #[test]
    fn a_wait_is_bounded_whatever_is_asked() {
        let wait = |wait| Params { wait, ..Params::default() }.wait().as_secs();
        assert_eq!(DEFAULT_WAIT, wait(None));
        assert_eq!(MAX_WAIT, wait(Some(u64::MAX)));
        assert_eq!(0, wait(Some(0)));
    }
}
