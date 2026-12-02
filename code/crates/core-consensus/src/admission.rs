//! Where a consensus-origin proposed value is kept at the per-`(height, round)` cap.

use std::collections::BTreeMap;

use derive_where::derive_where;

use malachitebft_core_types::{Context, Round, ValueId};

use crate::full_proposal::MAX_PROPOSALS_PER_ROUND;

/// Where an admitted proposed value is retained in the full-proposal keeper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProposedValueStorage {
    /// Retain the value at its source round and pair it with matching proposals at this height.
    SourceRoundAndMatchingEntries,
    /// Retain the value at a round where it has a polka certificate. Only the certified value can
    /// grow that round's bucket through this path, and at most one value can hold a polka per round,
    /// so the bucket retains at most `MAX_PROPOSALS_PER_ROUND + 1` entries.
    PolkaRoundOnly(Round),
    /// Update matching entries across the height without growing the source-round bucket.
    MatchingEntriesOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ProposedValueStorageError {
    /// The source-round bucket is full, and no matching entry or polka certificate is available.
    #[error(
        "the source-round bucket is full, and no matching entry or polka certificate is available"
    )]
    NoBoundedPlacement,
}

/// What the per-round cap reads about the keeper's entries and the polka certificates.
pub(crate) trait PerRoundCapView<Ctx: Context> {
    /// Whether storing `value_id` at `(height, round)` would append a distinct entry to a bucket
    /// that is already full.
    fn would_append_distinct(
        &self,
        height: Ctx::Height,
        round: Round,
        value_id: &ValueId<Ctx>,
    ) -> bool;

    /// Whether an entry at any round of `height` references `value_id`.
    fn has_matching_entry(&self, height: Ctx::Height, value_id: &ValueId<Ctx>) -> bool;

    /// A round of `height` where `value_id` holds a polka certificate, checking `preferred_round`
    /// first and then every round in ascending order.
    fn polka_round(
        &self,
        height: Ctx::Height,
        preferred_round: Round,
        value_id: &ValueId<Ctx>,
    ) -> Option<Round>;
}

/// Select where to retain a consensus-origin proposed value, or reject it if no bounded placement
/// exists.
pub(crate) fn proposed_value_storage<Ctx: Context>(
    view: &impl PerRoundCapView<Ctx>,
    height: Ctx::Height,
    round: Round,
    value_id: &ValueId<Ctx>,
) -> Result<ProposedValueStorage, ProposedValueStorageError> {
    if !view.would_append_distinct(height, round, value_id) {
        return Ok(ProposedValueStorage::SourceRoundAndMatchingEntries);
    }

    if view.has_matching_entry(height, value_id) {
        return Ok(ProposedValueStorage::MatchingEntriesOnly);
    }

    view.polka_round(height, round, value_id)
        .map(ProposedValueStorage::PolkaRoundOnly)
        .ok_or(ProposedValueStorageError::NoBoundedPlacement)
}

/// A snapshot of what consensus would keep at the per-`(height, round)` cap, so the application
/// can skip validating and storing a proposed value that consensus would drop.
///
/// [`admit`](Self::admit) applies the rule the proposed-value handler applies to values received
/// through consensus, and records where an admitted value would be kept, so a batch of values is
/// checked against the cap as a whole. The default snapshot admits every value.
///
/// The snapshot does not include values the application has handed to consensus that consensus
/// has not processed yet. Before checking a new value, call `admit` for each value the
/// application already holds for the height, so that those values count toward the cap.
#[derive_where(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValueAdmission<Ctx: Context> {
    /// The height of the snapshot, or `None` for a snapshot that admits every value.
    height: Option<Ctx::Height>,
    /// The value ids of the entries at each round.
    rounds: BTreeMap<Round, Vec<ValueId<Ctx>>>,
    /// The value holding a polka certificate at each round.
    polkas: BTreeMap<Round, ValueId<Ctx>>,
}

impl<Ctx: Context> ValueAdmission<Ctx> {
    pub(crate) fn new(
        height: Ctx::Height,
        rounds: BTreeMap<Round, Vec<ValueId<Ctx>>>,
        polkas: BTreeMap<Round, ValueId<Ctx>>,
    ) -> Self {
        Self {
            height: Some(height),
            rounds,
            polkas,
        }
    }

    /// The height the snapshot covers, or `None` for a snapshot that admits every value.
    ///
    /// [`admit`](Self::admit) admits every value at another height. A value for a later height
    /// than the snapshot's is one consensus has not started yet.
    pub fn height(&self) -> Option<Ctx::Height> {
        self.height
    }

    /// Whether consensus would keep a value with `value_id` received for `(height, round)`.
    ///
    /// An admitted value is recorded where consensus would keep it, so later calls on the same
    /// snapshot count it toward the cap. Every value at a height other than the snapshot's is
    /// admitted.
    pub fn admit(&mut self, height: Ctx::Height, round: Round, value_id: &ValueId<Ctx>) -> bool {
        if self.height.as_ref() != Some(&height) {
            return true;
        }

        match proposed_value_storage(self, height, round, value_id) {
            Ok(ProposedValueStorage::SourceRoundAndMatchingEntries) => {
                self.record(round, value_id);
                true
            }
            Ok(ProposedValueStorage::PolkaRoundOnly(polka_round)) => {
                self.record(polka_round, value_id);
                true
            }
            Ok(ProposedValueStorage::MatchingEntriesOnly) => true,
            Err(ProposedValueStorageError::NoBoundedPlacement) => false,
        }
    }

    /// Record an entry for `value_id` at `round`, as storing the value there would.
    fn record(&mut self, round: Round, value_id: &ValueId<Ctx>) {
        let value_ids = self.rounds.entry(round).or_default();
        if !value_ids.contains(value_id) {
            value_ids.push(value_id.clone());
        }
    }
}

impl<Ctx: Context> PerRoundCapView<Ctx> for ValueAdmission<Ctx> {
    fn would_append_distinct(
        &self,
        height: Ctx::Height,
        round: Round,
        value_id: &ValueId<Ctx>,
    ) -> bool {
        self.height.as_ref() == Some(&height)
            && self.rounds.get(&round).is_some_and(|value_ids| {
                value_ids.len() >= MAX_PROPOSALS_PER_ROUND && !value_ids.contains(value_id)
            })
    }

    fn has_matching_entry(&self, height: Ctx::Height, value_id: &ValueId<Ctx>) -> bool {
        self.height.as_ref() == Some(&height)
            && self
                .rounds
                .values()
                .any(|value_ids| value_ids.contains(value_id))
    }

    fn polka_round(
        &self,
        height: Ctx::Height,
        preferred_round: Round,
        value_id: &ValueId<Ctx>,
    ) -> Option<Round> {
        if self.height.as_ref() != Some(&height) {
            return None;
        }

        if self.polkas.get(&preferred_round) == Some(value_id) {
            return Some(preferred_round);
        }

        self.polkas
            .iter()
            .find(|(_, polka_value_id)| *polka_value_id == value_id)
            .map(|(round, _)| *round)
    }
}
