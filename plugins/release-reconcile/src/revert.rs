//! Which commits of a range are still in effect.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regress::Regex;
use serde_json::Value;

use crate::text::{items, strings};

/// `git revert -m N` adds the mainline it kept: "This reverts commit X,
/// reversing\nchanges made to P."
static REVERT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"This reverts commit ([0-9a-f]{40,64})(?:,\s+reversing\s+changes\s+made\s+to\s+([0-9a-f]{40,64}))?",
    )
    .expect("a valid pattern")
});

/// What a commit undoes.
struct Revert {
    target: String,
    mainline: Option<String>,
}

pub struct Commit<'a> {
    pub sha: &'a str,
    pub parents: Vec<&'a str>,
    pub subject: &'a str,
    pub body: &'a str,
    pub committed_at: &'a Value,
    reverts: Vec<Revert>,
}

impl Commit<'_> {
    pub fn is_revert(&self) -> bool {
        !self.reverts.is_empty()
    }
}

/// The commits of a collected range.
pub fn commits(range: Option<&Value>) -> Vec<Commit<'_>> {
    items(range.map_or(&Value::Null, |r| &r["commits"]))
        .iter()
        .map(|c| {
            let body = c["body"].as_str().unwrap_or("");
            let group = |m: &regress::Match, i| m.group(i).map(|r| body[r].to_owned());
            let reverts = REVERT.find_iter(body).filter_map(|m| {
                Some(Revert {
                    target: group(&m, 1)?,
                    mainline: group(&m, 2),
                })
            });
            Commit {
                sha: c["sha"].as_str().unwrap_or(""),
                parents: strings(&c["parents"]),
                subject: c["subject"].as_str().unwrap_or(""),
                body,
                committed_at: &c["committedAt"],
                reverts: reverts.collect(),
            }
        })
        .collect()
}

/// Ordered by how much it overrides: a later state replaces an earlier one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    Active,
    Unknown,
    Reverted,
}

type Reverters<'a> = HashMap<&'a str, Vec<(&'a str, Option<&'a str>)>>;

/// Undone by an active revert of this very commit? Unknown when a revert's own state is unknown.
fn own<'a>(sha: &'a str, reverters: &Reverters<'a>, memo: &mut HashMap<&'a str, State>) -> State {
    if let Some(s) = memo.get(sha) {
        return *s;
    }
    memo.insert(sha, State::Unknown); // a cycle (impossible for real SHAs) stays unknown
    let mut state = State::Active;
    for (by, _) in reverters.get(sha).into_iter().flatten() {
        match own(by, reverters, memo) {
            State::Active => {
                state = State::Reverted;
                break;
            }
            State::Unknown => state = State::Unknown,
            State::Reverted => {}
        }
    }
    memo.insert(sha, state);
    state
}

/// In-range ancestors of `start` (itself included).
fn reach<'a>(start: &'a str, by_sha: &HashMap<&'a str, &Commit<'a>>) -> HashSet<&'a str> {
    let mut seen = HashSet::new();
    let mut stack = vec![start];
    while let Some(sha) = stack.pop() {
        if let Some(c) = by_sha.get(sha)
            && seen.insert(sha)
        {
            stack.extend(&c.parents);
        }
    }
    seen
}

/// The effective state of each commit of a range.
///
/// A revert takes effect only while it is itself active, so reverting a revert
/// restores its target. A reverted merge also reverts what its other parents
/// brought in, relative to the mainline the revert names; a merge revert whose
/// mainline is not stated or is not one of the merge's parents leaves those
/// commits unknown. Targets outside the range are not evaluated.
pub fn effective_states<'a>(commits: &'a [Commit<'a>]) -> HashMap<&'a str, State> {
    let by_sha: HashMap<&str, &Commit> = commits.iter().map(|c| (c.sha, c)).collect();
    let mut reverters: Reverters = HashMap::new();
    for c in commits {
        for r in &c.reverts {
            if by_sha.contains_key(r.target.as_str()) && r.target != c.sha {
                let entry = reverters.entry(r.target.as_str()).or_default();
                entry.push((c.sha, r.mainline.as_deref()));
            }
        }
    }
    let mut memo = HashMap::new();
    let mut states: HashMap<&str, State> = commits
        .iter()
        .map(|c| (c.sha, own(c.sha, &reverters, &mut memo)))
        .collect();
    let mut mark = |sha: &str, s: State| {
        if let Some(state) = states.get_mut(sha) {
            *state = s.max(*state);
        }
    };
    for m in commits.iter().filter(|m| m.parents.len() > 1) {
        for (by, mainline) in reverters.get(m.sha).into_iter().flatten() {
            let effect = match own(by, &reverters, &mut memo) {
                State::Reverted => continue, // the revert was itself reverted: what the merge brought is back
                State::Active => State::Reverted,
                State::Unknown => State::Unknown,
            };
            let sides: Vec<_> = m.parents.iter().map(|p| reach(p, &by_sha)).collect();
            if let Some(main) = m.parents.iter().position(|p| Some(*p) == *mainline) {
                for (_, side) in sides.iter().enumerate().filter(|(i, _)| *i != main) {
                    side.difference(&sides[main]).for_each(|x| mark(x, effect));
                }
            } else {
                // Which side was kept is not established: everything not common to all parents is unknown.
                for x in sides.iter().flatten() {
                    if !sides.iter().all(|o| o.contains(x)) {
                        mark(x, State::Unknown);
                    }
                }
            }
        }
    }
    states
}
