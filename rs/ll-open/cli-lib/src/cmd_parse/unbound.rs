//! ADR-0050 W1: the count of unresolved references (`Head.unboundFacts`)
//! after a scoped pass, from the count before it.
//!
//! The count is the `node_refs` rows whose token no `node_defs` row has, and
//! counting them reads every reference in the store. A pass changes only the
//! rows of the files in its scope, so only a token those files reference or
//! define can change its part of the count:
//!
//! - defined before and after: it added nothing and adds nothing;
//! - defined neither before nor after: it adds the references the files
//!   gained and lost;
//! - defined only before, or only after: every reference to it in the store
//!   came into the count, or left it. Those rows are read, and they are the
//!   references the change unbound or bound.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;
use leyline_schema::{FileId, file_nid_range, lookup_file_id, nid_file_id};
use rusqlite::Connection;

use super::{UNBOUND_FACTS_KEY, get_meta};

/// The tokens a set of files references, with how often, and defines.
#[derive(Default)]
struct Tokens {
    refs: HashMap<String, i64>,
    defs: HashSet<String>,
}

fn tokens_of(conn: &Connection, files: &HashSet<FileId>) -> Result<Tokens> {
    let mut out = Tokens::default();
    let mut refs = conn.prepare_cached(
        "SELECT token, count(*) FROM node_refs WHERE nid BETWEEN ?1 AND ?2 GROUP BY token",
    )?;
    let mut defs =
        conn.prepare_cached("SELECT DISTINCT token FROM node_defs WHERE nid BETWEEN ?1 AND ?2")?;
    for file in files {
        let (lo, hi) = file_nid_range(*file);
        for row in refs.query_map([lo, hi], |r| Ok((r.get(0)?, r.get::<_, i64>(1)?)))? {
            let (token, n): (String, i64) = row?;
            *out.refs.entry(token).or_default() += n;
        }
        for token in defs.query_map([lo, hi], |r| r.get(0))? {
            out.defs.insert(token?);
        }
    }
    Ok(out)
}

fn files_of(conn: &Connection, paths: &[String]) -> Result<HashSet<FileId>> {
    let mut files = HashSet::with_capacity(paths.len());
    for path in paths {
        files.extend(lookup_file_id(conn, path)?);
    }
    Ok(files)
}

/// The recorded count, and what the files of a scope add to it, read before
/// the pass changes a row.
pub(super) struct Before {
    count: i64,
    tokens: Tokens,
}

impl Before {
    /// `None` when no count is recorded: the pass then counts every row.
    pub(super) fn read(conn: &Connection, paths: &[String]) -> Result<Option<Before>> {
        let recorded = get_meta(conn, UNBOUND_FACTS_KEY).ok().flatten();
        let Some(count) = recorded.and_then(|v| v.parse().ok()) else {
            return Ok(None);
        };
        let tokens = tokens_of(conn, &files_of(conn, paths)?)?;
        Ok(Some(Before { count, tokens }))
    }

    /// The count now that the pass has written its rows for `paths`, the
    /// scope [`Before::read`] was given. `None` when the recorded count was
    /// not one these rows can follow from.
    pub(super) fn advance(self, conn: &Connection, paths: &[String]) -> Result<Option<u64>> {
        let files = files_of(conn, paths)?;
        let (old, new) = (self.tokens, tokens_of(conn, &files)?);
        let touched: BTreeSet<&String> = (old.refs.keys().chain(&old.defs))
            .chain(new.refs.keys().chain(&new.defs))
            .collect();
        let mut count = self.count;
        for token in touched {
            let (was_defined, is_defined) = (old.defs.contains(token), new.defs.contains(token));
            if (was_defined && is_defined) || defined_outside(conn, token, &files)? {
                continue;
            }
            let gained = new.refs.get(token).copied().unwrap_or(0)
                - old.refs.get(token).copied().unwrap_or(0);
            count += match (was_defined, is_defined) {
                (true, _) => references(conn, token)?,
                (_, true) => gained - references(conn, token)?,
                _ => gained,
            };
        }
        Ok(u64::try_from(count).ok())
    }
}

