use std::collections::HashMap;

use libp2p::{identify, PeerId, Swarm};
use rand::seq::SliceRandom;

use crate::DiscoveryClient;

use super::selector::{Selection, Selector};

/// Selects outbound candidates by descending peer score.
///
/// Peers without a known score are ranked last. Ties are broken randomly so that
/// equally-scored peers are chosen fairly across selections.
#[derive(Debug)]
pub struct ScoreSelector;

impl ScoreSelector {
    pub fn new() -> Self {
        ScoreSelector
    }
}

/// Ranks `candidates` by descending score, treating an absent score as the lowest.
///
/// The sort is stable, so the input order is preserved among peers with equal scores.
pub(crate) fn rank_by_score<F>(mut candidates: Vec<PeerId>, score_of: F) -> Vec<PeerId>
where
    F: Fn(&PeerId) -> Option<f64>,
{
    candidates.sort_by(|a, b| {
        let a_score = score_of(a).unwrap_or(f64::MIN);
        let b_score = score_of(b).unwrap_or(f64::MIN);
        b_score.total_cmp(&a_score)
    });
    candidates
}

/// Returns the highest-scored trusted candidate, or `None` when no candidate is trusted.
///
/// Trust is classified first and the score only ranks the candidates that pass, so an
/// untrusted peer is never returned however it scores.
pub(crate) fn best_trusted_peer<T, F>(
    candidates: Vec<PeerId>,
    is_trusted: T,
    score_of: F,
) -> Option<PeerId>
where
    T: Fn(&PeerId) -> bool,
    F: Fn(&PeerId) -> Option<f64>,
{
    let trusted: Vec<PeerId> = candidates
        .into_iter()
        .filter(|peer_id| is_trusted(peer_id))
        .collect();

    rank_by_score(trusted, score_of).into_iter().next()
}

/// Ranks `candidates` by descending score and returns the top `n` as a [`Selection`].
///
/// See [`Selection::classify`] for how the result is classified.
pub(crate) fn select_by_score<F>(
    candidates: Vec<PeerId>,
    n: usize,
    score_of: F,
) -> Selection<PeerId>
where
    F: Fn(&PeerId) -> Option<f64>,
{
    let selected: Vec<PeerId> = rank_by_score(candidates, score_of)
        .into_iter()
        .take(n)
        .collect();

    Selection::classify(selected, n)
}

