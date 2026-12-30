//! Which requests may overlap (ADR-0050 W4).
//!
//! A mount's requests arrive in an order, and until W4 each was answered
//! before the next was read. Now a save waits for the disk while others are
//! read. Two requests about different files may be answered in any order;
//! two about the same file may not, since each asks what the file is and
//! then acts on the answer. So a request claims the paths it asks about,
//! and waits for the requests before it that claimed one of them.

use leyline_cli_lib::daemon::db_pool::off_the_runtime;
use parking_lot::{Condvar, Mutex};

/// What a request does with a path it claims.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Use {
    /// Asks what is there. Any number may ask at once.
    Look,
    /// Asks what is there and what each entry of it is: a directory that is
    /// listed with its entries' attributes.
    List,
    /// Changes what is there, and nothing under it.
    Change,
    /// Changes what is there and everything under it: a directory that moves.
    ChangeTree,
}

/// One claimed path.
type Span = (String, Use);

/// The requests being answered, and those waiting for one of them.
#[derive(Default)]
pub(crate) struct Claims {
    line: Mutex<Line>,
    left: Condvar,
}

/// The claims in the order they were made. A claim is granted when none
/// before it conflicts, so nothing waits for a request that came later: no
/// claim waits forever, and no two wait for each other. The claim that is
/// waited for may itself wait for the store's writer, so a wait is made off
/// the runtime: the host's NFS requests are tasks of the daemon's.
#[derive(Default)]
struct Line {
    next: u64,
    claims: Vec<(u64, Vec<Span>)>,
}

/// A granted claim, given up when dropped. A request makes at most one:
/// a second would wait for the first.
pub(crate) struct Claim<'a> {
    claims: &'a Claims,
    ticket: u64,
}

impl Claims {
    /// Claim every path of `spans`, waiting for the claims made before this
    /// one that conflict with it.
    pub(crate) fn claim(&self, spans: Vec<Span>) -> Claim<'_> {
        let mut line = self.line.lock();
        let ticket = line.next;
        line.next += 1;
        line.claims.push((ticket, spans));
        if line.blocked(ticket) {
            off_the_runtime(|| {
                while line.blocked(ticket) {
                    self.left.wait(&mut line);
                }
            });
        }
        Claim {
            claims: self,
            ticket,
        }
    }
}

impl Line {
    /// Whether a claim made before `ticket` conflicts with it.
    fn blocked(&self, ticket: u64) -> bool {
        let mine = self.claims.iter().position(|(t, _)| *t == ticket);
        let (earlier, rest) = self.claims.split_at(mine.unwrap_or(0));
        rest.first().is_some_and(|(_, mine)| {
            earlier
                .iter()
                .any(|(_, theirs)| theirs.iter().any(|t| mine.iter().any(|m| conflict(t, m))))
        })
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut line = self.claims.line.lock();
        line.claims.retain(|(ticket, _)| *ticket != self.ticket);
        drop(line);
        self.claims.left.notify_all();
    }
}

/// Whether two claimed paths may not be used at once.
fn conflict(a: &Span, b: &Span) -> bool {
    let asks = |used| matches!(used, Use::Look | Use::List);
    if asks(a.1) && asks(b.1) {
        return false;
    }
    a.0 == b.0 || holds(a, &b.0) || holds(b, &a.0)
}

/// Whether `span` takes in `path`, which is under it.
fn holds((dir, used): &Span, path: &str) -> bool {
    match used {
        Use::Look | Use::Change => false,
        Use::List => path.rsplit_once('/').map_or("", |(above, _)| above) == dir,
        Use::ChangeTree => path
            .strip_prefix(dir.as_str())
            .is_some_and(|rest| dir.is_empty() || rest.starts_with('/')),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::Use::{Change, ChangeTree, List, Look};
    use super::*;

    fn span(path: &str, used: Use) -> Span {
        (path.to_string(), used)
    }

    #[test]
    fn only_uses_of_one_path_conflict_and_two_looks_never_do() {
        let cases = [
            ("a", Look, "a", Look, false),
            ("a", Look, "a", Change, true),
            ("a", Change, "a", Change, true),
            ("a", Change, "b", Change, false),
            // A directory's own node is not what is under it.
            ("d", Look, "d/a", Change, false),
            ("d", Change, "d/a", Change, false),
            ("d", ChangeTree, "d/a", Look, true),
            ("d", ChangeTree, "d/e/a", Change, true),
            ("d/a", ChangeTree, "d", Look, false),
            ("d", ChangeTree, "d/e", ChangeTree, true),
            // A name that begins with another is not under it.
            ("d", ChangeTree, "da", Change, false),
            ("d", ChangeTree, "d.go", Change, false),
            ("", ChangeTree, "a", Look, true),
            ("", Look, "a", Change, false),
            // A listing asks about each entry of the directory, and no more.
            ("d", List, "d", Look, false),
            ("d", List, "d", Change, true),
            ("d", List, "d/a", List, false),
            ("d", List, "d/a", Change, true),
            ("d", List, "d/a", ChangeTree, true),
            ("d", List, "d/e/a", Change, false),
            ("d", List, "da", Change, false),
            ("d/e", List, "d", ChangeTree, true),
            ("", List, "a", Change, true),
            ("", List, "d/a", Change, false),
        ];
        for (a, use_a, b, use_b, conflicts) in cases {
            let (a, b) = (span(a, use_a), span(b, use_b));
            assert_eq!(conflict(&a, &b), conflicts, "{a:?} and {b:?}");
            assert_eq!(conflict(&b, &a), conflicts, "{b:?} and {a:?}");
        }
    }

    /// Claim `spans` on a thread of its own, answering on the channel once
    /// granted and giving the claim up when the returned sender is dropped.
    fn claim(claims: &Arc<Claims>, spans: Vec<Span>) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let before = claims.line.lock().next;
        let (granted, wait) = mpsc::channel();
        let (keep, done) = mpsc::channel::<()>();
        let theirs = Arc::clone(claims);
        std::thread::spawn(move || {
            let _claim = theirs.claim(spans);
            granted.send(()).unwrap();
            let _ = done.recv();
        });
        // In line before this returns, so the order is the test's.
        while claims.line.lock().next == before {
            std::thread::yield_now();
        }
        (wait, keep)
    }

    const GRANTED: Duration = Duration::from_secs(10);
    const WAITS: Duration = Duration::from_millis(50);

    #[test]
    fn a_claim_waits_for_the_ones_before_it_and_for_no_other() {
        let claims = Arc::new(Claims::default());
        let (first, first_done) = claim(&claims, vec![span("a", Change)]);
        first.recv_timeout(GRANTED).unwrap();
        // Both ends of a move wait for the save of one of them.
        let moved = vec![span("a", ChangeTree), span("b", ChangeTree)];
        let (second, second_done) = claim(&claims, moved);
        assert!(second.recv_timeout(WAITS).is_err());
        // One that came later waits for the move, though it is not granted
        // yet, and another file for neither.
        let (third, _third_done) = claim(&claims, vec![span("b", Look)]);
        assert!(third.recv_timeout(WAITS).is_err());
        let (other, _other_done) = claim(&claims, vec![span("c", Change)]);
        other.recv_timeout(GRANTED).unwrap();

        drop(first_done);
        second.recv_timeout(GRANTED).unwrap();
        assert!(third.recv_timeout(WAITS).is_err());
        drop(second_done);
        third.recv_timeout(GRANTED).unwrap();
    }
}
