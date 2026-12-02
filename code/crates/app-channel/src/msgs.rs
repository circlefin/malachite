use std::ops::RangeInclusive;
use std::time::Duration;

use bytes::Bytes;
use derive_where::derive_where;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tracing::error;

use malachitebft_app::consensus::Role;
use malachitebft_app::consensus::VoteExtensionVerdicts;
use malachitebft_app::types::core::ValueOrigin;
use malachitebft_app::types::MisbehaviorEvidence;
use malachitebft_engine::consensus::state_dump::StateDump;
use malachitebft_engine::consensus::Msg as ConsensusActorMsg;
use malachitebft_engine::host::{HeightParams, SyncedValueOutcome};
use malachitebft_engine::network::Msg as NetworkActorMsg;
use malachitebft_engine::network::{
    Multiaddr, NetworkStateDump, PersistentPeerError, PersistentPeersOp,
};
use malachitebft_engine::sync::PeerTip;
use malachitebft_engine::util::events::TxEvent;
use malachitebft_engine::util::value_admission::ValueAdmissionReader;

use crate::app::types::core::{
    CommitCertificate, Context, Round, ValueId, VoteExtensionPolicy, VoteExtensions,
};
use crate::app::types::streaming::StreamMessage;
use crate::app::types::sync::RawDecidedValue;
use crate::app::types::{LocallyProposedValue, PeerId, ProposedValue};

pub type Reply<T> = oneshot::Sender<T>;

/// Errors that can occur when sending a request to consensus or receiving its response.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Error)]
pub enum ConsensusRequestError {
    /// The request channel is closed (typically because consensus has stopped)
    #[error("The request channel is closed")]
    Closed,
    /// The request channel is full (there are more requests than consensus can process)
    #[error("The request channel is full")]
    Full,
    /// Failed to receive the response (consensus went down before sending a reply or something else went wrong)
    #[error("Failed to receive the response")]
    Recv,
}

impl<T> From<mpsc::error::TrySendError<T>> for ConsensusRequestError {
    fn from(err: mpsc::error::TrySendError<T>) -> Self {
        match err {
            mpsc::error::TrySendError::Closed(_) => Self::Closed,
            mpsc::error::TrySendError::Full(_) => Self::Full,
        }
    }
}

impl From<oneshot::error::RecvError> for ConsensusRequestError {
    fn from(_: oneshot::error::RecvError) -> Self {
        Self::Recv
    }
}

/// Represents requests that can be sent to the consensus engine by the application.
///
/// Each variant corresponds to a specific operation or query that the consensus engine can perform.
/// To send a request, use the `requests` channel provided in [`Channels`].
/// Responses are delivered via oneshot channels included in the request variants.
///
/// ## Example
///
/// ```rust,ignore
/// pub async fn run(state: &mut State, channels: &mut Channels<TestContext>) -> eyre::Result<()> {
///     // If the MALACHITE_MONITOR_STATE env var is set, start monitoring the consensus state
///     if std::env::var("MALACHITE_MONITOR_STATE").is_ok() {
///         monitor_state(channels.requests.clone());
///     }
///
///     // ...
/// }
///
/// /// Periodically request a state dump from consensus and print it to the console
/// fn monitor_state(tx_request: mpsc::Sender<ConsensusRequest<TestContext>>) {
///     tokio::spawn(async move {
///         loop {
///             match ConsensusRequest::dump_state(&tx_request).await {
///                 Ok(dump) => {
///                     tracing::debug!("State dump: {dump:#?}");
///                 }
///                 Err(ConsensusRequestError::Recv) => {
///                     tracing::error!("Failed to receive state dump from consensus");
///                 }
///                 Err(ConsensusRequestError::Full) => {
///                     tracing::error!("Consensus request channel full");
///                 }
///                 Err(ConsensusRequestError::Closed) => {
///                     tracing::error!("Consensus request channel closed");
///                 }
///             }
///
///             sleep(Duration::from_secs(1)).await;
///         }
///     });
/// }
/// ```
pub enum ConsensusRequest<Ctx: Context> {
    /// Request a state dump from consensus
    DumpState(Reply<Option<StateDump<Ctx>>>),
}

