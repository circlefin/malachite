//! For tallying all the votes for a single round

use derive_where::derive_where;

use malachitebft_core_types::{Context, NilOrVal, ValueId, Vote, VoteType};

use crate::count::VoteCount;
use crate::{Threshold, ThresholdParam, Weight};

/// Tracks all the votes for a single round
#[derive_where(Clone, Debug, PartialEq, Eq)]
pub struct RoundVotes<Ctx: Context> {
    /// The prevotes for this round.
    prevotes: VoteCount<Ctx>,
    /// The precommits for this round.
    precommits: VoteCount<Ctx>,
}

impl<Ctx: Context> RoundVotes<Ctx> {
    /// Create a new `RoundVotes` instance.
    pub fn new() -> Self {
        RoundVotes {
            prevotes: VoteCount::new(),
            precommits: VoteCount::new(),
        }
    }

    /// Return the prevotes for this round.
    pub fn prevotes(&self) -> &VoteCount<Ctx> {
        &self.prevotes
    }

    /// Return the precommits for this round.
    pub fn precommits(&self) -> &VoteCount<Ctx> {
        &self.precommits
    }

    /// Add a vote to the round, of the given type, from the given address,
    /// with the given value and weight.
    pub fn add_vote(&mut self, vote: &Ctx::Vote, weight: Weight) -> Weight {
        match vote.vote_type() {
            VoteType::Prevote => self.prevotes.add(vote, weight),
            VoteType::Precommit => self.precommits.add(vote, weight),
        }
    }

    /// Move a validator's tallied weight of the given type from `old_value` to
    /// `new_value`, used when a vote supersedes a conflicting earlier one.
    pub fn replace_vote(
        &mut self,
        vote_type: VoteType,
        old_value: &NilOrVal<ValueId<Ctx>>,
        new_value: &NilOrVal<ValueId<Ctx>>,
        weight: Weight,
    ) {
        match vote_type {
            VoteType::Prevote => self.prevotes.replace(old_value, new_value, weight),
            VoteType::Precommit => self.precommits.replace(old_value, new_value, weight),
        }
    }

    /// Get the weight of the vote of the given type for the given value.
    ///
    /// If there is no vote for that value, return 0.
    pub fn get_weight(&self, vote_type: VoteType, value: &NilOrVal<ValueId<Ctx>>) -> Weight {
        match vote_type {
            VoteType::Prevote => self.prevotes.get(value),
            VoteType::Precommit => self.precommits.get(value),
        }
    }

    /// Get the sum of the weights of the votes of the given type.
    pub fn weight_sum(&self, vote_type: VoteType) -> Weight {
        match vote_type {
            VoteType::Prevote => self.prevotes.sum(),
            VoteType::Precommit => self.precommits.sum(),
        }
    }

    /// Get the sum of the weights of all votes, regardless of type, for the given value.
    pub fn combined_weight(&self, value: &NilOrVal<ValueId<Ctx>>) -> Weight {
        self.prevotes.get(value) + self.precommits.get(value)
    }

    /// Return whether or not the threshold is met, ie. if we have a quorum for that threshold.
    pub fn is_threshold_met(
        &self,
        vote_type: VoteType,
        threshold: Threshold<ValueId<Ctx>>,
        param: ThresholdParam,
        total_weight: Weight,
    ) -> bool {
        match vote_type {
            VoteType::Prevote => self
                .prevotes
                .is_threshold_met(threshold, param, total_weight),

            VoteType::Precommit => self
                .precommits
                .is_threshold_met(threshold, param, total_weight),
        }
    }
}

impl<Ctx: Context> Default for RoundVotes<Ctx> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "round_votes_tests.rs"]
mod tests;