impl<C> Selector<C> for ScoreSelector
where
    C: DiscoveryClient,
{
    fn try_select_n_outbound_candidates(
        &mut self,
        swarm: &mut Swarm<C>,
        discovered: &HashMap<PeerId, identify::Info>,
        excluded: Vec<PeerId>,
        n: usize,
    ) -> Selection<PeerId> {
        let mut candidates: Vec<PeerId> = discovered
            .keys()
            .filter(|peer_id| !excluded.contains(peer_id))
            .cloned()
            .collect();

        // Shuffle first so that peers with equal (or absent) scores are ordered fairly;
        // the subsequent stable sort keeps this order within each score group.
        let mut rng = rand::thread_rng();
        candidates.shuffle(&mut rng);

        select_by_score(candidates, n, |peer_id| {
            swarm.behaviour().peer_score(peer_id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_higher_scores_first() {
        let high = PeerId::random();
        let mid = PeerId::random();
        let low = PeerId::random();
        let scores = HashMap::from([(high, 100.0), (mid, 10.0), (low, 1.0)]);

        let ranked = rank_by_score(vec![low, high, mid], |p| scores.get(p).copied());

        assert_eq!(ranked, vec![high, mid, low]);
    }

    #[test]
    fn ranks_peers_without_score_last() {
        let scored = PeerId::random();
        let unknown = PeerId::random();
        let scores = HashMap::from([(scored, 5.0)]);

        let ranked = rank_by_score(vec![unknown, scored], |p| scores.get(p).copied());

        assert_eq!(ranked, vec![scored, unknown]);
    }

    #[test]
    fn preserves_input_order_for_equal_scores() {
        let first = PeerId::random();
        let second = PeerId::random();
        let scores = HashMap::from([(first, 7.0), (second, 7.0)]);

        let ranked = rank_by_score(vec![first, second], |p| scores.get(p).copied());

        assert_eq!(ranked, vec![first, second]);
    }

    #[test]
    fn best_trusted_peer_ignores_untrusted_candidates() {
        let trusted = PeerId::random();
        let untrusted = PeerId::random();
        // The untrusted peer outscores the trusted one.
        let scores = HashMap::from([(trusted, 1.0), (untrusted, 100.0)]);

        let best = best_trusted_peer(
            vec![untrusted, trusted],
            |p| p == &trusted,
            |p| scores.get(p).copied(),
        );

        assert_eq!(best, Some(trusted));
    }

    #[test]
    fn best_trusted_peer_ranks_among_trusted_candidates() {
        let high = PeerId::random();
        let low = PeerId::random();
        let scores = HashMap::from([(high, 100.0), (low, 1.0)]);

        let best = best_trusted_peer(vec![low, high], |_| true, |p| scores.get(p).copied());

        assert_eq!(best, Some(high));
    }

    #[test]
    fn best_trusted_peer_returns_none_when_no_candidate_is_trusted() {
        let scores: HashMap<PeerId, f64> = HashMap::new();

        let best = best_trusted_peer(
            vec![PeerId::random(), PeerId::random()],
            |_| false,
            |p| scores.get(p).copied(),
        );

        assert_eq!(best, None);
    }

    #[test]
    fn repeated_churn_never_promotes_an_untrusted_peer() {
        // Stands in for an inbound set held entirely by untrusted peers that keeps being
        // refilled after each outbound disconnect. No amount of churn may yield a
        // promotion, whatever the peers score.
        let mut scores: HashMap<PeerId, f64> = HashMap::new();
        let mut candidates: Vec<PeerId> = Vec::new();

        for round in 0..50 {
            let peer = PeerId::random();
            scores.insert(peer, f64::from(round));
            candidates.push(peer);

            let best = best_trusted_peer(candidates.clone(), |_| false, |p| scores.get(p).copied());

            assert_eq!(best, None, "untrusted peer promoted on churn round {round}");
        }
    }

    #[test]
    fn select_returns_none_when_zero_requested() {
        let scores: HashMap<PeerId, f64> = HashMap::new();
        let selection = select_by_score(vec![PeerId::random()], 0, |p| scores.get(p).copied());

        assert!(matches!(selection, Selection::None));
    }

    #[test]
    fn select_returns_none_when_no_candidates() {
        let scores: HashMap<PeerId, f64> = HashMap::new();
        let selection = select_by_score(vec![], 3, |p| scores.get(p).copied());

        assert!(matches!(selection, Selection::None));
    }

    #[test]
    fn select_returns_only_when_fewer_than_requested() {
        let peer = PeerId::random();
        let scores = HashMap::from([(peer, 1.0)]);

        let selection = select_by_score(vec![peer], 3, |p| scores.get(p).copied());

        match selection {
            Selection::Only(peers) => assert_eq!(peers, vec![peer]),
            _ => panic!("expected Selection::Only"),
        }
    }

    #[test]
    fn select_returns_exactly_top_n_by_score() {
        let high = PeerId::random();
        let mid = PeerId::random();
        let low = PeerId::random();
        let scores = HashMap::from([(high, 100.0), (mid, 10.0), (low, 1.0)]);

        let selection = select_by_score(vec![low, high, mid], 2, |p| scores.get(p).copied());

        match selection {
            Selection::Exactly(peers) => assert_eq!(peers, vec![high, mid]),
            _ => panic!("expected Selection::Exactly"),
        }
    }
}
