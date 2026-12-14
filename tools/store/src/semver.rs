//! Semantic version order (semver.org §11), for "the new version is greater
//! than the published one". Build metadata (+…) is ignored, a pre-release
//! sorts before its release.

use crate::util::Result;
use anyhow::bail;
use regex::Regex;
use std::cmp::Ordering;
use std::sync::LazyLock;

static SEMVER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*)(?:\.(?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*))*))?(?:\+([0-9a-zA-Z-]+(?:\.[0-9a-zA-Z-]+)*))?$")
        .unwrap()
});

pub struct Parsed {
    nums: [f64; 3],
    pre: Vec<String>,
}

pub fn parse_semver(v: &str) -> Option<Parsed> {
    let m = SEMVER.captures(v)?;
    let n = |i: usize| m[i].parse::<f64>().unwrap_or(f64::INFINITY);
    Some(Parsed {
        nums: [n(1), n(2), n(3)],
        pre: m.get(4).map(|p| p.as_str().split('.').map(String::from).collect()).unwrap_or_default(),
    })
}

pub fn is_semver(v: &str) -> bool {
    parse_semver(v).is_some()
}

/// Ordering of two versions; an error on a version that is not semver.
pub fn compare_semver(a: &str, b: &str) -> Result<Ordering> {
    let Some(x) = parse_semver(a) else { bail!("not a semantic version: {a}") };
    let Some(y) = parse_semver(b) else { bail!("not a semantic version: {b}") };
    for k in 0..3 {
        if x.nums[k] != y.nums[k] {
            return Ok(if x.nums[k] < y.nums[k] { Ordering::Less } else { Ordering::Greater });
        }
    }
    if x.pre.is_empty() || y.pre.is_empty() {
        return Ok(if x.pre.len() == y.pre.len() {
            Ordering::Equal
        } else if x.pre.is_empty() {
            Ordering::Greater
        } else {
            Ordering::Less
        });
    }
    for i in 0..x.pre.len().max(y.pre.len()) {
        let (Some(p), Some(q)) = (x.pre.get(i), y.pre.get(i)) else {
            return Ok(if x.pre.get(i).is_none() { Ordering::Less } else { Ordering::Greater });
        };
        let pn = !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit());
        let qn = !q.is_empty() && q.bytes().all(|c| c.is_ascii_digit());
        if pn && qn {
            let (a, b) = (p.parse::<f64>().unwrap_or(0.0), q.parse::<f64>().unwrap_or(0.0));
            if a != b {
                return Ok(if a < b { Ordering::Less } else { Ordering::Greater });
            }
        } else if pn != qn {
            return Ok(if pn { Ordering::Less } else { Ordering::Greater });
        } else if p != q {
            return Ok(if p < q { Ordering::Less } else { Ordering::Greater });
        }
    }
    Ok(Ordering::Equal)
}

/// The greatest of `versions`, or None for none.
pub fn max_semver<'a>(versions: impl IntoIterator<Item = &'a str>) -> Result<Option<String>> {
    let mut best: Option<&str> = None;
    for v in versions {
        if best.is_none() || compare_semver(v, best.unwrap())? == Ordering::Greater {
            best = Some(v);
        }
    }
    Ok(best.map(String::from))
}

/// Versions sorted newest first.
pub fn sort_semver_desc(versions: &[String]) -> Vec<String> {
    let mut v = versions.to_vec();
    v.sort_by(|a, b| compare_semver(b, a).unwrap_or(Ordering::Equal));
    v
}
