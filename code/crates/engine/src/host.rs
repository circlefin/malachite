use bytes::Bytes;
use std::ops::RangeInclusive;
use std::time::Duration;

use derive_where::derive_where;
use ractor::{ActorRef, RpcReplyPort};

use malachitebft_core_consensus::{MisbehaviorEvidence, Role, VoteExtensionVerdicts};
use malachitebft_core_types::{
    CommitCertificate, Context, Round, ValueId, VoteExtensionPolicy, VoteExtensions,
};
use malachitebft_sync::{PeerId, RawDecidedValue};

use crate::util::streaming::StreamMessage;

pub use malachitebft_core_consensus::{LocallyProposedValue, ProposedValue};
pub use malachitebft_core_types::HeightParams;

/// A reference to the host actor.
pub type HostRef<Ctx> = ActorRef<HostMsg<Ctx>>;

/// Outcome of the application processing a value synced from the network,
/// returned in reply to [`HostMsg::ProcessSyncedValue`]. The sync layer routes
/// each variant distinctly:
///
/// - [`Verdict`](Self::Verdict): the host produced a verdict for the value
///   (`Valid`, or an engine-side `Invalid` — the validity rides inside the
///   payload); forward it to consensus. An engine-`Invalid` validity is still
///   forwarded so the downstream `maybe_sync_decision` path can surface the
///   version-skew diagnostic.
/// - [`PeerFault`](Self::PeerFault): the fault is attributable to the peer
///   (e.g. undecodable/garbage bytes); penalize the peer and re-request from
///   another.
/// - [`LocalTransientError`](Self::LocalTransientError): a local or transient
///   failure on our side (e.g. execution layer `SYNCING`/`ACCEPTED`, a
///   transport blip); the peer is innocent, so re-request without penalizing
///   or excluding it.
#[derive_where(Debug)]
pub enum SyncedValueOutcome<Ctx: Context> {
    /// The host produced a verdict for the value (the validity — `Valid` or
    /// `Invalid` — rides inside the payload); forward it to consensus.
    Verdict(ProposedValue<Ctx>),

    /// The error is attributable to the peer (e.g. undecodable bytes); penalize
    /// and re-request from another peer.
    PeerFault,

    /// A local or transient failure on our side prevented producing a verdict;
    /// the peer is innocent, so re-request without penalizing or excluding it.
    LocalTransientError,
}

/// Messages that need to be handled by the host actor.
#[derive_where(Debug)]
pub enum HostMsg<Ctx: Context> {
    /// Notifies the application that consensus is ready.
    ///
    /// The application MUST reply with a message to instruct
    /// consensus to start at a given height: the height after the last one it
    /// committed.
    ConsensusReady {
        /// Use this reply port to instruct consensus to start the first height.
        reply_to: RpcReplyPort<(Ctx::Height, HeightParams<Ctx>)>,
    },

    /// Consensus has started a new round.
    ///
    /// Right before sending this, consensus publishes what it would keep at the per-round cap
    /// through the [`ValueAdmissionPublisher`](crate::util::value_admission::ValueAdmissionPublisher)
    /// given to [`Consensus::spawn`](crate::consensus::Consensus::spawn), and it handles no other
    /// message until the host replies. While the host handles this message, the published
    /// snapshot is therefore the one taken when the round started.
    StartedRound {
        /// The height at which the round started.
        height: Ctx::Height,
        /// The round number that started.
        round: Round,
        /// The address of the proposer for this round.
        proposer: Ctx::Address,
        /// The role of the node in this round.
        role: Role,
        /// Use this reply port to send the undecided values that were already seen for this
        /// round. This is needed when recovering from a crash.
        ///
        /// The application MUST reply immediately with the values it has, or with an empty vector.
        reply_to: RpcReplyPort<Vec<ProposedValue<Ctx>>>,
    },