impl<Ctx: Context> ConsensusRequest<Ctx> {
    /// Request a state dump from consensus.
    ///
    /// If the request fails, `None` is returned.
    pub async fn dump_state(
        tx_request: &mpsc::Sender<ConsensusRequest<Ctx>>,
    ) -> Result<Option<StateDump<Ctx>>, ConsensusRequestError> {
        let (tx, rx) = oneshot::channel();

        tx_request
            .try_send(Self::DumpState(tx))
            .inspect_err(|e| error!("Failed to send DumpState request to consensus: {e}"))?;

        let dump = rx
            .await
            .inspect_err(|e| error!("Failed to receive DumpState response from consensus: {e}"))?;

        Ok(dump)
    }
}

/// Represents requests that can be sent to the network layer by the application.
pub enum NetworkRequest {
    /// Request a state dump from the network
    DumpState(Reply<Option<NetworkStateDump>>),
    /// Add or remove a persistent peer at runtime
    UpdatePersistentPeers(PersistentPeersOp, Reply<Result<(), PersistentPeerError>>),
}

impl NetworkRequest {
    /// Request a state dump from the network.
    pub async fn dump_state(
        tx_request: &mpsc::Sender<NetworkRequest>,
    ) -> Result<Option<NetworkStateDump>, ConsensusRequestError> {
        let (tx, rx) = oneshot::channel();

        tx_request
            .try_send(Self::DumpState(tx))
            .inspect_err(|error| error!(%error, "Failed to send DumpState request to network"))?;

        let dump = rx.await.inspect_err(
            |error| error!(%error, "Failed to receive DumpState response from network"),
        )?;

        Ok(dump)
    }

    /// Add a persistent peer at runtime.
    pub async fn add_persistent_peer(
        tx_request: &mpsc::Sender<NetworkRequest>,
        addr: Multiaddr,
    ) -> Result<Result<(), PersistentPeerError>, ConsensusRequestError> {
        let (tx, rx) = oneshot::channel();

        tx_request
            .try_send(Self::UpdatePersistentPeers(
                PersistentPeersOp::Add(addr),
                tx,
            ))
            .inspect_err(
                |error| error!(%error, "Failed to send AddPersistentPeer request to network"),
            )?;

        let result = rx.await.inspect_err(
            |error| error!(%error, "Failed to receive AddPersistentPeer response from network"),
        )?;

        Ok(result)
    }

    /// Remove a persistent peer at runtime.
    pub async fn remove_persistent_peer(
        tx_request: &mpsc::Sender<NetworkRequest>,
        addr: Multiaddr,
    ) -> Result<Result<(), PersistentPeerError>, ConsensusRequestError> {
        let (tx, rx) = oneshot::channel();

        tx_request
            .try_send(Self::UpdatePersistentPeers(
                PersistentPeersOp::Remove(addr),
                tx,
            ))
            .inspect_err(
                |error| error!(%error, "Failed to send RemovePersistentPeer request to network"),
            )?;

        let result = rx.await.inspect_err(
            |error| error!(%error, "Failed to receive RemovePersistentPeer response from network"),
        )?;

        Ok(result)
    }
}

/// Requests the application can send to the sync actor via the `sync_requests`
/// channel in [`Channels`]. Responses are delivered on the channel carried in
/// each variant.
pub enum SyncRequest<Ctx: Context> {
    /// Pre-consensus tip probe: for every peer, fetch the (unverified) decided
    /// value at that peer's advertised tip and resolve it to a block hash. See
    /// [`SyncRequest::probe_peer_tips`].
    ProbePeerTips {
        reply: oneshot::Sender<Vec<PeerTip<Ctx>>>,
    },
}