/// Whether a file outside `files` defines `token`. Stops at the first.
fn defined_outside(conn: &Connection, token: &str, files: &HashSet<FileId>) -> Result<bool> {
    let mut stmt = conn.prepare_cached("SELECT nid FROM node_defs WHERE token = ?1")?;
    let mut rows = stmt.query([token])?;
    while let Some(row) = rows.next()? {
        if !nid_file_id(row.get(0)?).is_some_and(|f| files.contains(&f)) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn references(conn: &Connection, token: &str) -> Result<i64> {
    Ok(conn
        .prepare_cached("SELECT count(*) FROM node_refs WHERE token = ?1")?
        .query_row([token], |r| r.get(0))?)
}

/// The count over every row.
pub(super) fn count(conn: &Connection) -> Result<u64> {
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM node_refs WHERE token NOT IN (SELECT token FROM node_defs)",
        [],
        |r| r.get(0),
    )?;
    Ok(n as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_write::{Base, Grant, Proposed, propose};
    use proptest::prelude::*;

    const NAMES: [&str; 4] = ["Alpha", "Beta", "Gamma", "Delta"];

    /// A Go file that defines and calls functions named by index.
    fn go(defines: &[usize], calls: &[usize]) -> Vec<u8> {
        let mut text = String::from("package p\n");
        for d in defines {
            text += &format!("\nfunc {}() {{}}\n", NAMES[*d]);
        }
        text += "\nfunc caller() {\n";
        for c in calls {
            text += &format!("\t{}()\n", NAMES[*c]);
        }
        (text + "}\n").into_bytes()
    }

    /// `None` deletes the file.
    type Content = Option<(Vec<usize>, Vec<usize>)>;

    fn content() -> impl Strategy<Value = Content> {
        prop::option::weighted(
            0.8,
            (
                prop::collection::vec(0..NAMES.len(), 0..3),
                prop::collection::vec(0..NAMES.len(), 0..5),
            ),
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        /// Whatever a proposal does to its files, the count it records is
        /// the one a scan of every reference gives.
        #[test]
        fn the_recorded_count_is_the_count(
            passes in prop::collection::vec(
                prop::collection::btree_map(0..4usize, content(), 1..4),
                1..8,
            )
        ) {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("f0.go"), go(&[0], &[0, 1])).unwrap();
            let conn = Connection::open_in_memory().unwrap();
            crate::cmd_parse::parse_into_conn(&conn, dir.path(), None, None).unwrap();
            for pass in passes {
                let writes: Vec<Proposed> = pass
                    .iter()
                    .filter_map(|(i, content)| {
                        let path = format!("f{i}.go");
                        let held = crate::tree::entry(&conn, &path).unwrap();
                        match (content, held) {
                            (Some((d, c)), None) => Some(Proposed::create(path, go(d, c))),
                            (Some((d, c)), Some(_)) => {
                                Some(Proposed::write(path, Base::Any, go(d, c)))
                            }
                            (None, Some(_)) => Some(Proposed::delete(path, Base::Any)),
                            (None, None) => None,
                        }
                    })
                    .collect();
                if writes.is_empty() {
                    continue;
                }
                propose(&conn, &Grant::Whole, writes).unwrap();
                let recorded: u64 = get_meta(&conn, UNBOUND_FACTS_KEY)
                    .unwrap()
                    .unwrap()
                    .parse()
                    .unwrap();
                prop_assert_eq!(recorded, count(&conn).unwrap(), "after {:?}", pass);
            }
        }
    }

    /// A record these rows cannot follow from is not carried on: the pass
    /// counts again.
    #[test]
    fn a_record_that_goes_below_zero_is_counted_again() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f0.go"), go(&[], &[0, 1])).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        crate::cmd_parse::parse_into_conn(&conn, dir.path(), None, None).unwrap();
        crate::cmd_parse::set_meta(&conn, UNBOUND_FACTS_KEY, "0").unwrap();
        let write = Proposed::write("f0.go", Base::Any, go(&[], &[1]));
        propose(&conn, &Grant::Whole, vec![write]).unwrap();
        assert_eq!(count(&conn).unwrap(), 1);
        assert_eq!(
            get_meta(&conn, UNBOUND_FACTS_KEY).unwrap().as_deref(),
            Some("1")
        );
    }
}