    /// Request to build a local value to propose
    ///
    /// The application MUST reply to this message with the requested value
    /// within the specified timeout duration.
    GetValue {
        /// The height at which the value should be proposed.
        height: Ctx::Height,
        /// The round in which the value should be proposed.
        round: Round,
        /// The amount of time the application has to build the value.
        timeout: Duration,
        /// Use this reply port to send the value that was built.
        reply_to: RpcReplyPort<LocallyProposedValue<Ctx>>,
    },

    /// ExtendVote allows the application to extend the pre-commit vote with arbitrary data.
    ///
    /// When consensus is preparing to send a pre-commit vote, it first calls `ExtendVote`.
    /// The application then returns a blob of data called a vote extension.
    /// This data is opaque to the consensus algorithm but can contain application-specific information.
    /// The proposer of the next block will receive all vote extensions along with the commit certificate.
    ///
    ExtendVote {
        /// The height at which the vote is being extended.
        height: Ctx::Height,
        /// The round in which the vote is being extended.
        round: Round,
        /// The ID of the value that is being voted on.
        value_id: ValueId<Ctx>,
        /// Whether this height requires a vote extension.
        vote_extension_policy: VoteExtensionPolicy,
        /// The vote extension to be added to the vote.
        /// Must be `Some` when `vote_extension_policy` is [`VoteExtensionPolicy::Required`].
        reply_to: RpcReplyPort<Option<Ctx::Extension>>,
    },

    /// Verify a batch of vote extensions, all for the same height, round and
    /// value.
    ///
    /// A live precommit carries a single extension; a synced commit certificate
    /// carries one per validator that signed it. Both arrive here, so the
    /// application applies one rule to both and cannot accept on one path what
    /// it rejects on the other.
    ///
    /// Each extension's signature has already been verified against the
    /// validator's public key. What is asked here is whether the contents are
    /// acceptable.
    ///
    /// A rejected extension discards the vote it was part of, or rejects the
    /// certificate that carried it. A reply that does not line up with the
    /// request is not applied: the live vote is dropped, and a synced
    /// certificate is left unstored so the height is requested again without
    /// treating the peer as faulty.
    VerifyVoteExtensions {
        /// The height for which the votes are.
        height: Ctx::Height,
        /// The round for which the votes are.
        round: Round,
        /// The ID of the value that the vote extensions are for.
        value_id: ValueId<Ctx>,
        /// The vote extensions to verify, by the validator that produced each.
        extensions: Vec<(Ctx::Address, Ctx::Extension)>,
        /// Use this reply port to send one result per extension, each carrying
        /// the address it answers for, in the order the extensions were given.
        reply_to: RpcReplyPort<VoteExtensionVerdicts<Ctx>>,
    },

    /// Requests the application to re-stream a proposal that it has already seen.
    ///
    /// The application MUST re-publish again all the proposal parts pertaining
    /// to that value by sending [`NetworkMsg::PublishProposalPart`] messages through
    /// the [`Channels::network`] channel.
    RestreamValue {
        /// The height at which the value was proposed.
        height: Ctx::Height,
        /// The round in which the value was proposed.
        round: Round,
        /// The round in which the value was valid.
        valid_round: Round,
        /// The address of the proposer of the value.
        address: Ctx::Address,
        /// The ID of the value to restream.
        value_id: ValueId<Ctx>,
    },

    /// Requests the earliest height available in the history maintained by the application.
    ///
    /// The application MUST respond with its earliest available height.
    GetHistoryMinHeight { reply_to: RpcReplyPort<Ctx::Height> },

    /// Notifies the application that consensus has received a proposal part over the network.
    ///
    /// If this part completes the full proposal, the application MUST respond
    /// with the complete proposed value. Otherwise, it MUST respond with `None`.
    ReceivedProposalPart {
        /// Peer that delivered this part.
        ///
        /// Use this for per-peer resource limits. Do not use it to group parts
        /// of a multi-part stream: those parts can arrive through different
        /// neighbors.
        from: PeerId,
        /// Publisher declared in the message, when the transport provides one.
        /// The parts of one proposal share it whichever peer relays each part.
        published_by: Option<PeerId>,
        part: StreamMessage<Ctx::ProposalPart>,
        reply_to: RpcReplyPort<ProposedValue<Ctx>>,
    },