impl<Ctx: Context> SyncRequest<Ctx> {
    /// Probe every peer for the block hash at its advertised tip.
    ///
    /// Fires one request per peer concurrently and waits for all to resolve
    /// (response / failure / per-request timeout), returning the collected
    /// `(peer, height, value_id)` entries; peers that don't answer are omitted.
    ///
    /// The `value_id`s are **unverified**: the caller corroborates across peers
    /// and verifies the certificate before trusting any hash.
    pub async fn probe_peer_tips(
        tx_request: &mpsc::Sender<SyncRequest<Ctx>>,
    ) -> Result<Vec<PeerTip<Ctx>>, ConsensusRequestError> {
        let (tx, rx) = oneshot::channel();

        tx_request
            .try_send(Self::ProbePeerTips { reply: tx })
            .inspect_err(|e| error!("Failed to send ProbePeerTips request to sync: {e}"))?;

        Ok(rx.await?)
    }
}

/// Channels created for application consumption
pub struct Channels<Ctx: Context> {
    /// Channel for receiving messages from consensus
    pub consensus: mpsc::Receiver<AppMsg<Ctx>>,
    /// Channel for sending messages to the networking layer
    pub network: mpsc::Sender<NetworkMsg<Ctx>>,
    /// Receiver of events, call `subscribe` to receive them
    pub events: TxEvent<Ctx>,
    /// Channel for sending requests to consensus
    pub requests: mpsc::Sender<ConsensusRequest<Ctx>>,
    /// Channel for sending requests to the network
    pub net_requests: mpsc::Sender<NetworkRequest>,
    /// Channel for sending requests to the sync actor (e.g. the pre-consensus
    /// tip probe [`SyncRequest::probe_peer_tips`]).
    ///
    /// `None` only when value sync is disabled. A custom sync actor still
    /// receives this channel.
    pub sync_requests: Option<mpsc::Sender<SyncRequest<Ctx>>>,
    /// What consensus would keep at the per-round cap. Take a
    /// [`snapshot`](ValueAdmissionReader::snapshot) and call
    /// [`admit`](malachitebft_app::consensus::ValueAdmission::admit) on it before validating or
    /// storing a value; reading never waits on consensus.
    ///
    /// The snapshot can lag behind consensus, so `admit` the values already held for the height
    /// first. While handling [`AppMsg::StartedRound`] it is the round's snapshot; until consensus
    /// is running it admits every value.
    pub value_admission: ValueAdmissionReader<Ctx>,
}

/// Messages sent from consensus to the application.
#[derive_where(Debug)]
pub enum AppMsg<Ctx: Context> {
    /// Notifies the application that consensus is ready.
    ///
    /// The application MUST reply with a message to instruct
    /// consensus to start at a given height: the height after the last one it
    /// committed.
    ConsensusReady {
        /// Channel for sending back the height to start and the associated parameters.
        reply: Reply<(Ctx::Height, HeightParams<Ctx>)>,
    },

    /// Notifies the application that a new consensus round has begun.
    ///
    /// Consensus handles no other message until the application replies, and right before
    /// sending this it publishes the round's snapshot on [`Channels::value_admission`]. Check
    /// values the application validates here, such as values assembled from proposal parts that
    /// arrived before the round started, against that snapshot first.
    StartedRound {
        /// Current consensus height
        height: Ctx::Height,
        /// Round that was just started
        round: Round,
        /// Proposer for that round
        proposer: Ctx::Address,
        /// Role that this node is playing in this round
        role: Role,
        /// Use this channel to send back any undecided values that were already seen for this round.
        /// This is needed when recovering from a crash.
        ///
        /// The application MUST reply immediately with the values it has, or with an empty vector.
        reply_value: Reply<Vec<ProposedValue<Ctx>>>,
    },

    /// Requests the application to build a value for consensus to propose.
    ///
    /// The application MUST reply to this message with the requested value
    /// within the specified timeout duration.
    GetValue {
        /// Height for which the value is requested
        height: Ctx::Height,
        /// Round for which the value is requested
        round: Round,
        /// Maximum time allowed for the application to respond
        timeout: Duration,
        /// Channel for sending back the value just built to consensus
        reply: Reply<LocallyProposedValue<Ctx>>,
    },

