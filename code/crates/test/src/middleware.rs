use core::fmt;

use bytes::Bytes;
use malachitebft_core_consensus::LocallyProposedValue;
use malachitebft_core_types::{CommitCertificate, LinearTimeouts, NilOrVal, Round, Validity};

use crate::{Address, Genesis, Height, Proposal, TestContext, ValidatorSet, Value, ValueId, Vote};

pub trait Middleware: fmt::Debug + Send + Sync {
    fn get_validator_set(
        &self,
        _ctx: &TestContext,
        _current_height: Height,
        _height: Height,
        _genesis: &Genesis,
    ) -> Option<ValidatorSet> {
        None
    }

    fn get_timeouts(
        &self,
        _ctx: &TestContext,
        _current_height: Height,
        _height: Height,
    ) -> Option<LinearTimeouts> {
        None
    }

    fn new_proposal(
        &self,
        _ctx: &TestContext,
        height: Height,
        round: Round,
        value: Value,
        pol_round: Round,
        address: Address,
    ) -> Proposal {
        Proposal::new(height, round, value, pol_round, address)
    }

    fn new_prevote(
        &self,
        _ctx: &TestContext,
        height: Height,
        round: Round,
        value_id: NilOrVal<ValueId>,
        address: Address,
    ) -> Vote {
        Vote::new_prevote(height, round, value_id, address)
    }

    fn new_precommit(
        &self,
        _ctx: &TestContext,
        height: Height,
        round: Round,
        value_id: NilOrVal<ValueId>,
        address: Address,
    ) -> Vote {
        Vote::new_precommit(height, round, value_id, address)
    }

    fn on_propose_value(
        &self,
        _ctx: &TestContext,
        _proposed_value: &mut LocallyProposedValue<TestContext>,
        _reproposal: bool,
    ) {
    }

    /// Called when a proposed value is being assembled/validated
    /// Allows middleware to customize the validity based on application logic
    fn get_validity(
        &self,
        _ctx: &TestContext,
        _height: Height,
        _round: Round,
        _value: &Value,
    ) -> Validity {
        Validity::Valid
    }

    /// Called when a value has been decided, before the decision is committed in
    /// the `AppMsg::Decided` handler. Return `true` to skip the early commit.
    ///
    /// The decision will still be committed later during `AppMsg::Finalized`.
    fn skip_early_commit(
        &self,
        _ctx: &TestContext,
        _certificate: &CommitCertificate<TestContext>,
    ) -> bool {
        false
    }

    /// If true, the synced value decode is treated as a failure attributable to
    /// the peer (e.g. undecodable bytes), reported as `SyncedValueOutcome::PeerFault`.
    fn fail_synced_value_decode(&self, _ctx: &TestContext, _height: Height, _round: Round) -> bool {
        false
    }

    /// If true, processing the synced value is treated as a local/transient
    /// failure (e.g. the execution layer being temporarily unavailable),
    /// reported as `SyncedValueOutcome::LocalTransientError`. Unlike a decode
    /// failure, the peer is not at fault and must not be penalized.
    fn fail_synced_value_processing(
        &self,
        _ctx: &TestContext,
        _height: Height,
        _round: Round,
    ) -> bool {
        false
    }

    /// Replacement bytes for a synced value, standing in for a peer that serves
    /// bytes the commit certificate does not cover. The returned bytes decode
    /// to a value whose id differs from the certificate's.
    fn replace_synced_value_bytes(
        &self,
        _ctx: &TestContext,
        _height: Height,
        _round: Round,
    ) -> Option<Bytes> {
        None
    }

    /// Round the application replies with for a synced value. The application
    /// still stores the value at the round of the commit certificate.
    fn synced_value_reply_round(&self, _ctx: &TestContext, _height: Height, round: Round) -> Round {
        round
    }

    /// Called when a synced value decodes to an id the commit certificate does
    /// not cover, before the application reports the peer-attributable fault.
    fn on_synced_value_id_mismatch(&self, _ctx: &TestContext, _height: Height, _round: Round) {}

    /// Called whenever the application is asked to verify vote extensions, with
    /// how many arrived in the batch. A live precommit carries exactly one; a
    /// commit certificate carries one per validator that signed it.
    fn on_verify_vote_extensions(&self, _ctx: &TestContext, _count: usize) {}

    /// If true, the signer returns an error for the vote or proposal at this
    /// height and round, standing in for a remote signer that is not reachable.
    /// Unlike a refusal, the signer gives no answer.
    fn fail_signing(&self, _height: Height, _round: Round) -> bool {
        false
    }
}

#[derive(Copy, Clone, Debug)]
pub struct DefaultMiddleware;

impl Middleware for DefaultMiddleware {}

fn select_validators(genesis: &Genesis, height: Height, selection_size: usize) -> ValidatorSet {
    let num_validators = genesis.validator_set.len();

    if num_validators <= selection_size {
        return genesis.validator_set.clone();
    }

    ValidatorSet::new(
        genesis
            .validator_set
            .iter()
            .cycle()
            .skip(height.as_u64() as usize % num_validators)
            .take(selection_size)
            .cloned()
            .collect::<Vec<_>>(),
    )
}

#[derive(Copy, Clone, Debug)]
pub struct RotateValidators {
    pub selection_size: usize,
}

impl Middleware for RotateValidators {
    // Selects N validators from index height % num_validators (circularly).
    // Example:
    //   - N = 3, num_validators = 5, height = 0 -> [0, 1, 2]
    //   - N = 3, num_validators = 5, height = 3 -> [3, 4, 0]
    fn get_validator_set(
        &self,
        _ctx: &TestContext,
        _current_height: Height,
        height: Height,
        genesis: &Genesis,
    ) -> Option<ValidatorSet> {
        let num_validators = genesis.validator_set.len();

        if num_validators <= self.selection_size {
            return Some(genesis.validator_set.clone());
        }

        Some(select_validators(genesis, height, self.selection_size))
    }
}

#[derive(Copy, Clone, Debug)]
pub struct EpochValidators {
    pub epochs_limit: usize,
}

impl Middleware for EpochValidators {
    fn get_validator_set(
        &self,
        _ctx: &TestContext,
        current_height: Height,
        height: Height,
        genesis: &Genesis,
    ) -> Option<ValidatorSet> {
        if height.as_u64() > current_height.as_u64() + self.epochs_limit as u64 {
            return None;
        }

        Some(genesis.validator_set.clone())
    }
}

#[derive(Copy, Clone, Debug)]
pub struct RotateEpochValidators {
    pub selection_size: usize,
    pub epochs_limit: usize,
}

impl Middleware for RotateEpochValidators {
    fn get_validator_set(
        &self,
        _ctx: &TestContext,
        current_height: Height,
        height: Height,
        genesis: &Genesis,
    ) -> Option<ValidatorSet> {
        if height.as_u64() > current_height.as_u64() + self.epochs_limit as u64 {
            return None;
        }

        let num_validators = genesis.validator_set.len();

        if num_validators <= self.selection_size {
            return Some(genesis.validator_set.clone());
        }

        Some(select_validators(genesis, height, self.selection_size))
    }
}