    /// Notifies the application that consensus has decided on a value.
    ///
    /// This message includes a commit certificate containing the ID of
    /// the value that was decided on, the height and round at which it was decided,
    /// and the aggregated signatures of the validators that committed to it.
    /// It also includes to the vote extensions received for that height.
    ///
    /// The application MUST commit the decision and then reply to
    /// acknowledge that the commit is complete. The sync actor will only be notified
    /// of the decided height after the application replies.
    ///
    /// If the application does not reply, the sync actor will never learn about
    /// the decided height and peers will not be able to sync from this node.
    Decided {
        /// The commit certificate containing the ID of the value that was decided on,
        /// the the height and round at which it was decided, and the aggregated signatures
        /// of the validators that committed to it.
        certificate: CommitCertificate<Ctx>,

        /// Vote extensions that were received for this height.
        extensions: VoteExtensions<Ctx>,

        /// Use this reply port to acknowledge that the decision has been committed.
        reply_to: RpcReplyPort<()>,
    },

    /// Notifies the application that consensus has finalized a height after collecting additional precommits.
    ///
    /// This message is sent when the target time for the height has been reached,
    /// which may include a delay between `Decided` and `Finalized` messages.
    /// During this delay, additional precommits may have been collected. The certificate may contain more
    /// signatures than the one sent in the initial Decided message.
    ///
    /// In response to this message, the application MUST reply with the
    /// parameters of the next height once it has durably committed the decided
    /// value. Consensus then starts the height after the finalized one.
    /// If the application cannot commit the value, it should halt instead of
    /// replying.
    ///
    /// If the application does not reply, consensus will stall.
    Finalized {
        /// The commit certificate with extended signatures collected during finalization period.
        certificate: CommitCertificate<Ctx>,

        /// Vote extensions that were received for this height (including additional ones).
        extensions: VoteExtensions<Ctx>,

        /// Misbehavior evidence collected since last height was decided.
        evidence: MisbehaviorEvidence<Ctx>,

        /// Use this reply port to send the parameters of the next height.
        reply_to: RpcReplyPort<HeightParams<Ctx>>,
    },

    /// Requests a range of previously decided values from the application's storage.
    ///
    /// The application MUST respond with those values if available, or `None` otherwise.
    ///
    /// ## Important
    /// The range is NOT checked for validity by consensus. It is the application's responsibility
    /// to ensure that the the range is within valid bounds.
    GetDecidedValues {
        /// Range of decided values to retrieve
        range: RangeInclusive<Ctx::Height>,
        /// Channel for sending back the decided value
        reply_to: RpcReplyPort<Vec<RawDecidedValue<Ctx>>>,
    },

    /// Notifies the application that a value has been synced from the network.
    /// This may happen when the node is catching up with the network.
    ///
    /// The application MUST reply with a [`SyncedValueOutcome`] stating how the
    /// value was processed: [`Verdict`](SyncedValueOutcome::Verdict) with the
    /// decoded value, [`PeerFault`](SyncedValueOutcome::PeerFault) for a
    /// peer-attributable fault (e.g. undecodable bytes), or
    /// [`LocalTransientError`](SyncedValueOutcome::LocalTransientError) for a
    /// local/transient failure on our side.
    ///
    /// An application that derives an id from `value_bytes` differing from
    /// `certificate_value_id` was served bytes the certificate does not cover,
    /// which is a peer-attributable fault. Only the application can decode the
    /// bytes, so only it can make that comparison before answering.
    ProcessSyncedValue {
        /// Height of the synced value
        height: Ctx::Height,
        /// Round of the synced value
        round: Round,
        /// Address of the original proposer
        proposer: Ctx::Address,
        /// Raw encoded value data
        value_bytes: Bytes,
        /// Id of the value covered by the commit certificate
        certificate_value_id: ValueId<Ctx>,
        /// Channel for sending back how the synced value was processed.
        reply_to: RpcReplyPort<SyncedValueOutcome<Ctx>>,
    },
}