    /// ExtendVote allows the application to extend the pre-commit vote with arbitrary data.
    ///
    /// When consensus is preparing to send a pre-commit vote, it first calls `ExtendVote`.
    /// The application then returns a blob of data called a vote extension.
    /// This data is opaque to the consensus algorithm but can contain application-specific information.
    /// The proposer of the next block will receive all vote extensions along with the commit certificate.
    ///
    ExtendVote {
        height: Ctx::Height,
        round: Round,
        value_id: ValueId<Ctx>,
        /// Whether this height requires a vote extension.
        vote_extension_policy: VoteExtensionPolicy,
        /// The vote extension to attach.
        /// Must be `Some` when `vote_extension_policy` is [`VoteExtensionPolicy::Required`].
        reply: Reply<Option<Ctx::Extension>>,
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
        /// Use this channel to send one result per extension, each carrying the
        /// address it answers for, in the order the extensions were given.
        reply: Reply<VoteExtensionVerdicts<Ctx>>,
    },

    /// Requests the application to re-stream a proposal that it has already seen.
    ///
    /// The application MUST re-publish again all the proposal parts pertaining
    /// to that value by sending [`NetworkMsg::PublishProposalPart`] messages through
    /// the [`Channels::network`] channel.
    RestreamProposal {
        /// Height of the proposal
        height: Ctx::Height,
        /// Round of the proposal
        round: Round,
        /// Rround at which the proposal was locked on
        valid_round: Round,
        /// Address of the original proposer
        address: Ctx::Address,
        /// Unique identifier of the proposed value
        value_id: ValueId<Ctx>,
    },

    /// Requests the earliest height available in the history maintained by the application.
    ///
    /// The application MUST respond with its earliest available height.
    ///
    /// ## Concurrency
    /// Value sync sends this request for each status broadcast. It can send a new request
    /// before the application answers the previous one. When value sync stops waiting for a
    /// request after its timeout, `reply` closes. The application can check this with
    /// `reply.is_closed()` or `reply.closed()` and stop the lookup.
    GetHistoryMinHeight { reply: Reply<Ctx::Height> },

    /// Notifies the application that consensus has received a proposal part over the network.
    ///
    /// If this part completes the full proposal, the application MUST respond
    /// with the complete proposed value. Otherwise, it MUST respond with `None`.
    ReceivedProposalPart {
        /// Peer that delivered this part (the neighbor that sent the frame).
        ///
        /// Use this for per-peer resource limits. Do not use it to group parts
        /// of a multi-part stream: those parts can arrive through different
        /// neighbors.
        from: PeerId,
        /// Publisher declared in the message, when the transport provides one.
        /// The parts of one proposal share it whichever peer relays each part,
        /// so it is the key to group a multi-part stream on.
        published_by: Option<PeerId>,
        /// Received proposal part, together with its stream metadata
        part: StreamMessage<Ctx::ProposalPart>,
        /// Channel for returning the complete value if the proposal is now complete
        reply: Reply<Option<ProposedValue<Ctx>>>,
    },

    /// Notifies the application that consensus has decided on a value.
    ///
    /// This message includes a commit certificate containing the ID of
    /// the value that was decided on, the height and round at which it was decided,
    /// and the aggregated signatures of the validators that committed to it.
    ///
    /// `extensions` are the vote extensions on the vote keeper's precommits for the
    /// decided value **at emit time**. Under `VoteExtensionPolicy::Required` that set
    /// matches the committers. Late gossip during a finalization window may enlarge
    /// the set on [`AppMsg::Finalized`]; Sync / no `target_time` / already-overrun
    /// keep this Decided-time snapshot.
    ///
    /// The application MUST commit the decision and then reply to
    /// acknowledge that the commit is complete. The sync actor will only be notified
    /// of the decided height after the application replies.
    Decided {
        /// The certificate for the decided value
        certificate: CommitCertificate<Ctx>,

        /// Vote extensions on the deciding precommits at emit time
        extensions: VoteExtensions<Ctx>,

        /// Channel for acknowledging that the decision has been committed.
        reply: Reply<()>,
    },

