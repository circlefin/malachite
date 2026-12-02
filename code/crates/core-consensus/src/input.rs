use derive_where::derive_where;
use malachitebft_core_types::{
    Context, PolkaCertificate, Round, RoundCertificate, SignedProposal, SignedVote, Timeout,
    ValueOrigin, ValueResponse, VoteExtensionPolicy,
};
use std::time::Duration;

use crate::types::{LocallyProposedValue, ProposedValue};
use crate::wal_replay_index::RecordKind;

/// Inputs to be handled by the consensus process.
///
/// **Persistence to the Write-Ahead Log**: only a subset of these variants is appended to the
/// WAL — the ones whose effects on the driver's equivocation guards (`last_prevote`,
/// `last_precommit`, `valid`, `locked`, stored certificates) must survive a crash. The
/// authoritative list lives in the WAL codec (`engine::wal::entry::encode_entry`); variants
/// that must NOT be persisted are documented inline below and rejected at the codec layer.
#[derive_where(Clone, Debug, PartialEq, Eq)]
pub enum Input<Ctx>
where
    Ctx: Context,
{
    /// Start consensus for the given height with an optional validator set update.
    /// The optional Duration is the target time for this height.
    ///
    /// **Not persisted**: engine-layer envelope; the host rebuilds the parameters on every
    /// restart, so persisting them is unnecessary.
    ///
    /// # Ordering contract
    ///
    /// The height MUST be the one after the previous height. The only exception
    /// is the first height after a restart, which is started on a fresh state
    /// before the WAL is replayed. The state machine does not check this.
    ///
    /// This input MUST only be provided after the previous height has emitted
    /// [`Effect::Finalize`][crate::effect::Effect::Finalize] and the application has
    /// finished processing it. Driving `StartHeight` while the previous height is
    /// still in its finalization window causes the state machine to flush
    /// `Effect::Finalize` for the previous height before starting the new one — so
    /// applications that violate this ordering must be prepared to receive that
    /// `Effect::Finalize` *after* they have already requested the new height, and
    /// must not answer it by requesting that height again.
    StartHeight(
        Ctx::Height,
        Ctx::ValidatorSet,
        Option<Duration>,
        VoteExtensionPolicy,
    ),

    /// Process a vote received over the network.
    Vote(SignedVote<Ctx>),

    /// Process a Proposal message received over the network
    ///
    /// This input MUST only be provided when `ValuePayload` is set to `ProposalOnly` or `ProposalAndParts`,
    /// i.e. when consensus runs in a mode where the proposer sends a Proposal consensus message over the network.
    Proposal(SignedProposal<Ctx>),

    /// Process a PolkaCertificate message received over the network
    PolkaCertificate(PolkaCertificate<Ctx>),

    /// Process a RoundCertificate message received over the network.
    ///
    /// **Not persisted**: the certificate dissolves into its individual votes, each persisted as
    /// an [`Input::Vote`]. Replaying them re-reaches the same threshold, from which the driver
    /// rebuilds the certificate, so the envelope carries nothing replay needs.
    RoundCertificate(RoundCertificate<Ctx>),

    /// Propose the given value.
    ///
    /// This input MUST only be provided when we are the proposer for the current round.
    ///
    /// **Not persisted**: locally-proposed values are converted to a `ProposedValue` input
    /// downstream and persisted in that form.
    Propose(LocallyProposedValue<Ctx>),

    /// A timeout has elapsed.
    TimeoutElapsed(Timeout),

    /// The signer declined to sign a message of this kind for this round.
    ///
    /// **Persisted**: an abstention is the one consequential decision this node makes that leaves
    /// no signed message behind. It is persisted to the WAL so that a WAL replay can remember the
    /// decision and so, the replay faithfully follows the run before the crash.
    /// Without a persisted record, replay's correctness would rely on the determinism of the
    /// (external) signer.
    ///
    /// Carries no height, for the same reason [`Self::TimeoutElapsed`] does not: the write-ahead
    /// log is scoped to a single height.
    Abstained(RecordKind, Round),

    /// We have received the full proposal for the current round.
    ///
    /// The origin denotes whether the value was received via consensus gossip or via the sync protocol.
    ProposedValue(ProposedValue<Ctx>, ValueOrigin),

    /// We have received a synced value via the sync protocol.
    ///
    /// **Not persisted**: sync-protocol wire envelope; the verified `CommitCertificate` it
    /// carries is the artifact that warrants WAL coverage, tracked separately
    /// (cf. issue #1445).
    SyncValueResponse(ValueResponse<Ctx>),
}
