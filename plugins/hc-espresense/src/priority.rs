//! Whose room it is: the person whose room scene applies.
//!
//! Each room may rank people (first = the room's primary person) and let
//! some of them override. The room is held by one person:
//!
//! - **An empty room** goes to whoever arrives (several at once: the
//!   highest-ranked, then the first to arrive).
//! - **Someone arriving while another holds it** doesn't take it: first in
//!   keeps it, **unless** the newcomer ranks higher and may override.
//! - **The holder leaving** hands it to the highest-ranked person still
//!   there; people not ranked come after everyone ranked, in the order they
//!   arrived. Nobody left: the room is empty.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// A room's people, as the household set them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ranking {
    /// Tracked ids, most important first.
    #[serde(default)]
    pub ranks: Vec<String>,
    /// Those who take the room from a lower-ranked holder on arriving.
    #[serde(default)]
    pub overrides: BTreeSet<String>,
}

impl Ranking {
    fn rank(&self, id: &str) -> usize {
        self.ranks
            .iter()
            .position(|r| r == id)
            .unwrap_or(usize::MAX)
    }
}

/// Who holds the room now. `present` is everyone in it, in the order they
/// arrived; `arrived` is those who came in since the last decision.
pub fn holder(
    current: Option<&str>,
    present: &[String],
    arrived: &[String],
    ranking: &Ranking,
) -> Option<String> {
    let still_here = current.filter(|h| present.iter().any(|p| p == h));
    match still_here {
        Some(h) => {
            // The highest-ranked newcomer who outranks the holder and may
            // override takes it; anyone else waits their turn.
            let taker = arrived
                .iter()
                .filter(|a| present.contains(a))
                .filter(|a| ranking.overrides.contains(*a) && ranking.rank(a) < ranking.rank(h))
                .min_by_key(|a| ranking.rank(a));
            Some(taker.cloned().unwrap_or_else(|| h.to_string()))
        }
        // Empty, or the holder left: the best of those there, ties by arrival.
        None => present
            .iter()
            .enumerate()
            .min_by_key(|(i, p)| (ranking.rank(p), *i))
            .map(|(_, p)| p.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }
    fn ranking(ranks: &[&str], overrides: &[&str]) -> Ranking {
        Ranking {
            ranks: v(ranks),
            overrides: overrides.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn whoever_comes_into_an_empty_room_has_it() {
        let r = ranking(&["alex", "sam"], &[]);
        assert_eq!(
            holder(None, &v(&["sam"]), &v(&["sam"]), &r).as_deref(),
            Some("sam")
        );
        assert_eq!(holder(None, &[], &[], &r), None);
    }

    #[test]
    fn two_at_once_go_by_rank_then_arrival() {
        let r = ranking(&["alex", "sam"], &[]);
        assert_eq!(
            holder(None, &v(&["sam", "alex"]), &v(&["sam", "alex"]), &r).as_deref(),
            Some("alex")
        );
        // Neither ranked: the first to arrive.
        assert_eq!(
            holder(None, &v(&["kim", "lee"]), &v(&["kim", "lee"]), &r).as_deref(),
            Some("kim")
        );
    }

    #[test]
    fn the_primary_in_first_keeps_it() {
        let r = ranking(&["alex", "sam"], &[]);
        let h = holder(Some("alex"), &v(&["alex", "sam"]), &v(&["sam"]), &r);
        assert_eq!(h.as_deref(), Some("alex"));
    }

    #[test]
    fn first_in_keeps_it_from_a_higher_rank_without_override() {
        let r = ranking(&["alex", "sam"], &[]);
        let h = holder(Some("sam"), &v(&["sam", "alex"]), &v(&["alex"]), &r);
        assert_eq!(h.as_deref(), Some("sam"));
    }

    #[test]
    fn a_higher_rank_with_override_takes_it() {
        let r = ranking(&["alex", "sam"], &["alex"]);
        let h = holder(Some("sam"), &v(&["sam", "alex"]), &v(&["alex"]), &r);
        assert_eq!(h.as_deref(), Some("alex"));
        // Override doesn't let a lower rank take it.
        let r = ranking(&["alex", "sam"], &["sam"]);
        let h = holder(Some("alex"), &v(&["alex", "sam"]), &v(&["sam"]), &r);
        assert_eq!(h.as_deref(), Some("alex"));
        // An unranked holder gives way to any ranked overrider.
        let r = ranking(&["alex"], &["alex"]);
        let h = holder(Some("guest"), &v(&["guest", "alex"]), &v(&["alex"]), &r);
        assert_eq!(h.as_deref(), Some("alex"));
    }

    #[test]
    fn when_the_holder_leaves_the_highest_rank_left_has_it() {
        let r = ranking(&["alex", "sam", "kim"], &[]);
        // Sam held it; Alex came in later and waited; Sam leaves.
        let h = holder(Some("sam"), &v(&["kim", "alex"]), &[], &r);
        assert_eq!(h.as_deref(), Some("alex"));
        // Everyone leaves.
        assert_eq!(holder(Some("alex"), &[], &[], &r), None);
    }

    #[test]
    fn unranked_people_come_after_ranked_ones() {
        let r = ranking(&["sam"], &[]);
        let h = holder(Some("alex"), &v(&["guest", "sam"]), &[], &r);
        assert_eq!(h.as_deref(), Some("sam"));
    }
}