    /// Notifies the application that a height has been finalized after collecting additional precommits.
    ///
    /// This message is sent when the target time for the height has been reached,
    /// which may include a delay between `Decided` and `Finalized` messages.
    /// During this delay, additional precommits may have been collected. The certificate may contain more
    /// signatures than the one sent in the previous Decided message, and late gossip
    /// precommits may also enlarge `extensions` relative to [`AppMsg::Decided`].
    ///
    /// In response to this message, the application MUST reply with the
    /// parameters of the next height once it has durably committed the decided
    /// value. Consensus then starts the height after the finalized one.
    /// If the application cannot commit the value, it should halt instead of
    /// replying.
    ///
    /// If the application does not reply, consensus will stall.
    Finalized {
        /// The certificate with extended signatures collected during finalization period
        certificate: CommitCertificate<Ctx>,

        /// Vote extensions at finalize time (may include late gossip upgrades)
        extensions: VoteExtensions<Ctx>,

        /// Misbehavior evidence observed since last decide
        evidence: MisbehaviorEvidence<Ctx>,

        /// Channel for sending the parameters of the next height
        reply: Reply<HeightParams<Ctx>>,
    },

    /// Requests a range of previously decided values from the application's storage.
    ///
    /// The application MUST respond with those values if available, or `None` otherwise.
    ///
    /// ## Important
    /// The range is NOT checked for validity by consensus. It is the application's responsibility
    /// to ensure that the the range is within valid bounds.
    ///
    /// ## Concurrency
    /// Value sync can send a new request before the application answers the previous one.
    /// The `max_concurrent_inbound_requests` setting limits only the requests that value sync
    /// still waits for. When value sync stops waiting for a request after its timeout, `reply`
    /// closes. The application can check this with `reply.is_closed()` or `reply.closed()` and
    /// stop the read. Value sync can also stop waiting before the timeout, for example when it
    /// evicts the request. In that case, `reply` stays open until the timeout. The application
    /// MUST limit the number of reads that it runs at the same time.
    ///
    /// The application can also receive other messages, for example [`AppMsg::Decided`] and
    /// [`AppMsg::Finalized`], before it answers. As a result, the history can change during
    /// the read, for example when the application prunes it.
    GetDecidedValues {
        /// Range of decided values to retrieve
        range: RangeInclusive<Ctx::Height>,
        /// Channel for sending back the decided value
        reply: Reply<Vec<RawDecidedValue<Ctx>>>,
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
        reply: Reply<SyncedValueOutcome<Ctx>>,
    },
}

/// Messages sent from the application to consensus.
#[derive_where(Debug)]
pub enum ConsensusMsg<Ctx: Context> {
    /// Instructs consensus to start a new height with the provided parameters.
    StartHeight(Ctx::Height, HeightParams<Ctx>),

    /// Previousuly received value proposed by a validator
    ReceivedProposedValue(ProposedValue<Ctx>, ValueOrigin),
}

impl<Ctx: Context> From<ConsensusMsg<Ctx>> for ConsensusActorMsg<Ctx> {
    fn from(msg: ConsensusMsg<Ctx>) -> ConsensusActorMsg<Ctx> {
        match msg {
            ConsensusMsg::StartHeight(height, updates) => {
                ConsensusActorMsg::StartHeight(height, updates)
            }
            ConsensusMsg::ReceivedProposedValue(value, origin) => {
                ConsensusActorMsg::ReceivedProposedValue(value, origin)
            }
        }
    }
}

/// Messages sent from the application to the networking layer.
#[derive_where(Debug)]
pub enum NetworkMsg<Ctx: Context> {
    /// Publish a proposal part to the network, within a stream.
    PublishProposalPart(StreamMessage<Ctx::ProposalPart>),
}

impl<Ctx: Context> From<NetworkMsg<Ctx>> for NetworkActorMsg<Ctx> {
    fn from(msg: NetworkMsg<Ctx>) -> NetworkActorMsg<Ctx> {
        match msg {
            NetworkMsg::PublishProposalPart(part) => NetworkActorMsg::PublishProposalPart(part),
        }
    }
}
