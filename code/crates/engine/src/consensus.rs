use core::fmt;
use std::collections::BTreeSet;
use std::io;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_recursion::async_recursion;
use async_trait::async_trait;
use derive_where::derive_where;
use eyre::eyre;
use itertools::Itertools;
use ractor::{Actor, ActorProcessingErr, ActorRef, RpcReplyPort};
use tokio::time::Instant;
use tracing::{debug, error, error_span, info, warn};

use malachitebft_codec as codec;
use malachitebft_config::ConsensusConfig;
use malachitebft_core_consensus::{
    Effect, LivenessMsg, PeerId, Resumable, Resume, SignedConsensusMsg, ValueAdmission,
    VoteExtensionError, VoteExtensionVerdicts,
};
use malachitebft_core_types::{
    CertificateError, Context, ExtendedCommitCertificate, Height as _, Proposal, Round, Timeout,
    TimeoutKind, Timeouts, ValidatorProof, ValidatorSet, Value, ValueId, ValueOrigin,
    ValueResponse as CoreValueResponse, Vote, VoteExtensionPolicy, VoteExtensionScope, VoteType,
};
use malachitebft_metrics::{
    DropReason, DropReasonLabel, Metrics, RefusedMessage, SigningErrorLabel, SigningRefusalLabel,
};
use malachitebft_signing::{Signer, Verifier, VerifierExt};
use malachitebft_sync::OutboundRequestId;

use crate::host::{
    HeightParams, HostMsg, HostRef, LocallyProposedValue, ProposedValue, SyncedValueOutcome,
};
use crate::network::{NetworkEvent, NetworkMsg, NetworkRef};
use crate::node::NodeRef;
use crate::sync::{Msg as SyncMsg, SyncRef};
use crate::util::events::{Event, TxEvent};
use crate::util::failure::{hang_on_safety_failure, stop_on_failure};
use crate::util::msg_buffer::{BufferFull, MessageBuffer};
use crate::util::ractor::{cast_and_handle, ReplyDropped};
use crate::util::streaming::StreamMessage;
use crate::util::timers::{TimeoutElapsed, TimerScheduler};
use crate::util::value_admission::ValueAdmissionPublisher;
use crate::wal::{Msg as WalMsg, WalRef};

pub use malachitebft_core_consensus::Error as ConsensusError;
pub use malachitebft_core_consensus::Params as ConsensusParams;
pub use malachitebft_core_consensus::State as ConsensusState;

pub mod state_dump;
use state_dump::StateDump;

/// Failure reported by the runtime `wal_append` / `wal_flush` helpers.
///
/// Safety-critical: a message signed and broadcast without a matching durable
/// WAL entry lets a restart replay an empty WAL and sign a conflicting message
/// for the same `(height, round, step)` — a slashable equivocation. Call sites
/// therefore route every variant through
/// [`crate::util::failure::hang_on_safety_failure`].
#[derive(Debug)]
enum WalFailure {
    /// WAL actor replied with an error instead of persisting the entry: a
    /// write failure, or an append refused because its height does not match
    /// the WAL's current height.
    Write(eyre::Report),

    /// WAL actor replied with an error while syncing to disk.
    Flush(eyre::Report),

    /// Request to the WAL actor failed to deliver or reply; outcome unknown.
    Transport(String),
}

impl fmt::Display for WalFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WalFailure::Write(e) => write!(f, "WAL write error: {e}"),
            WalFailure::Flush(e) => write!(f, "WAL flush error: {e}"),
            WalFailure::Transport(e) => write!(f, "WAL actor transport error: {e}"),
        }
    }
}

/// Codec for consensus messages.
///
/// This trait is automatically implemented for any type that implements:
/// - [`codec::Codec<Ctx::ProposalPart>`]
/// - [`codec::Codec<SignedConsensusMsg<Ctx>>`]
/// - [`codec::Codec<PolkaCertificate<Ctx>>`]
/// - [`codec::Codec<StreamMessage<Ctx::ProposalPart>>`]
/// - [`codec::Codec<ValidatorProof<Ctx>>`]
pub trait ConsensusCodec<Ctx>
where
    Ctx: Context,
    Self: codec::Codec<Ctx::ProposalPart>,
    Self: codec::Codec<SignedConsensusMsg<Ctx>>,
    Self: codec::Codec<LivenessMsg<Ctx>>,
    Self: codec::Codec<StreamMessage<Ctx::ProposalPart>>,
    Self: codec::Codec<ValidatorProof<Ctx>>,
{
}

impl<Ctx, Codec> ConsensusCodec<Ctx> for Codec
where
    Ctx: Context,
    Self: codec::Codec<Ctx::ProposalPart>,
    Self: codec::Codec<SignedConsensusMsg<Ctx>>,
    Self: codec::Codec<LivenessMsg<Ctx>>,
    Self: codec::Codec<StreamMessage<Ctx::ProposalPart>>,
    Self: codec::Codec<ValidatorProof<Ctx>>,
{
}

pub type ConsensusRef<Ctx> = ActorRef<Msg<Ctx>>;

pub struct Consensus<Ctx>
where
    Ctx: Context,
{
    ctx: Ctx,
    params: ConsensusParams<Ctx>,
    consensus_config: ConsensusConfig,
    verifier: Box<dyn Verifier<Ctx>>,
    signer: Option<Box<dyn Signer<Ctx>>>,
    network: NetworkRef<Ctx>,
    host: HostRef<Ctx>,
    wal: WalRef<Ctx>,
    sync: Arc<OnceLock<SyncRef<Ctx>>>,
    metrics: Metrics,
    tx_event: TxEvent<Ctx>,
    value_admission: ValueAdmissionPublisher<Ctx>,
    node: NodeRef,
    span: tracing::Span,
}

/// Best-effort notification to the sync actor, if it has been wired up.
///
/// The `SyncRef` is late-bound (set by the builder once the sync actor is
/// spawned) to break the Consensus↔Sync spawn cycle. Until then, or when value
/// sync is disabled, this is a no-op.
fn notify_sync<Ctx: Context>(sync: &OnceLock<SyncRef<Ctx>>, msg: SyncMsg<Ctx>) {
    if let Some(sync) = sync.get() {
        let _ = sync.cast(msg);
    }
}

pub type ConsensusMsg<Ctx> = Msg<Ctx>;

#[derive_where(Debug)]
pub enum Msg<Ctx: Context> {
    /// Start consensus for the given height and provided parameters.
    ///
    /// Once consensus has started, the height must be the one after the current
    /// height, otherwise the consensus actor stops.
    StartHeight(Ctx::Height, HeightParams<Ctx>),

    /// Received an event from the gossip layer
    NetworkEvent(NetworkEvent<Ctx>),

    /// A timeout has elapsed
    TimeoutElapsed(TimeoutElapsed<Timeout>),

    /// The proposal builder has built a value and can be used in a new proposal consensus message
    ProposeValue(LocallyProposedValue<Ctx>),

    /// Received and assembled the full value proposed by a validator
    ReceivedProposedValue(ProposedValue<Ctx>, ValueOrigin),

    /// Process a sync response from the request identified by the first field.
    ProcessSyncResponse(OutboundRequestId, CoreValueResponse<Ctx>),

    /// The application has confirmed that the decision has been committed.
    /// This triggers notifying the sync actor about the decided height.
    DecisionCommitted(Ctx::Height),

    /// Request to dump the current consensus state
    DumpState(RpcReplyPort<Option<StateDump<Ctx>>>),
}

impl<Ctx: Context> fmt::Display for Msg<Ctx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Msg::StartHeight(height, params) => {
                write!(f, "StartHeight(height={height} params={params:?})")
            }
            Msg::NetworkEvent(event) => match event {
                NetworkEvent::Proposal(_, proposal) => write!(
                    f,
                    "NetworkEvent(Proposal height={} round={})",
                    proposal.height(),
                    proposal.round()
                ),
                NetworkEvent::ProposalPart(_, _, part) => {
                    write!(f, "NetworkEvent(ProposalPart sequence={})", part.sequence)
                }
                NetworkEvent::Vote(_, vote) => write!(
                    f,
                    "NetworkEvent(Vote height={} round={})",
                    vote.height(),
                    vote.round()
                ),
                _ => write!(f, "NetworkEvent"),
            },
            Msg::TimeoutElapsed(timeout) => write!(f, "TimeoutElapsed({})", timeout.display_key()),
            Msg::ProposeValue(value) => write!(
                f,
                "ProposeValue(height={} round={})",
                value.height, value.round
            ),
            Msg::ReceivedProposedValue(value, origin) => write!(
                f,
                "ReceivedProposedValue(height={} round={} origin={origin:?})",
                value.height, value.round
            ),
            Msg::ProcessSyncResponse(request_id, response) => {
                write!(
                    f,
                    "ProcessSyncResponse(request_id={request_id} peer={} height={} value={})",
                    response.peer, response.certificate.height, response.certificate.value_id,
                )
            }
            Msg::DecisionCommitted(height) => write!(f, "DecisionCommitted(height={height})"),
            Msg::DumpState(_) => write!(f, "DumpState"),
        }
    }
}

impl<Ctx: Context> From<NetworkEvent<Ctx>> for Msg<Ctx> {
    fn from(event: NetworkEvent<Ctx>) -> Self {
        Self::NetworkEvent(event)
    }
}

type ConsensusInput<Ctx> = malachitebft_core_consensus::Input<Ctx>;

impl<Ctx: Context> From<TimeoutElapsed<Timeout>> for Msg<Ctx> {
    fn from(msg: TimeoutElapsed<Timeout>) -> Self {
        Msg::TimeoutElapsed(msg)
    }
}

type Timers = TimerScheduler<Timeout>;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Phase {
    Unstarted,
    Ready,
    Running,
    Recovering,
}

/// Maximum number of messages to buffer while consensus is
/// not in the `Running` phase
const MAX_BUFFER_SIZE: usize = 1024;

pub struct State<Ctx: Context> {
    /// Scheduler for timers
    timers: Timers,

    /// Timeouts for various consensus steps
    timeouts: Ctx::Timeouts,

    /// The state of the consensus state machine,
    /// or `None` if consensus has not been started yet.
    consensus: Option<ConsensusState<Ctx>>,

    /// The set of peers we are connected to.
    connected_peers: BTreeSet<PeerId>,

    /// The current phase
    phase: Phase,

    /// Whether this node is in the validator set for the current height.
    /// Non-validators skip WAL writes since they have no equivocation risk.
    is_validator: bool,

    /// A buffer of messages that were received while
    /// consensus was not in the `Running` phase
    msg_buffer: MessageBuffer<Msg<Ctx>>,
}

impl<Ctx> State<Ctx>
where
    Ctx: Context,
{
    pub fn height(&self) -> Ctx::Height {
        self.consensus
            .as_ref()
            .map(|c| c.height())
            .unwrap_or_default()
    }

    pub fn round(&self) -> Round {
        self.consensus
            .as_ref()
            .map(|c| c.round())
            .unwrap_or(Round::Nil)
    }

    fn set_phase(&mut self, phase: Phase) {
        if self.phase != phase {
            info!(prev = ?self.phase, new = ?phase, "Phase transition");
            self.phase = phase;
        }
    }
}

struct HandlerState<'a, Ctx: Context> {
    phase: Phase,
    is_validator: bool,
    timers: &'a mut Timers,
    timeouts: Ctx::Timeouts,
    sync_request_id: Option<OutboundRequestId>,
}

impl<Ctx> Consensus<Ctx>
where
    Ctx: Context,
{
    /// Spawn the consensus actor.
    ///
    /// `value_admission` publishes what consensus would keep at the per-round cap; see
    /// [`ValueAdmission`]. Give its [`reader`](ValueAdmissionPublisher::reader) to the host. The
    /// actor refreshes the snapshot after each message that can change it, and right before it
    /// sends [`HostMsg::StartedRound`]. Until consensus is running, the snapshot admits every
    /// value.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn(
        ctx: Ctx,
        params: ConsensusParams<Ctx>,
        consensus_config: ConsensusConfig,
        verifier: Box<dyn Verifier<Ctx>>,
        signer: Option<Box<dyn Signer<Ctx>>>,
        network: NetworkRef<Ctx>,
        host: HostRef<Ctx>,
        wal: WalRef<Ctx>,
        sync: Arc<OnceLock<SyncRef<Ctx>>>,
        metrics: Metrics,
        tx_event: TxEvent<Ctx>,
        value_admission: ValueAdmissionPublisher<Ctx>,
        node: NodeRef,
        span: tracing::Span,
    ) -> Result<ActorRef<Msg<Ctx>>, ractor::SpawnErr> {
        let actor = Self {
            ctx,
            params,
            consensus_config,
            verifier,
            signer,
            network,
            host,
            wal,
            sync,
            metrics,
            tx_event,
            value_admission,
            node,
            span,
        };

        let (actor_ref, _) = Actor::spawn(None, actor, ()).await?;
        Ok(actor_ref)
    }

    fn signer(&self) -> &dyn Signer<Ctx> {
        self.signer.as_deref().expect(
            "BUG: signing effect produced but no signer configured; \
             this node should not be a validator",
        )
    }

    async fn process_input(
        &self,
        myself: &ActorRef<Msg<Ctx>>,
        state: &mut State<Ctx>,
        input: ConsensusInput<Ctx>,
    ) -> Result<(), ConsensusError<Ctx>> {
        self.process_input_with_sync_request(myself, state, input, None)
            .await
    }

    async fn process_sync_response(
        &self,
        myself: &ActorRef<Msg<Ctx>>,
        state: &mut State<Ctx>,
        request_id: OutboundRequestId,
        response: CoreValueResponse<Ctx>,
    ) -> Result<(), ConsensusError<Ctx>> {
        self.process_input_with_sync_request(
            myself,
            state,
            ConsensusInput::SyncValueResponse(response),
            Some(request_id),
        )
        .await
    }

    async fn process_input_with_sync_request(
        &self,
        myself: &ActorRef<Msg<Ctx>>,
        state: &mut State<Ctx>,
        input: ConsensusInput<Ctx>,
        sync_request_id: Option<OutboundRequestId>,
    ) -> Result<(), ConsensusError<Ctx>> {
        malachitebft_core_consensus::process!(
            input: input,
            state: state.consensus.as_mut().expect("Consensus not started"),
            metrics: &self.metrics,
            with: effect => {
                let handler_state = HandlerState {
                    phase: state.phase,
                    is_validator: state.is_validator,
                    timers: &mut state.timers,
                    timeouts: state.timeouts,
                    sync_request_id: sync_request_id.clone(),
                };

                self.handle_effect(myself, handler_state, effect).await
            }
        )
    }

    #[async_recursion]
    async fn process_buffered_msgs(
        &self,
        myself: &ActorRef<Msg<Ctx>>,
        state: &mut State<Ctx>,
    ) -> Result<(), ActorProcessingErr> {
        if state.msg_buffer.is_empty() {
            return Ok(());
        }

        info!(count = %state.msg_buffer.len(), "Replaying buffered messages");

        while let Some(msg) = state.msg_buffer.pop() {
            debug!("Replaying buffered message: {msg}");

            self.handle_msg(myself.clone(), state, msg).await?;
        }

        Ok(())
    }

    /// Meter a message that was dropped from the buffer instead of being
    /// handed to consensus.
    fn report_dropped_msg(&self, msg: &Msg<Ctx>, reason: DropReason) {
        self.metrics
            .dropped_buffered_messages
            .get_or_create(&DropReasonLabel::new(reason))
            .inc();

        // A dropped sync message is not recovered: the sync actor keeps its
        // range reserved until consensus advances past it.
        if is_sync_application_msg(msg) {
            error!(
                ?reason,
                "Dropped sync message, catch-up cannot make progress: {msg}"
            );
        }
    }

    async fn handle_msg(
        &self,
        myself: ActorRef<Msg<Ctx>>,
        state: &mut State<Ctx>,
        msg: Msg<Ctx>,
    ) -> Result<(), ActorProcessingErr> {
        match msg {
            Msg::StartHeight(height, params) => {
                // Check that the validator set is provided and that it is not empty
                if params.validator_set.count() == 0 {
                    return Err(eyre!("Validator set for height {height} is empty").into());
                }

                // Check that the height is the one after the height consensus is at
                if let Some(current) = state.consensus.as_ref().map(|c| c.height()) {
                    let expected = current.increment();
                    if height != expected {
                        return Err(eyre!(
                            "Cannot start height {height}: consensus is at height {current}, \
                             so the next height must be {expected}"
                        )
                        .into());
                    }
                }

                // Initialize consensus state if this is the first height we start
                if state.consensus.is_none() {
                    state.consensus = Some(ConsensusState::new(
                        self.ctx.clone(),
                        height,
                        params.validator_set.clone(),
                        self.params.clone(),
                        self.consensus_config.queue_capacity,
                        self.consensus_config.queue_per_height_capacity,
                    ));
                }

                self.tx_event.send(|| Event::StartedHeight(height));

                // Determine if this node is an active validator for this height.
                // Mirrors ConsensusState::is_active_validator(): both `enabled` and
                // validator set membership must hold.
                state.is_validator = self.params.enabled
                    && params
                        .validator_set
                        .get_by_address(&self.params.address)
                        .is_some();

                // Push validator set to network layer
                if let Err(e) = self
                    .network
                    .cast(NetworkMsg::UpdateValidatorSet(params.validator_set.clone()))
                {
                    error!(%height, "Error pushing validator set to network layer: {e}");
                }

                // Fetch entries from the WAL.
                // Non-validators skip WAL recovery and reset any stale entries.
                //
                // Startup-path WAL errors take the liveness path: no signing has
                // happened yet this run, so an orchestrator restart is safe.
                let wal_entries = if !state.is_validator {
                    stop_on_failure(self.wal_reset(height), |e| {
                        format!("wal_reset (non-validator) at height {height} failed: {e}")
                    })
                    .await?;

                    vec![]
                } else {
                    stop_on_failure(self.wal_fetch(height), |e| {
                        format!("wal_fetch at height {height} failed: {e}")
                    })
                    .await?
                };

                // Update the timeouts
                state.timeouts = params.timeouts;

                // Start consensus for the given height
                stop_on_failure(
                    self.process_input(
                        &myself,
                        state,
                        ConsensusInput::StartHeight(
                            height,
                            params.validator_set,
                            params.target_time,
                            params.vote_extension_policy,
                        ),
                    ),
                    |e| format!("starting height {height} failed: {e}"),
                )
                .await?;

                if !wal_entries.is_empty() {
                    state.set_phase(Phase::Recovering);

                    self.wal_replay(&myself, state, height, wal_entries).await;
                }

                // Set the phase to `Running` now that we have replayed the WAL
                state.set_phase(Phase::Running);

                // Notify the sync actor that we have started a new height.
                // NOTE: SyncMsg::Decided is sent separately via Msg::DecisionCommitted,
                // which fires when the app confirms the decision commit (after Effect::Decide).
                notify_sync(&self.sync, SyncMsg::StartedHeight(height));

                // Process any buffered messages, now that we are in the `Running` phase
                self.process_buffered_msgs(&myself, state).await?;

                Ok(())
            }

            Msg::ProposeValue(value) => {
                stop_on_failure(
                    self.process_input(&myself, state, ConsensusInput::Propose(value.clone())),
                    |e| {
                        format!(
                            "processing ProposeValue at height {} round {} failed: {e}",
                            value.height, value.round
                        )
                    },
                )
                .await?;

                self.tx_event.send(|| Event::ProposedValue(value));

                Ok(())
            }

            Msg::NetworkEvent(event) => {
                match event {
                    NetworkEvent::Listening(address) => {
                        info!(%address, "Listening");

                        if state.phase == Phase::Unstarted {
                            state.set_phase(Phase::Ready);

                            self.host.call_and_forward(
                                |reply_to| HostMsg::ConsensusReady { reply_to },
                                &myself,
                                |(height, params)| ConsensusMsg::StartHeight(height, params),
                                None,
                            )?;
                        }
                    }

                    NetworkEvent::PeerConnected(peer_id) => {
                        if !state.connected_peers.insert(peer_id) {
                            // We already saw that peer, ignoring...
                            return Ok(());
                        }

                        info!(%peer_id, total = %state.connected_peers.len(), "Connected to peer");

                        self.metrics.connected_peers.inc();
                    }

                    NetworkEvent::PeerDisconnected(peer_id) => {
                        info!(%peer_id, "Disconnected from peer");

                        if state.connected_peers.remove(&peer_id) {
                            self.metrics.connected_peers.dec();
                        }
                    }

                    NetworkEvent::Vote(from, vote) => {
                        self.tx_event
                            .send(|| Event::Received(SignedConsensusMsg::Vote(vote.clone())));

                        stop_on_failure(
                            self.process_input(&myself, state, ConsensusInput::Vote(vote)),
                            |e| format!("processing vote from {from} failed: {e}"),
                        )
                        .await?;
                    }

                    NetworkEvent::Proposal(from, proposal) => {
                        self.tx_event.send(|| {
                            Event::Received(SignedConsensusMsg::Proposal(proposal.clone()))
                        });

                        stop_on_failure(
                            self.process_input(&myself, state, ConsensusInput::Proposal(proposal)),
                            |e| format!("processing proposal from {from} failed: {e}"),
                        )
                        .await?;
                    }

                    NetworkEvent::PolkaCertificate(from, certificate) => {
                        stop_on_failure(
                            self.process_input(
                                &myself,
                                state,
                                ConsensusInput::PolkaCertificate(certificate),
                            ),
                            |e| format!("processing polka certificate from {from} failed: {e}"),
                        )
                        .await?;
                    }

                    NetworkEvent::RoundCertificate(from, certificate) => {
                        stop_on_failure(
                            self.process_input(
                                &myself,
                                state,
                                ConsensusInput::RoundCertificate(certificate),
                            ),
                            |e| format!("processing round certificate from {from} failed: {e}"),
                        )
                        .await?;
                    }

                    NetworkEvent::ProposalPart(from, published_by, part) => {
                        if self.params.value_payload.proposal_only() {
                            error!(%from, "Properly configured peer should never send proposal part messages in Proposal mode");
                            return Ok(());
                        }

                        self.host
                            .call_and_forward(
                                |reply_to| HostMsg::ReceivedProposalPart {
                                    from,
                                    published_by,
                                    part,
                                    reply_to,
                                },
                                &myself,
                                move |value| {
                                    Msg::ReceivedProposedValue(value, ValueOrigin::Consensus)
                                },
                                None,
                            )
                            .map_err(|e| {
                                eyre!("Error when forwarding proposal parts to host: {e}")
                            })?;
                    }

                    NetworkEvent::ValidatorProofReceived { peer_id, proof } => {
                        use malachitebft_network::validator_proof::ProofVerificationResult;

                        // Note: peer_id match is already verified in network layer

                        // Verify signature using public_key in proof
                        let verification = self.verifier.verify_validator_proof(&proof).await;

                        let (result, public_key_bytes) = match verification {
                            Ok(v) if v.is_valid() => {
                                debug!(
                                    %peer_id,
                                    public_key = %hex::encode(&proof.public_key),
                                    "Valid validator proof received"
                                );
                                (
                                    ProofVerificationResult::Valid,
                                    Some(proof.public_key.clone()),
                                )
                            }
                            Ok(_) => {
                                warn!(%peer_id, "Invalid validator proof signature");
                                (ProofVerificationResult::Invalid, None)
                            }
                            Err(e) => {
                                warn!(%peer_id, "Error verifying validator proof: {e}");
                                (ProofVerificationResult::Invalid, None)
                            }
                        };

                        // Send verification result to network layer
                        if let Err(e) = self.network.cast(NetworkMsg::ValidatorProofVerified {
                            peer_id,
                            result,
                            public_key: public_key_bytes,
                        }) {
                            error!(%peer_id, ?result, "Error sending validator proof result: {e}");
                        }
                    }

                    _ => {}
                }

                Ok(())
            }

            Msg::TimeoutElapsed(elapsed) => {
                let Some(timeout) = state.timers.intercept_timer_msg(elapsed) else {
                    // Timer was cancelled or already processed, ignore
                    return Ok(());
                };

                stop_on_failure(self.timeout_elapsed(&myself, state, timeout), |e| {
                    format!("processing TimeoutElapsed message failed: {e}")
                })
                .await?;

                Ok(())
            }

            Msg::ReceivedProposedValue(value, origin) => {
                self.tx_event
                    .send(|| Event::ReceivedProposedValue(value.clone(), origin));

                stop_on_failure(
                    self.process_input(
                        &myself,
                        state,
                        ConsensusInput::ProposedValue(value, origin),
                    ),
                    |e| format!("processing ReceivedProposedValue message failed: {e}"),
                )
                .await?;

                Ok(())
            }

            Msg::ProcessSyncResponse(request_id, response) => {
                let height = response.certificate.height;
                let round = response.certificate.round;
                let value = response.certificate.value_id.clone();
                let peer = response.peer;

                debug!(
                    %height, %round, %value, %peer,
                    "Processing sync response"
                );

                stop_on_failure(
                    self.process_sync_response(&myself, state, request_id, response),
                    |e| {
                        format!(
                            "processing sync response from {peer} at height {height} round {round} value {value} failed: {e}"
                        )
                    },
                )
                .await?;

                Ok(())
            }

            Msg::DecisionCommitted(height) => {
                // The application has confirmed that the decision has been committed.
                // Notify the sync actor so it can advertise this height to peers.
                notify_sync(&self.sync, SyncMsg::Decided(height));

                Ok(())
            }

            Msg::DumpState(reply_to) => {
                let state_dump = if let Some(consensus) = &state.consensus {
                    info!(
                        height = %consensus.height(),
                        round  = %consensus.round(),
                        "Dumping consensus state"
                    );

                    Some(StateDump::new(consensus))
                } else {
                    info!("Dumping consensus state: not started");
                    None
                };

                if let Err(e) = reply_to.send(state_dump) {
                    error!("Failed to reply with state dump: {e}");
                }

                Ok(())
            }
        }
    }

    async fn timeout_elapsed(
        &self,
        myself: &ActorRef<Msg<Ctx>>,
        state: &mut State<Ctx>,
        timeout: Timeout,
    ) -> Result<(), ConsensusError<Ctx>> {
        // Make sure the associated timer is cancelled
        state.timers.cancel(&timeout);

        // Print debug information if the timeout is for a prevote or precommit
        if matches!(
            timeout.kind,
            TimeoutKind::Prevote | TimeoutKind::Precommit | TimeoutKind::Rebroadcast
        ) {
            info!(step = ?timeout.kind, "Timeout elapsed");

            state.consensus.as_ref().inspect(|consensus| {
                consensus.print_state();
            });
        }

        // Process the timeout event
        self.process_input(myself, state, ConsensusInput::TimeoutElapsed(timeout))
            .await?;

        Ok(())
    }

    async fn wal_reset(&self, height: Ctx::Height) -> Result<(), ActorProcessingErr> {
        let result = ractor::call!(self.wal, WalMsg::Reset, height);

        match result {
            Ok(Ok(())) => {
                // Success
            }
            Ok(Err(e)) => {
                error!(%height, "Failed to reset WAL: {e}");
                return Err(e
                    .wrap_err(format!("Failed to reset WAL for height {height}"))
                    .into());
            }
            Err(e) => {
                error!(%height, "Failed to send Reset command to WAL actor: {e}");
                return Err(eyre!(e)
                    .wrap_err(format!(
                        "Failed to send Reset command to WAL actor for height {height}"
                    ))
                    .into());
            }
        }

        Ok(())
    }

    async fn wal_fetch(
        &self,
        height: Ctx::Height,
    ) -> Result<Vec<io::Result<ConsensusInput<Ctx>>>, ActorProcessingErr> {
        let result = ractor::call!(self.wal, WalMsg::StartedHeight, height)?;

        match result {
            Ok(entries) if entries.is_empty() => {
                debug!(%height, "No WAL entries to replay");

                // Nothing to replay
                Ok(Vec::new())
            }

            Ok(entries) => {
                info!("Found {} WAL entries", entries.len());

                Ok(entries)
            }

            Err(e) => {
                error!(%height, "Error when notifying WAL of started height: {e}");

                self.tx_event.send(|| Event::WalResetError(Arc::new(e)));

                Err(eyre!("Failed to fetch WAL entries for height {height}").into())
            }
        }
    }

    async fn wal_replay(
        &self,
        myself: &ActorRef<Msg<Ctx>>,
        state: &mut State<Ctx>,
        height: Ctx::Height,
        entries: Vec<io::Result<ConsensusInput<Ctx>>>,
    ) {
        assert_eq!(state.phase, Phase::Recovering);

        if entries.is_empty() {
            return;
        }

        info!("Replaying {} WAL entries", entries.len());

        state
            .consensus
            .as_mut()
            .expect("StartHeight initializes consensus before WAL replay")
            .record_recovered_own_precommit_extensions(
                entries.iter().filter_map(|entry| entry.as_ref().ok()),
            );

        self.tx_event
            .send(|| Event::WalReplayBegin(height, entries.len()));

        // Index our own recorded messages before feeding anything back in.
        // This way we don't need any assumption on the position of votes/proposals in the WAL
        state
            .consensus
            .as_mut()
            .expect("Consensus not started")
            .index_wal_entries(entries.iter().flatten());

        // Replay WAL entries, stopping at the first corrupted entry
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    let error = Arc::new(e);

                    self.tx_event
                        .send(|| Event::WalCorrupted(Arc::clone(&error)));

                    hang_on_safety_failure(&self.node, async { Err::<(), _>(error) }, |e| {
                        format!("Corrupted WAL entry encountered: {e}")
                    })
                    .await;

                    unreachable!()
                }
            };

            self.tx_event.send(|| Event::WalReplayEntry(entry.clone()));

            info!("Replaying entry: {entry:?}");

            // Replay starts on a clean driver, so the timer-cancel side-effect performed by
            // `timeout_elapsed` for live timeouts is unnecessary here — feeding the input
            // directly is sufficient.
            if let Err(e) = self.process_input(myself, state, entry).await {
                error!("Error when replaying entry: {e}");

                let e = Arc::new(e);
                self.tx_event.send({
                    let e = Arc::clone(&e);
                    || Event::WalReplayError(e)
                });

                hang_on_safety_failure(&self.node, async { Err::<(), _>(e) }, |e| {
                    format!("WAL replay entry cannot be applied: {e}")
                })
                .await;

                unreachable!()
            }
        }

        // Past the end of the log: everything from here on is derived for the first time.
        state
            .consensus
            .as_mut()
            .expect("Consensus not started")
            .reset_entries_index();

        self.tx_event.send(|| Event::WalReplayDone(state.height()));
    }

    fn get_value(
        &self,
        myself: &ActorRef<Msg<Ctx>>,
        height: Ctx::Height,
        round: Round,
        timeout: Duration,
    ) -> Result<(), ActorProcessingErr> {
        // Call `GetValue` on the Host actor, and forward the reply
        // to the current actor, wrapping it in `Msg::ProposeValue`.
        self.host.call_and_forward(
            |reply_to| HostMsg::GetValue {
                height,
                round,
                timeout,
                reply_to,
            },
            myself,
            Msg::<Ctx>::ProposeValue,
            None,
        )?;

        Ok(())
    }

    async fn extend_vote(
        &self,
        height: Ctx::Height,
        round: Round,
        value_id: ValueId<Ctx>,
        vote_extension_policy: VoteExtensionPolicy,
    ) -> Result<Option<Ctx::Extension>, ActorProcessingErr> {
        ractor::call!(self.host, |reply_to| HostMsg::ExtendVote {
            height,
            round,
            value_id,
            vote_extension_policy,
            reply_to
        })
        .map_err(|e| eyre!("Failed to extend vote: {e:?}").into())
    }

    /// Ask the application about every extension in one call.
    ///
    /// The answers must arrive one per extension, in the order the extensions
    /// were given, each naming the address it answers for. `Err` means the
    /// reply cannot be applied.
    async fn verify_vote_extensions(
        &self,
        height: Ctx::Height,
        round: Round,
        value_id: ValueId<Ctx>,
        extensions: Vec<(Ctx::Address, Ctx::Extension)>,
    ) -> Result<VoteExtensionVerdicts<Ctx>, String> {
        let asked: Vec<Ctx::Address> = extensions
            .iter()
            .map(|(address, _)| address.clone())
            .collect();

        let answers = ractor::call!(self.host, |reply_to| HostMsg::VerifyVoteExtensions {
            height,
            round,
            value_id,
            extensions,
            reply_to
        })
        .map_err(|e| format!("Failed to verify vote extensions: {e:?}"))?;

        let answered: Vec<_> = answers.iter().map(|(address, _)| address.clone()).collect();
        if let Some(reason) = vote_extension_reply_mismatch(&asked, &answered) {
            return Err(reason);
        }

        Ok(answers)
    }

    /// Ask the application about every extension carried by a commit
    /// certificate whose policy and signatures already verified.
    ///
    /// `Ok` is the certificate verdict: the application refused the first
    /// extension it rejected. `Err` is a local reply that cannot be applied;
    /// the caller returns it from the handler so the height is re-requested
    /// and the peer is not faulted.
    async fn verify_certificate_vote_extensions(
        &self,
        certificate: &ExtendedCommitCertificate<Ctx>,
    ) -> Result<Result<(), CertificateError<Ctx>>, String> {
        let extensions: Vec<_> = certificate
            .commit_signatures
            .iter()
            .filter_map(|signature| {
                signature
                    .extension
                    .as_ref()
                    .map(|extension| (signature.address.clone(), extension.message.clone()))
            })
            .collect();

        if extensions.is_empty() {
            return Ok(Ok(()));
        }

        let results = self
            .verify_vote_extensions(
                certificate.height,
                certificate.round,
                certificate.value_id.clone(),
                extensions,
            )
            .await?;

        for (address, result) in results {
            if let Err(e) = result {
                warn!(
                    certificate.height = %certificate.height,
                    certificate.round = %certificate.round,
                    validator = %address,
                    "Synced commit certificate rejected by application vote-extension check: {e}"
                );

                // Signatures were already verified. Either application error
                // is a refusal of the extension contents.
                return Ok(Err(CertificateError::InvalidVoteExtension(address)));
            }
        }

        Ok(Ok(()))
    }

    async fn wal_append(
        &self,
        height: Ctx::Height,
        entry: ConsensusInput<Ctx>,
        phase: Phase,
        is_validator: bool,
    ) -> Result<(), WalFailure> {
        if phase == Phase::Recovering || !is_validator {
            // During recovery we replay rather than write; non-validators don't
            // persist — neither is an error.
            return Ok(());
        }

        match ractor::call!(self.wal, WalMsg::Append, height, entry) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(WalFailure::Write(e)),
            Err(e) => Err(WalFailure::Transport(e.to_string())),
        }
    }

    async fn wal_flush(&self, phase: Phase, is_validator: bool) -> Result<(), WalFailure> {
        if phase == Phase::Recovering || !is_validator {
            return Ok(());
        }

        match ractor::call!(self.wal, WalMsg::Flush) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(WalFailure::Flush(e)),
            Err(e) => Err(WalFailure::Transport(e.to_string())),
        }
    }

    async fn handle_effect(
        &self,
        myself: &ActorRef<Msg<Ctx>>,
        state: HandlerState<'_, Ctx>,
        effect: Effect<Ctx>,
    ) -> Result<Resume<Ctx>, ActorProcessingErr> {
        match effect {
            Effect::CancelAllTimeouts(r) => {
                state.timers.cancel_all();
                Ok(r.resume_with(()))
            }

            Effect::CancelTimeout(timeout, r) => {
                state.timers.cancel(&timeout);
                Ok(r.resume_with(()))
            }

            Effect::ScheduleTimeout(timeout, r) => {
                let duration = state.timeouts.duration_for(timeout);
                state.timers.start_timer(timeout, duration);

                Ok(r.resume_with(()))
            }

            Effect::StartRound(height, round, proposer, role, admission, r) => {
                // Flush prior-round writes before starting a new round.
                // Belt-and-suspenders: the publish-path flush is the primary
                // barrier, but this guards against an effect reordering that
                // would skip it.
                hang_on_safety_failure(
                    &self.node,
                    self.wal_flush(state.phase, state.is_validator),
                    |e| format!("wal_flush before StartRound (h={height}, r={round}) failed: {e}"),
                )
                .await;

                // Publish the round's snapshot first: consensus handles nothing else until the
                // host replies, so the host reads this snapshot while it handles the round start.
                self.value_admission
                    .publish(admission_in_phase(state.phase, admission));

                let undecided_values =
                    ractor::call!(self.host, |reply_to| HostMsg::StartedRound {
                        height,
                        round,
                        proposer: proposer.clone(),
                        role,
                        reply_to,
                    })?;

                for value in undecided_values {
                    let _ = myself.cast(Msg::ReceivedProposedValue(value, ValueOrigin::Consensus));
                }

                self.tx_event
                    .send(|| Event::StartedRound(height, round, proposer, role));

                Ok(r.resume_with(()))
            }

            // A signer error is handled like a refusal: consensus abstains instead of failing the
            // actor, live and during WAL replay, and signs again once the signer answers.
            Effect::SignProposal(proposal, r) => {
                let start = Instant::now();
                let (height, round) = (proposal.height(), proposal.round());

                let signed_proposal = match self.signer().sign_proposal(proposal).await {
                    Ok(Some(signed_proposal)) => {
                        self.metrics
                            .signature_signing_time
                            .observe(start.elapsed().as_secs_f64());
                        Some(signed_proposal)
                    }
                    Ok(None) => {
                        self.metrics
                            .signing_refusals
                            .get_or_create(&SigningRefusalLabel::new(RefusedMessage::Proposal))
                            .inc();
                        None
                    }
                    Err(e) => {
                        error!(%height, %round, "Failed to sign proposal, abstaining: {e}");
                        self.metrics
                            .signing_errors
                            .get_or_create(&SigningErrorLabel::new(RefusedMessage::Proposal))
                            .inc();
                        None
                    }
                };

                Ok(r.resume_with(signed_proposal))
            }

            Effect::SignVote(vote, r) => {
                let start = Instant::now();
                let (height, round, vote_type) = (vote.height(), vote.round(), vote.vote_type());
                let kind = match vote_type {
                    VoteType::Prevote => RefusedMessage::Prevote,
                    VoteType::Precommit => RefusedMessage::Precommit,
                };

                let signed_vote = match self.signer().sign_vote(vote).await {
                    Ok(Some(signed_vote)) => {
                        self.metrics
                            .signature_signing_time
                            .observe(start.elapsed().as_secs_f64());
                        Some(signed_vote)
                    }
                    Ok(None) => {
                        self.metrics
                            .signing_refusals
                            .get_or_create(&SigningRefusalLabel::new(kind))
                            .inc();
                        None
                    }
                    Err(e) => {
                        error!(%height, %round, ?vote_type, "Failed to sign vote, abstaining: {e}");
                        self.metrics
                            .signing_errors
                            .get_or_create(&SigningErrorLabel::new(kind))
                            .inc();
                        None
                    }
                };

                Ok(r.resume_with(signed_vote))
            }

            Effect::VerifySignature(msg, pk, r) => {
                use malachitebft_core_consensus::ConsensusMsg as Msg;

                let start = Instant::now();

                let result = match msg.message {
                    Msg::Vote(v) => {
                        self.verifier
                            .verify_signed_vote(&v, &msg.signature, &pk)
                            .await
                    }
                    Msg::Proposal(p) => {
                        self.verifier
                            .verify_signed_proposal(&p, &msg.signature, &pk)
                            .await
                    }
                };

                self.metrics
                    .signature_verification_time
                    .observe(start.elapsed().as_secs_f64());

                // An incomplete check (`Err`) is treated as invalid. Returning
                // the error from `handle_effect` would make `process!` resume
                // with `Continue`, which then fails the consensus actor as
                // `Error::UnexpectedResume` — a gossip peer must not be able
                // to do that.
                let valid = match result {
                    Ok(result) => result.is_valid(),
                    Err(error) => {
                        warn!(
                            %error,
                            "Signature verification could not complete; treating as invalid"
                        );
                        false
                    }
                };

                Ok(r.resume_with(valid))
            }

            Effect::VerifyCommitCertificate(certificate, validator_set, thresholds, r) => {
                let result = self
                    .verifier
                    .verify_commit_certificate(&self.ctx, &certificate, &validator_set, thresholds)
                    .await;

                Ok(r.resume_with(result))
            }

            Effect::VerifyPolkaCertificate(certificate, validator_set, thresholds, r) => {
                let result = self
                    .verifier
                    .verify_polka_certificate(&self.ctx, &certificate, &validator_set, thresholds)
                    .await;

                Ok(r.resume_with(result))
            }

            Effect::VerifyExtendedCommitCertificate(
                certificate,
                validator_set,
                thresholds,
                vote_extension_policy,
                r,
            ) => {
                let result = self
                    .verifier
                    .verify_extended_commit_certificate(
                        &self.ctx,
                        &certificate,
                        &validator_set,
                        thresholds,
                        vote_extension_policy,
                    )
                    .await;

                if result.is_err() {
                    return Ok(r.resume_with(result));
                }

                // Policy and signatures hold. The application has not yet seen
                // the extensions themselves, so ask about all of them at once,
                // as the live precommit path asks about its one.
                let result = match self.verify_certificate_vote_extensions(&certificate).await {
                    Ok(result) => result,
                    Err(reason) => {
                        warn!(
                            certificate.height = %certificate.height,
                            certificate.round = %certificate.round,
                            "Synced certificate vote-extension reply could not be applied; re-requesting the height: {reason}"
                        );
                        return Err(eyre!(reason).into());
                    }
                };

                Ok(r.resume_with(result))
            }

            Effect::VerifyRoundCertificate(certificate, validator_set, thresholds, r) => {
                let result = self
                    .verifier
                    .verify_round_certificate(&self.ctx, &certificate, &validator_set, thresholds)
                    .await;

                Ok(r.resume_with(result))
            }

            Effect::ExtendVote(height, round, value_id, vote_extension_policy, r) => {
                // Only emitted under VoteExtensionPolicy::Required.
                let Some(extension) = self
                    .extend_vote(height, round, value_id.clone(), vote_extension_policy)
                    .await?
                else {
                    error!(%height, %round, %value_id, "Host returned no vote extension");
                    return Ok(r.resume_with(None));
                };

                let scope = VoteExtensionScope::new(
                    height,
                    round,
                    value_id.clone(),
                    self.params.address.clone(),
                );

                match self.signer().sign_vote_extension(scope, extension).await {
                    Ok(signed_extension) => Ok(r.resume_with(Some(signed_extension))),
                    Err(e) => {
                        error!(%height, %round, %value_id, "Failed to sign vote extension: {e}");
                        Ok(r.resume_with(None))
                    }
                }
            }

            Effect::VerifyVoteExtension(
                height,
                round,
                value_id,
                validator_address,
                signed_extension,
                pk,
                r,
            ) => {
                let scope = VoteExtensionScope::new(
                    height,
                    round,
                    value_id.clone(),
                    validator_address.clone(),
                );

                let result = self
                    .verifier
                    .verify_signed_vote_extension(
                        &scope,
                        &signed_extension.message,
                        &signed_extension.signature,
                        &pk,
                    )
                    .await?;

                if result.is_invalid() {
                    return Ok(r.resume_with(Err(VoteExtensionError::InvalidSignature)));
                }

                let extension = signed_extension.message;
                let verdicts = match self
                    .verify_vote_extensions(
                        height,
                        round,
                        value_id.clone(),
                        vec![(validator_address.clone(), extension)],
                    )
                    .await
                {
                    Ok(verdicts) => verdicts,
                    Err(reason) => {
                        warn!(
                            %height,
                            %round,
                            %value_id,
                            validator = %validator_address,
                            "Vote extension reply could not be applied; dropping the vote: {reason}"
                        );
                        return Ok(r.resume_with(Err(VoteExtensionError::InvalidVoteExtension)));
                    }
                };

                Ok(r.resume_with(
                    verdicts
                        .into_iter()
                        .next()
                        .map(|(_, result)| result)
                        .unwrap_or(Err(VoteExtensionError::InvalidVoteExtension)),
                ))
            }

            Effect::PublishConsensusMsg(msg, r) => {
                // Flush the WAL before the signed message escapes to peers.
                // The entry was appended by `WalAppend`; broadcasting ahead of a
                // durable WAL is the double-sign vector documented on `WalFailure`.
                hang_on_safety_failure(
                    &self.node,
                    self.wal_flush(state.phase, state.is_validator),
                    |e| format!("wal_flush before PublishConsensusMsg failed: {e}"),
                )
                .await;

                // Notify any subscribers that we are about to publish a message
                self.tx_event.send(|| Event::Published(msg.clone()));

                self.network
                    .cast(NetworkMsg::PublishConsensusMsg(msg))
                    .map_err(|e| eyre!("Error when broadcasting consensus message: {e:?}"))?;

                Ok(r.resume_with(()))
            }

            Effect::PublishLivenessMsg(msg, r) => {
                // A certificate can carry our own vote, appended but not yet
                // flushed, so the same barrier as `PublishConsensusMsg` applies.
                hang_on_safety_failure(
                    &self.node,
                    self.wal_flush(state.phase, state.is_validator),
                    |e| format!("wal_flush before PublishLivenessMsg failed: {e}"),
                )
                .await;

                match msg {
                    LivenessMsg::Vote(ref msg) => {
                        self.tx_event.send(|| Event::RepublishVote(msg.clone()));
                    }
                    LivenessMsg::PolkaCertificate(ref certificate) => {
                        self.tx_event
                            .send(|| Event::PolkaCertificate(certificate.clone()));
                    }
                    LivenessMsg::SkipRoundCertificate(ref certificate) => {
                        self.tx_event
                            .send(|| Event::SkipRoundCertificate(certificate.clone()));
                    }
                }

                self.network
                    .cast(NetworkMsg::PublishLivenessMsg(msg))
                    .map_err(|e| eyre!("Error when broadcasting liveness message: {e:?}"))?;

                Ok(r.resume_with(()))
            }

            Effect::RepublishVote(msg, r) => {
                // Notify any subscribers that we are about to rebroadcast a vote
                self.tx_event.send(|| Event::RepublishVote(msg.clone()));

                self.network
                    .cast(NetworkMsg::PublishLivenessMsg(LivenessMsg::Vote(msg)))
                    .map_err(|e| eyre!("Error when rebroadcasting vote message: {e:?}"))?;

                Ok(r.resume_with(()))
            }

            Effect::RepublishRoundCertificate(certificate, r) => {
                // Notify any subscribers that we are about to rebroadcast a round certificate
                self.tx_event
                    .send(|| Event::RebroadcastRoundCertificate(certificate.clone()));

                self.network
                    .cast(NetworkMsg::PublishLivenessMsg(
                        LivenessMsg::SkipRoundCertificate(certificate),
                    ))
                    .map_err(|e| {
                        eyre!("Error when rebroadcasting round certificate message: {e:?}")
                    })?;

                Ok(r.resume_with(()))
            }

            Effect::GetValue(height, round, timeout, r) => {
                let timeout_duration = state.timeouts.duration_for(timeout);

                self.get_value(myself, height, round, timeout_duration)
                    .map_err(|e| {
                        eyre!("Error when asking application for value to propose: {e:?}")
                    })?;

                Ok(r.resume_with(()))
            }

            Effect::RestreamProposal(height, round, valid_round, address, value_id, r) => {
                self.host
                    .cast(HostMsg::RestreamValue {
                        height,
                        round,
                        valid_round,
                        address,
                        value_id,
                    })
                    .map_err(|e| eyre!("Error when asking host to restream proposal: {e:?}"))?;

                Ok(r.resume_with(()))
            }

            Effect::Decide(certificate, extensions, r) => {
                assert!(!certificate.commit_signatures.is_empty());

                // Flush the WAL before committing a decision: a decision is
                // terminal for the height, so deciding ahead of a durable WAL
                // could let a restart pick a different value.
                let decide_height = certificate.height;
                hang_on_safety_failure(
                    &self.node,
                    self.wal_flush(state.phase, state.is_validator),
                    move |e| format!("wal_flush before Decide (h={decide_height}) failed: {e}"),
                )
                .await;

                // Notify any subscribers about the decided value
                self.tx_event.send(|| Event::Decided {
                    commit_certificate: certificate.clone(),
                });

                let height = certificate.height;

                // Notify the host about the decided value and wait for commit confirmation.
                // When the app replies, the forwarded DecisionCommitted message will notify
                // the sync actor, ensuring the decision is committed before we advertise it.
                self.host
                    .call_and_forward(
                        |reply_to| HostMsg::Decided {
                            certificate,
                            extensions,
                            reply_to,
                        },
                        myself,
                        move |()| Msg::<Ctx>::DecisionCommitted(height),
                        None,
                    )
                    .map_err(|e| eyre!("Error when sending decided value to host: {e:?}"))?;

                Ok(r.resume_with(()))
            }

            Effect::Finalize(certificate, extensions, evidence, r) => {
                assert!(!certificate.commit_signatures.is_empty());

                // Update metrics for equivocation evidence
                let proposal_evidence_count = evidence
                    .proposals
                    .iter()
                    .map(|(_, proposals)| proposals.len())
                    .sum::<usize>();
                let vote_evidence_count = evidence
                    .votes
                    .iter()
                    .map(|(_, votes)| votes.len())
                    .sum::<usize>();
                if proposal_evidence_count > 0 {
                    self.metrics
                        .equivocation_proposals
                        .inc_by(proposal_evidence_count as u64);
                }
                if vote_evidence_count > 0 {
                    self.metrics
                        .equivocation_votes
                        .inc_by(vote_evidence_count as u64);
                }

                if proposal_evidence_count > 0 || vote_evidence_count > 0 {
                    let validator_addresses = evidence
                        .proposals
                        .iter()
                        .map(|(addr, _)| addr.to_string())
                        .chain(evidence.votes.iter().map(|(addr, _)| addr.to_string()))
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .join(", ");

                    warn!(
                        height = %certificate.height,
                        round = %certificate.round,
                        proposal_evidence_count,
                        vote_evidence_count,
                        %validator_addresses,
                        "Equivocation evidence observed at finalization"
                    );
                }

                // Notify any subscribers about the finalized value
                self.tx_event.send(|| Event::Finalized {
                    commit_certificate: certificate.clone(),
                    evidence: evidence.clone(),
                });

                info!(
                    height = %certificate.height,
                    round = %certificate.round,
                    total_signatures = certificate.commit_signatures.len(),
                    "Height finalized with commit certificate"
                );

                let next_height = certificate.height.increment();

                // Notify the host about the finalized value
                self.host
                    .call_and_forward(
                        |reply_to| HostMsg::Finalized {
                            certificate,
                            extensions,
                            evidence,
                            reply_to,
                        },
                        myself,
                        move |params| Msg::StartHeight(next_height, params),
                        None,
                    )
                    .map_err(|e| eyre!("Error when sending finalized value to host: {e:?}"))?;

                Ok(r.resume_with(()))
            }

            Effect::CertRejectedSyncValue(peer, height, error, r) => {
                if let ConsensusError::InvalidCommitCertificate(certificate, e) = error {
                    error!(
                        %peer,
                        %certificate.height,
                        %certificate.round,
                        "Invalid certificate received: {e}"
                    );

                    match state.sync_request_id {
                        Some(request_id) => notify_sync(
                            &self.sync,
                            SyncMsg::PeerFault(peer, certificate.height, request_id),
                        ),
                        None => {
                            error!(
                                %peer,
                                %certificate.height,
                                "Rejected value has no originating sync request, re-requesting without attributing the fault"
                            );
                            notify_sync(&self.sync, SyncMsg::LocalTransientError(height));
                        }
                    }
                } else {
                    notify_sync(&self.sync, SyncMsg::LocalTransientError(height));
                }

                Ok(r.resume_with(()))
            }

            Effect::CertVerifiedSyncValue(value, proposer, r) => {
                let request_id = state.sync_request_id;
                let certificate_height = value.certificate.height;
                let certificate_round = value.certificate.round;
                let certificate_value_id = value.certificate.value_id.clone();

                let sync = Arc::clone(&self.sync);
                let myself = myself.clone();

                // Attribute the fault to the request that served the value, or fall
                // back to an unattributed re-request if the origin is unknown.
                let notify_peer_fault = {
                    let sync = Arc::clone(&self.sync);
                    let peer = value.peer;

                    move || match request_id {
                        Some(request_id) => notify_sync(
                            &sync,
                            SyncMsg::PeerFault(peer, certificate_height, request_id),
                        ),
                        None => {
                            error!(
                                %peer,
                                height = %certificate_height,
                                "Synced value has no originating sync request, re-requesting without attributing the fault"
                            );
                            notify_sync(&sync, SyncMsg::LocalTransientError(certificate_height));
                        }
                    }
                };

                cast_and_handle(
                    &self.host,
                    |reply_to| HostMsg::ProcessSyncedValue {
                        height: certificate_height,
                        round: certificate_round,
                        proposer,
                        value_bytes: value.value_bytes,
                        certificate_value_id,
                        reply_to,
                    },
                    move |result| match result {
                        Ok(SyncedValueOutcome::Verdict(mut proposed)) => {
                            if proposed.value.id() == value.certificate.value_id {
                                if let Some(host_round) =
                                    set_certificate_round(&mut proposed, certificate_round)
                                {
                                    warn!(
                                        height = %certificate_height,
                                        host_round = %host_round,
                                        certificate_round = %certificate_round,
                                        value_id = %value.certificate.value_id,
                                        "Host replied to a synced value with a round that differs from the commit certificate, using the certificate round"
                                    );
                                }

                                // Id matches the certificate — forward to consensus.
                                // A locally-invalid validity is still forwarded so the
                                // downstream `maybe_sync_decision` path can surface the
                                // version-skew diagnostic to operators.
                                let _ = myself.cast(Msg::<Ctx>::ReceivedProposedValue(
                                    proposed,
                                    ValueOrigin::Sync,
                                ));
                            } else {
                                // Decoded id disagrees with the certificate the peer
                                // sent: a peer-attributable fault, penalize + re-request.
                                warn!(
                                    peer = %value.peer,
                                    height = %certificate_height,
                                    proposed.value_id = %proposed.value.id(),
                                    certificate.value_id = %value.certificate.value_id,
                                    "Synced value id does not match commit certificate, rejecting"
                                );
                                notify_peer_fault();
                            }
                        }
                        Ok(SyncedValueOutcome::PeerFault) => {
                            // Peer-attributable fault (e.g. undecodable bytes):
                            // penalize the peer and re-request from another.
                            warn!(
                                peer = %value.peer,
                                height = %certificate_height,
                                "Host flagged synced value as a peer-attributable fault"
                            );
                            notify_peer_fault();
                        }
                        // Host-reported transient failure and a dropped reply port
                        // (host death / restart) are the same recovery: free the
                        // pending request slot without blaming the serving peer.
                        Ok(SyncedValueOutcome::LocalTransientError) | Err(ReplyDropped) => {
                            debug!(
                                peer = %value.peer,
                                height = %certificate_height,
                                "Host hit a local/transient error processing synced value; re-requesting without penalizing the peer"
                            );
                            notify_sync(&sync, SyncMsg::LocalTransientError(certificate_height));
                        }
                    },
                )?;

                Ok(r.resume_with(()))
            }

            Effect::WalAppend(height, entry, r) => {
                // Persist the signed message or timeout before it is broadcast,
                // alone or inside a certificate — the primary double-sign vector,
                // see `WalFailure`.
                hang_on_safety_failure(
                    &self.node,
                    self.wal_append(height, entry, state.phase, state.is_validator),
                    move |e| format!("wal_append at height {height} failed: {e}"),
                )
                .await;
                Ok(r.resume_with(()))
            }
        }
    }
}

#[async_trait]
impl<Ctx> Actor for Consensus<Ctx>
where
    Ctx: Context,
{
    type Msg = Msg<Ctx>;
    type State = State<Ctx>;
    type Arguments = ();

    #[tracing::instrument(
        name = "consensus",
        parent = &self.span,
        skip_all,
    )]
    async fn pre_start(
        &self,
        myself: ActorRef<Msg<Ctx>>,
        _args: (),
    ) -> Result<State<Ctx>, ActorProcessingErr> {
        info!("Consensus is starting");

        self.network
            .cast(NetworkMsg::Subscribe(Box::new(myself.clone())))?;

        Ok(State {
            timers: Timers::new(Box::new(myself)),
            timeouts: Ctx::Timeouts::default(),
            consensus: None,
            connected_peers: BTreeSet::new(),
            phase: Phase::Unstarted,
            is_validator: false,
            msg_buffer: MessageBuffer::new(MAX_BUFFER_SIZE),
        })
    }

    #[tracing::instrument(
        name = "consensus",
        parent = &self.span,
        skip_all,
        fields(height = %state.height(), round = %state.round())
    )]
    async fn post_start(
        &self,
        _myself: ActorRef<Msg<Ctx>>,
        state: &mut State<Ctx>,
    ) -> Result<(), ActorProcessingErr> {
        info!("Consensus has started");

        state.timers.cancel_all();
        Ok(())
    }

    #[tracing::instrument(
        name = "consensus",
        parent = &self.span,
        skip_all,
        fields(
            height = %span_height(state.height(), &msg),
            round = %span_round(state.round(), &msg)
        )
    )]
    async fn handle(
        &self,
        myself: ActorRef<Msg<Ctx>>,
        msg: Msg<Ctx>,
        state: &mut State<Ctx>,
    ) -> Result<(), ActorProcessingErr> {
        if state.phase != Phase::Running && should_buffer(&msg) {
            let _span = error_span!("buffer", phase = ?state.phase).entered();

            // Sync messages only exist once consensus is running: the sync actor
            // issues no request before `SyncMsg::StartedHeight`.
            debug_assert!(
                !is_sync_application_msg(&msg),
                "sync message reached the buffer"
            );

            if let Err(BufferFull(msg)) = state.msg_buffer.buffer(msg) {
                warn!("Buffer is full, dropping message: {msg}");
                self.report_dropped_msg(&msg, DropReason::BufferFull);
            }

            return Ok(());
        }

        let refresh_admission = may_change_value_admission(&msg);
        let result = self.handle_msg(myself, state, msg).await;

        if refresh_admission {
            let admission = admission_in_phase(
                state.phase,
                state
                    .consensus
                    .as_ref()
                    .map(|consensus| consensus.value_admission())
                    .unwrap_or_default(),
            );
            self.value_admission.publish(admission);
        }

        result
    }

    #[tracing::instrument(
        name = "consensus",
        parent = &self.span,
        skip_all,
        fields(
            height = %state.height(),
            round = %state.round()
        )
    )]
    async fn post_stop(
        &self,
        _myself: ActorRef<Self::Msg>,
        state: &mut State<Ctx>,
    ) -> Result<(), ActorProcessingErr> {
        info!("Consensus has stopped");
        state.timers.cancel_all();
        Ok(())
    }
}

/// Whether `msg` has to wait in the buffer until consensus reaches `Phase::Running`.
///
/// Matches exhaustively so that a new [`Msg`] or [`NetworkEvent`] variant has to be
/// classified here rather than silently defaulting to being buffered.
fn should_buffer<Ctx: Context>(msg: &Msg<Ctx>) -> bool {
    match msg {
        // Drive the actor into `Running`, or are answered from state that exists
        // in every phase.
        Msg::StartHeight(..) | Msg::DecisionCommitted(..) | Msg::DumpState(..) => false,

        // Inputs to the consensus state machine: only meaningful once a height runs.
        Msg::TimeoutElapsed(..)
        | Msg::ProposeValue(..)
        | Msg::ReceivedProposedValue(..)
        | Msg::ProcessSyncResponse(..) => true,

        Msg::NetworkEvent(event) => match event {
            // Peer bookkeeping and sync plumbing, independent of the current height.
            NetworkEvent::Listening(..)
            | NetworkEvent::PeerConnected(..)
            | NetworkEvent::PeerDisconnected(..)
            | NetworkEvent::PeerSubscribed(..)
            | NetworkEvent::ValidatorProofReceived { .. }
            | NetworkEvent::Status(..)
            | NetworkEvent::SyncRequest(..)
            | NetworkEvent::SyncResponse(..)
            | NetworkEvent::SyncRequestFailed(..)
            | NetworkEvent::SyncInboundRequestFailed(..) => false,

            // Consensus messages from peers.
            NetworkEvent::Vote(..)
            | NetworkEvent::Proposal(..)
            | NetworkEvent::ProposalPart(..)
            | NetworkEvent::PolkaCertificate(..)
            | NetworkEvent::RoundCertificate(..) => true,
        },
    }
}

/// `None` when each answer names the address that was asked, in order.
fn vote_extension_reply_mismatch<A>(asked: &[A], answered: &[A]) -> Option<String>
where
    A: PartialEq + fmt::Display,
{
    if answered.len() != asked.len() {
        return Some(format!(
            "Host answered {} of {} vote extensions",
            answered.len(),
            asked.len()
        ));
    }

    for (got, expected) in answered.iter().zip(asked) {
        if got != expected {
            return Some(format!(
                "Host answered for validator {got} where {expected} was asked"
            ));
        }
    }

    None
}

/// Set the round of a synced value to the round of its commit certificate.
///
/// Consensus looks up the commit certificate by the round of the value, so the
/// value reaches the sync decision path only if it carries the certificate round.
///
/// Returns the round the host replied with if it differs from the certificate round.
fn set_certificate_round<Ctx: Context>(
    proposed: &mut ProposedValue<Ctx>,
    certificate_round: Round,
) -> Option<Round> {
    if proposed.round == certificate_round {
        return None;
    }

    Some(core::mem::replace(&mut proposed.round, certificate_round))
}

/// Whether `msg` carries a value obtained through the sync protocol.
///
/// Matches exhaustively so that a new [`Msg`] variant has to be classified here
/// rather than defaulting to the loss-tolerant side.
fn is_sync_application_msg<Ctx: Context>(msg: &Msg<Ctx>) -> bool {
    match msg {
        Msg::ProcessSyncResponse(..) | Msg::ReceivedProposedValue(_, ValueOrigin::Sync) => true,
        Msg::ReceivedProposedValue(_, ValueOrigin::Consensus)
        | Msg::StartHeight(..)
        | Msg::NetworkEvent(..)
        | Msg::TimeoutElapsed(..)
        | Msg::ProposeValue(..)
        | Msg::DecisionCommitted(..)
        | Msg::DumpState(..) => false,
    }
}

/// The value admission snapshot to hand to the host in `phase`.
///
/// Before `Phase::Running` the keeper is empty or still being rebuilt from the WAL, and the
/// messages buffered meanwhile have not been processed yet, so the snapshot could reject a value
/// that they are about to make admissible. Admit every value instead: the host then does what it
/// would have done without a snapshot.
fn admission_in_phase<Ctx: Context>(
    phase: Phase,
    admission: ValueAdmission<Ctx>,
) -> ValueAdmission<Ctx> {
    if phase == Phase::Running {
        admission
    } else {
        ValueAdmission::default()
    }
}

/// Whether handling `msg` can change what the value admission snapshot covers: the keeper's
/// entries, the polka certificates, the height, or the phase.
///
/// Matches exhaustively so that a new [`Msg`] or [`NetworkEvent`] variant has to be classified
/// here. Only messages that never touch that state may skip the refresh.
fn may_change_value_admission<Ctx: Context>(msg: &Msg<Ctx>) -> bool {
    match msg {
        Msg::DumpState(..) => false,

        Msg::StartHeight(..)
        | Msg::DecisionCommitted(..)
        | Msg::TimeoutElapsed(..)
        | Msg::ProposeValue(..)
        | Msg::ReceivedProposedValue(..)
        | Msg::ProcessSyncResponse(..) => true,

        Msg::NetworkEvent(event) => match event {
            // Forwarded to the host as is; the assembled value comes back as
            // `Msg::ReceivedProposedValue`.
            NetworkEvent::ProposalPart(..) => false,

            // Peer bookkeeping and sync plumbing.
            NetworkEvent::Listening(..)
            | NetworkEvent::PeerConnected(..)
            | NetworkEvent::PeerDisconnected(..)
            | NetworkEvent::PeerSubscribed(..)
            | NetworkEvent::ValidatorProofReceived { .. }
            | NetworkEvent::Status(..)
            | NetworkEvent::SyncRequest(..)
            | NetworkEvent::SyncResponse(..)
            | NetworkEvent::SyncRequestFailed(..)
            | NetworkEvent::SyncInboundRequestFailed(..) => false,

            NetworkEvent::Vote(..)
            | NetworkEvent::Proposal(..)
            | NetworkEvent::PolkaCertificate(..)
            | NetworkEvent::RoundCertificate(..) => true,
        },
    }
}

/// Use the height we are about to start instead of the consensus state height
/// for the tracing span of the Consensus actor when starting a new height.
fn span_height<Ctx: Context>(height: Ctx::Height, msg: &Msg<Ctx>) -> Ctx::Height {
    match msg {
        Msg::StartHeight(h, _) => *h,
        _ => height,
    }
}

/// Use round 0 instead of the consensus state round for the tracing span of
/// the Consensus actor when starting a new height.
fn span_round<Ctx: Context>(round: Round, msg: &Msg<Ctx>) -> Round {
    match msg {
        Msg::StartHeight(_, _) => Round::new(0),
        _ => round,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;

    use async_trait::async_trait;
    use bytes::Bytes;
    use eyre::eyre;
    use malachitebft_config::ConsensusConfig;
    use malachitebft_core_consensus::full_proposal::MAX_PROPOSALS_PER_ROUND;
    use malachitebft_core_consensus::{
        process, Effect, Error, Input, LivenessMsg, Params, RecordKind, Resumable, Resume,
        SignedConsensusMsg, State,
    };
    use malachitebft_core_types::{
        ExtendedCommitCertificate, LinearTimeouts, NilOrVal, PolkaCertificate, Round,
        RoundCertificate, RoundCertificateType, SignedExtension, SignedProposal, SignedVote,
        ThresholdParams, Timeout, ValidatorProof, Validity, ValueOrigin, ValuePayload,
        ValueResponse, VoteExtensionPolicy, VoteExtensionScope,
    };
    use malachitebft_metrics::{Metrics, RefusedMessage, SigningErrorLabel, SigningRefusalLabel};
    use malachitebft_peer::PeerId;
    use malachitebft_signing::{Error as SigningError, Signer};
    use malachitebft_test::utils::validators::make_validators;
    use malachitebft_test::{
        Address, Ed25519Verifier, Height, Proposal, Signature, TestContext, ValidatorSet, Value,
        Vote,
    };
    use ractor::{Actor, ActorProcessingErr, ActorRef};
    use tokio::sync::mpsc;

    use super::{
        admission_in_phase, set_certificate_round, vote_extension_reply_mismatch, Consensus,
        ConsensusParams, ConsensusState, HandlerState, Msg, Phase, ProposedValue,
        State as ActorState, Timers, WalMsg, MAX_BUFFER_SIZE,
    };
    use crate::host::HostMsg;
    use crate::network::NetworkMsg;
    use crate::node::NodeMsg;
    use crate::util::events::TxEvent;
    use crate::util::msg_buffer::MessageBuffer;
    use crate::util::test_actors::spawn_ignore_actor;
    use crate::util::value_admission::ValueAdmissionPublisher;

    fn processed(result: Result<(), Error<TestContext>>) {
        result.expect("consensus processes the input");
    }

    fn synced_value(round: Round) -> ProposedValue<TestContext> {
        let (validator, _) = make_validators([1])[0].clone();

        ProposedValue {
            height: Height::new(1),
            round,
            valid_round: Round::Nil,
            proposer: validator.address,
            value: Value::new(42),
            validity: Validity::Valid,
        }
    }

    #[test]
    fn set_certificate_round_replaces_a_different_host_round() {
        let mut proposed = synced_value(Round::new(0));

        let host_round = set_certificate_round(&mut proposed, Round::new(1));

        assert_eq!(host_round, Some(Round::new(0)));
        assert_eq!(proposed, synced_value(Round::new(1)));
    }

    #[test]
    fn set_certificate_round_keeps_a_value_at_the_certificate_round() {
        let mut proposed = synced_value(Round::new(1));

        let host_round = set_certificate_round(&mut proposed, Round::new(1));

        assert_eq!(host_round, None);
        assert_eq!(proposed, synced_value(Round::new(1)));
    }

    /// The host replies to a value certified at round 1 with the same value at
    /// round 0. Consensus must still decide the value through the sync path.
    #[test]
    fn synced_value_with_a_different_host_round_reaches_the_sync_decision() {
        let validators: Vec<_> = make_validators([25, 25, 25, 25])
            .into_iter()
            .map(|(v, _)| v)
            .collect();
        let validator_set = ValidatorSet::new(validators.clone());

        let height = Height::new(1);
        let certificate_round = Round::new(1);
        let value = Value::new(42);

        let mut state = State::new(
            TestContext::new(),
            height,
            validator_set.clone(),
            Params {
                address: validators[0].address,
                threshold_params: Default::default(),
                value_payload: ValuePayload::ProposalOnly,
                enabled: true,
            },
            1000,
            500,
        );
        let metrics = Metrics::new();

        let verified = Cell::new(None);
        let decided = Cell::new(None);

        // Accept the certificate without checking signatures: this test is
        // about how the synced value is routed, not about verification.
        let handle_effect = |effect| -> Result<Resume<TestContext>, ()> {
            Ok(match effect {
                Effect::VerifyExtendedCommitCertificate(_, _, _, _, r) => r.resume_with(Ok(())),
                Effect::CertVerifiedSyncValue(value, proposer, r) => {
                    verified.set(Some((value, proposer)));
                    r.resume_with(())
                }
                Effect::Decide(certificate, _, r) => {
                    decided.set(Some(certificate));
                    r.resume_with(())
                }
                _ => Resume::Continue,
            })
        };

        processed(process!(
            input: Input::StartHeight(height, validator_set, None, VoteExtensionPolicy::Disabled),
            state: &mut state,
            metrics: &metrics,
            with: effect => handle_effect(effect)
        ));

        let certificate = ExtendedCommitCertificate {
            height,
            round: certificate_round,
            value_id: value.id(),
            commit_signatures: Vec::new(),
        };

        processed(process!(
            input: Input::SyncValueResponse(ValueResponse::new(
                PeerId::random(),
                Bytes::from_static(b"value-bytes"),
                certificate,
            )),
            state: &mut state,
            metrics: &metrics,
            with: effect => handle_effect(effect)
        ));

        let (response, proposer) = verified.take().expect("certificate is verified");

        // The host replies with the certified value, but at an earlier round.
        let mut proposed = ProposedValue {
            height,
            round: Round::new(0),
            valid_round: Round::Nil,
            proposer,
            value: value.clone(),
            validity: Validity::Valid,
        };

        set_certificate_round(&mut proposed, response.certificate.round);

        processed(process!(
            input: Input::ProposedValue(proposed, ValueOrigin::Sync),
            state: &mut state,
            metrics: &metrics,
            with: effect => handle_effect(effect)
        ));

        let decided = decided.take().expect("synced value is decided");
        assert_eq!(decided.round, certificate_round);
        assert_eq!(decided.value_id, value.id());
    }

    #[test]
    fn vote_extension_reply_accepts_matching_addresses_in_order() {
        let asked = ["a", "b"];
        assert!(vote_extension_reply_mismatch(&asked, &["a", "b"]).is_none());
    }

    #[test]
    fn vote_extension_reply_rejects_a_short_answer() {
        let asked = ["a", "b"];
        let reason = vote_extension_reply_mismatch(&asked, &["a"]).expect("short reply");
        assert!(reason.contains("1 of 2"), "{reason}");
    }

    #[test]
    fn vote_extension_reply_rejects_a_long_answer() {
        let asked = ["a"];
        let reason = vote_extension_reply_mismatch(&asked, &["a", "b"]).expect("long reply");
        assert!(reason.contains("2 of 1"), "{reason}");
    }

    #[test]
    fn vote_extension_reply_rejects_permuted_addresses() {
        let asked = ["a", "b"];
        let reason = vote_extension_reply_mismatch(&asked, &["b", "a"]).expect("permuted reply");
        assert_eq!(reason, "Host answered for validator b where a was asked");
    }

    /// A consensus state at height 1 whose round-0 bucket is full.
    fn consensus_with_full_round() -> ConsensusState<TestContext> {
        let validators: Vec<_> = make_validators([1, 1, 1])
            .into_iter()
            .map(|(v, _)| v)
            .collect();
        let proposer = validators[1].address;
        let mut consensus = ConsensusState::new(
            TestContext::new(),
            Height::new(1),
            ValidatorSet::new(validators.clone()),
            ConsensusParams {
                address: validators[0].address,
                threshold_params: Default::default(),
                value_payload: ValuePayload::ProposalAndParts,
                enabled: true,
            },
            1000,
            1000,
        );
        for value in 0..MAX_PROPOSALS_PER_ROUND as u64 {
            consensus.full_proposal_keeper.store_value(&ProposedValue {
                height: Height::new(1),
                round: Round::new(0),
                valid_round: Round::Nil,
                proposer,
                value: Value::new(value),
                validity: Validity::Valid,
            });
        }
        consensus
    }

    #[test]
    fn admission_in_phase_hands_over_the_snapshot_once_running() {
        let consensus = consensus_with_full_round();
        let stored = Value::new(0).id();
        let fresh = Value::new(MAX_PROPOSALS_PER_ROUND as u64).id();

        let mut admission = admission_in_phase(Phase::Running, consensus.value_admission());
        assert!(admission.admit(Height::new(1), Round::new(0), &stored));
        assert!(!admission.admit(Height::new(1), Round::new(0), &fresh));
    }

    #[test]
    fn admission_in_phase_admits_every_value_until_running() {
        let consensus = consensus_with_full_round();
        let fresh = Value::new(MAX_PROPOSALS_PER_ROUND as u64).id();

        for phase in [Phase::Unstarted, Phase::Ready, Phase::Recovering] {
            let mut admission = admission_in_phase(phase, consensus.value_admission());
            assert!(
                admission.admit(Height::new(1), Round::new(0), &fresh),
                "{phase:?} should admit"
            );
        }
    }

    const PATIENCE: Duration = Duration::from_secs(5);

    /// A WAL flush or append, or a network publish, in the order the stub actors saw them.
    #[derive(Debug, PartialEq, Eq)]
    enum Observed {
        Flush,
        Append(Box<Input<TestContext>>),
        Publish,
    }

    /// Answers every `Flush`, with `flush_error` if set, and accepts every `Append`.
    struct StubWal {
        observed: mpsc::UnboundedSender<Observed>,
        flush_error: Option<&'static str>,
    }

    #[async_trait]
    impl Actor for StubWal {
        type Msg = WalMsg<TestContext>;
        type State = ();
        type Arguments = ();

        async fn pre_start(&self, _: ActorRef<Self::Msg>, _: ()) -> Result<(), ActorProcessingErr> {
            Ok(())
        }

        async fn handle(
            &self,
            _: ActorRef<Self::Msg>,
            msg: Self::Msg,
            _: &mut (),
        ) -> Result<(), ActorProcessingErr> {
            match msg {
                WalMsg::Flush(reply) => {
                    let _ = self.observed.send(Observed::Flush);
                    let _ = reply.send(match self.flush_error {
                        Some(error) => Err(eyre!(error)),
                        None => Ok(()),
                    });
                }
                WalMsg::Append(_, entry, reply) => {
                    let _ = self.observed.send(Observed::Append(Box::new(entry)));
                    let _ = reply.send(Ok(()));
                }
                WalMsg::StartedHeight(..) | WalMsg::Reset(..) | WalMsg::Dump => {
                    unreachable!("only Flush and Append are expected")
                }
            }
            Ok(())
        }
    }

    /// Answers `StartedRound` with no undecided values, and drops everything else.
    struct StubHost;

    #[async_trait]
    impl Actor for StubHost {
        type Msg = HostMsg<TestContext>;
        type State = ();
        type Arguments = ();

        async fn pre_start(&self, _: ActorRef<Self::Msg>, _: ()) -> Result<(), ActorProcessingErr> {
            Ok(())
        }

        async fn handle(
            &self,
            _: ActorRef<Self::Msg>,
            msg: Self::Msg,
            _: &mut (),
        ) -> Result<(), ActorProcessingErr> {
            if let HostMsg::StartedRound { reply_to, .. } = msg {
                let _ = reply_to.send(Vec::new());
            }
            Ok(())
        }
    }

    /// How [`StubSigner`] answers every vote and proposal.
    #[derive(Clone, Copy, Debug)]
    enum Answer {
        Sign,
        Refuse,
        Fail,
    }

    /// Answers every vote and proposal with its [`Answer`], and counts the requests.
    struct StubSigner {
        answer: Answer,
        requests: Arc<AtomicUsize>,
    }

    impl StubSigner {
        fn answer<T>(&self, signed: impl FnOnce() -> T) -> Result<Option<T>, SigningError> {
            self.requests.fetch_add(1, Ordering::SeqCst);

            match self.answer {
                Answer::Sign => Ok(Some(signed())),
                Answer::Refuse => Ok(None),
                Answer::Fail => Err(SigningError::from_source("signer unreachable")),
            }
        }
    }

    #[async_trait]
    impl Signer<TestContext> for StubSigner {
        async fn sign_vote(
            &self,
            vote: Vote,
        ) -> Result<Option<SignedVote<TestContext>>, SigningError> {
            self.answer(|| SignedVote::new(vote, Signature::test()))
        }

        async fn sign_proposal(
            &self,
            proposal: Proposal,
        ) -> Result<Option<SignedProposal<TestContext>>, SigningError> {
            self.answer(|| SignedProposal::new(proposal, Signature::test()))
        }

        async fn sign_vote_extension(
            &self,
            _: VoteExtensionScope<TestContext>,
            _: Bytes,
        ) -> Result<SignedExtension<TestContext>, SigningError> {
            unreachable!("vote extensions are disabled")
        }

        async fn sign_validator_proof(
            &self,
            _: Vec<u8>,
            _: Vec<u8>,
        ) -> Result<ValidatorProof<TestContext>, SigningError> {
            unreachable!("consensus does not sign validator proofs")
        }
    }

    struct StubNetwork {
        observed: mpsc::UnboundedSender<Observed>,
    }

    #[async_trait]
    impl Actor for StubNetwork {
        type Msg = NetworkMsg<TestContext>;
        type State = ();
        type Arguments = ();

        async fn pre_start(&self, _: ActorRef<Self::Msg>, _: ()) -> Result<(), ActorProcessingErr> {
            Ok(())
        }

        async fn handle(
            &self,
            _: ActorRef<Self::Msg>,
            msg: Self::Msg,
            _: &mut (),
        ) -> Result<(), ActorProcessingErr> {
            match msg {
                NetworkMsg::PublishConsensusMsg(_) | NetworkMsg::PublishLivenessMsg(_) => {
                    let _ = self.observed.send(Observed::Publish);
                }
                _ => unreachable!("only publications are expected"),
            }
            Ok(())
        }
    }

    struct RecordingNode {
        safety_failures: mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl Actor for RecordingNode {
        type Msg = NodeMsg;
        type State = ();
        type Arguments = ();

        async fn pre_start(&self, _: ActorRef<NodeMsg>, _: ()) -> Result<(), ActorProcessingErr> {
            Ok(())
        }

        async fn handle(
            &self,
            _: ActorRef<NodeMsg>,
            msg: NodeMsg,
            _: &mut (),
        ) -> Result<(), ActorProcessingErr> {
            let NodeMsg::SafetyFailure(reason) = msg;
            let _ = self.safety_failures.send(reason);
            Ok(())
        }
    }

    struct Harness {
        consensus: Consensus<TestContext>,
        myself: ActorRef<Msg<TestContext>>,
    }

    struct Observations {
        observed: mpsc::UnboundedReceiver<Observed>,
        safety_failures: mpsc::UnboundedReceiver<String>,
        signer_requests: Arc<AtomicUsize>,
    }

    impl Observations {
        async fn next(&mut self) -> Observed {
            tokio::time::timeout(PATIENCE, self.observed.recv())
                .await
                .expect("stub actors observed nothing")
                .expect("observation channel closed")
        }

        fn nothing_more(&mut self) -> bool {
            self.observed.try_recv() == Err(mpsc::error::TryRecvError::Empty)
        }

        fn signer_requests(&self) -> usize {
            self.signer_requests.load(Ordering::SeqCst)
        }
    }

    /// How a WAL replay ended.
    #[derive(Debug)]
    enum Replayed {
        /// Every entry was applied.
        Completed,
        /// The replay hung on a safety failure, for this reason.
        Hung(String),
    }

    /// Four validators of equal power, and our address among them. We are the second one, which
    /// does not propose at height 1, round 0: a propose timeout there makes us prevote nil.
    fn four_validators() -> (ValidatorSet, Address) {
        let validators: Vec<_> = make_validators([1, 1, 1, 1])
            .into_iter()
            .map(|(v, _)| v)
            .collect();
        let address = validators[1].address;

        (ValidatorSet::new(validators), address)
    }

    fn propose_timeout() -> Input<TestContext> {
        Input::TimeoutElapsed(Timeout::propose(Round::new(0)))
    }

    impl Harness {
        async fn new(flush_error: Option<&'static str>) -> (Self, Observations) {
            Self::build(flush_error, Answer::Sign).await
        }

        /// A harness whose signer answers every vote and proposal with `answer`.
        async fn with_signer(answer: Answer) -> (Self, Observations) {
            Self::build(None, answer).await
        }

        async fn build(flush_error: Option<&'static str>, answer: Answer) -> (Self, Observations) {
            let (observed_tx, observed) = mpsc::unbounded_channel();
            let (safety_tx, safety_failures) = mpsc::unbounded_channel();

            let (wal, _) = Actor::spawn(
                None,
                StubWal {
                    observed: observed_tx.clone(),
                    flush_error,
                },
                (),
            )
            .await
            .expect("spawn StubWal");
            let (network, _) = Actor::spawn(
                None,
                StubNetwork {
                    observed: observed_tx,
                },
                (),
            )
            .await
            .expect("spawn StubNetwork");
            let (node, _) = Actor::spawn(
                None,
                RecordingNode {
                    safety_failures: safety_tx,
                },
                (),
            )
            .await
            .expect("spawn RecordingNode");
            let (host, _) = Actor::spawn(None, StubHost, ())
                .await
                .expect("spawn StubHost");
            let signer_requests = Arc::new(AtomicUsize::new(0));

            let consensus = Consensus {
                ctx: TestContext::new(),
                params: Params {
                    address: Address::new([0; 20]),
                    threshold_params: ThresholdParams::default(),
                    value_payload: ValuePayload::ProposalAndParts,
                    enabled: true,
                },
                consensus_config: ConsensusConfig::default(),
                verifier: Box::new(Ed25519Verifier),
                signer: Some(Box::new(StubSigner {
                    answer,
                    requests: Arc::clone(&signer_requests),
                })),
                network,
                host,
                wal,
                sync: Arc::new(OnceLock::new()),
                metrics: Metrics::new(),
                tx_event: TxEvent::new(),
                value_admission: ValueAdmissionPublisher::new(),
                node,
                span: tracing::Span::none(),
            };

            let harness = Self {
                consensus,
                myself: spawn_ignore_actor().await,
            };
            let observations = Observations {
                observed,
                safety_failures,
                signer_requests,
            };

            (harness, observations)
        }

        /// The actor state of a validator in [`four_validators`] that has started height 1 in
        /// `phase`.
        async fn started_height(&self, phase: Phase) -> ActorState<TestContext> {
            let (validator_set, address) = four_validators();

            let mut state = ActorState {
                timers: Timers::new(Box::new(self.myself.clone())),
                timeouts: LinearTimeouts::default(),
                consensus: Some(ConsensusState::new(
                    TestContext::new(),
                    Height::new(1),
                    validator_set.clone(),
                    ConsensusParams {
                        address,
                        threshold_params: Default::default(),
                        value_payload: ValuePayload::ProposalAndParts,
                        enabled: true,
                    },
                    1000,
                    1000,
                )),
                connected_peers: BTreeSet::new(),
                phase,
                is_validator: true,
                msg_buffer: MessageBuffer::new(MAX_BUFFER_SIZE),
            };

            let start_height = Input::StartHeight(
                Height::new(1),
                validator_set,
                None,
                VoteExtensionPolicy::Disabled,
            );
            self.consensus
                .process_input(&self.myself, &mut state, start_height)
                .await
                .expect("consensus starts height 1");

            state
        }

        /// How many signing errors and refusals were counted for `kind`.
        fn counted(&self, kind: RefusedMessage) -> (u64, u64) {
            let metrics = &self.consensus.metrics;
            let errors = metrics
                .signing_errors
                .get_or_create(&SigningErrorLabel::new(kind));
            let refusals = metrics
                .signing_refusals
                .get_or_create(&SigningRefusalLabel::new(kind));

            (errors.get(), refusals.get())
        }

        /// Replay `entries` at height 1, as after a restart.
        async fn replay(
            &self,
            observations: &mut Observations,
            entries: Vec<Input<TestContext>>,
        ) -> Replayed {
            let mut state = self.started_height(Phase::Recovering).await;
            let entries = entries.into_iter().map(Ok).collect();

            tokio::time::timeout(PATIENCE, async {
                tokio::select! {
                    () = self.consensus.wal_replay(&self.myself, &mut state, Height::new(1), entries) => {
                        Replayed::Completed
                    }
                    reason = observations.safety_failures.recv() => {
                        Replayed::Hung(reason.expect("safety failure channel open"))
                    }
                }
            })
            .await
            .expect("the replay neither completed nor hung")
        }

        async fn handle_effect(
            &self,
            effect: Effect<TestContext>,
        ) -> Result<Resume<TestContext>, ActorProcessingErr> {
            let mut timers = Timers::new(Box::new(self.myself.clone()));
            let state = HandlerState {
                phase: Phase::Running,
                is_validator: true,
                timers: &mut timers,
                timeouts: LinearTimeouts::default(),
                sync_request_id: None,
            };

            self.consensus
                .handle_effect(&self.myself, state, effect)
                .await
        }
    }

    fn polka_certificate() -> LivenessMsg<TestContext> {
        LivenessMsg::PolkaCertificate(PolkaCertificate {
            height: Height::new(1),
            round: Round::new(10),
            value_id: Value::new(42).id(),
            polka_signatures: Vec::new(),
        })
    }

    fn skip_round_certificate() -> LivenessMsg<TestContext> {
        LivenessMsg::SkipRoundCertificate(RoundCertificate {
            height: Height::new(1),
            round: Round::new(10),
            cert_type: RoundCertificateType::Skip,
            round_signatures: Vec::new(),
        })
    }

    #[tokio::test]
    async fn liveness_messages_are_published_after_the_wal_is_flushed() {
        for msg in [polka_certificate(), skip_round_certificate()] {
            let (harness, mut observations) = Harness::new(None).await;

            let resume = harness
                .handle_effect(Effect::PublishLivenessMsg(msg, Default::default()))
                .await
                .expect("effect is handled");
            assert!(matches!(resume, Resume::Continue));

            assert_eq!(observations.next().await, Observed::Flush);
            assert_eq!(observations.next().await, Observed::Publish);
        }
    }

    #[tokio::test]
    async fn consensus_messages_are_published_after_the_wal_is_flushed() {
        let (harness, mut observations) = Harness::new(None).await;
        let vote = Vote::new_prevote(
            Height::new(1),
            Round::new(10),
            NilOrVal::Val(Value::new(42).id()),
            Address::new([0; 20]),
        );
        let msg = SignedConsensusMsg::Vote(SignedVote::new(vote, Signature::test()));

        let resume = harness
            .handle_effect(Effect::PublishConsensusMsg(msg, Default::default()))
            .await
            .expect("effect is handled");
        assert!(matches!(resume, Resume::Continue));

        assert_eq!(observations.next().await, Observed::Flush);
        assert_eq!(observations.next().await, Observed::Publish);
    }

    #[tokio::test]
    async fn liveness_message_is_withheld_when_the_wal_flush_fails() {
        let (harness, mut observations) = Harness::new(Some("disk full")).await;
        let effect = Effect::PublishLivenessMsg(polka_certificate(), Default::default());

        let reason = tokio::time::timeout(PATIENCE, async {
            tokio::select! {
                result = harness.handle_effect(effect) => {
                    panic!("handler returned instead of hanging: {result:?}")
                }
                reason = observations.safety_failures.recv() => reason,
            }
        })
        .await
        .expect("no safety failure was reported")
        .expect("safety failure channel closed");

        assert!(
            reason.contains("PublishLivenessMsg"),
            "reason was: {reason}"
        );
        assert!(reason.contains("disk full"), "reason was: {reason}");

        assert_eq!(observations.observed.try_recv(), Ok(Observed::Flush));
        assert_eq!(
            observations.observed.try_recv(),
            Err(mpsc::error::TryRecvError::Empty),
            "nothing may be published after a failed flush"
        );
    }

    /// A signer error abstains like a refusal, but each is counted apart, by message kind.
    #[tokio::test]
    async fn signing_errors_and_refusals_are_counted_apart_by_message_kind() {
        let (_, address) = four_validators();
        let (height, round) = (Height::new(1), Round::new(0));

        for (answer, counted) in [(Answer::Fail, (1, 0)), (Answer::Refuse, (0, 1))] {
            let (harness, mut observations) = Harness::with_signer(answer).await;

            let prevote = Vote::new_prevote(height, round, NilOrVal::Nil, address);
            let precommit = Vote::new_precommit(height, round, NilOrVal::Nil, address);
            let proposal = Proposal::new(height, round, Value::new(42), Round::Nil, address);

            for effect in [
                Effect::SignVote(prevote, Default::default()),
                Effect::SignVote(precommit, Default::default()),
                Effect::SignProposal(proposal, Default::default()),
            ] {
                let resume = harness
                    .handle_effect(effect)
                    .await
                    .expect("the actor must not fail");
                assert!(
                    matches!(
                        resume,
                        Resume::SignedVote(None) | Resume::SignedProposal(None)
                    ),
                    "{answer:?}: {resume:?}"
                );
            }

            for kind in [
                RefusedMessage::Prevote,
                RefusedMessage::Precommit,
                RefusedMessage::Proposal,
            ] {
                assert_eq!(harness.counted(kind), counted, "{answer:?}, {kind:?}");
            }
            assert!(observations.safety_failures.try_recv().is_err());
        }
    }

    /// A signer that cannot be reached is handled like one that refuses: consensus abstains,
    /// records the abstention, and keeps running.
    #[tokio::test]
    async fn a_live_signer_error_is_recorded_as_an_abstention() {
        let (harness, mut observations) = Harness::with_signer(Answer::Fail).await;
        let mut state = harness.started_height(Phase::Running).await;
        assert_eq!(
            observations.next().await,
            Observed::Flush,
            "flush on StartRound"
        );

        harness
            .consensus
            .process_input(&harness.myself, &mut state, propose_timeout())
            .await
            .expect("a signer error must not fail consensus");

        assert_eq!(observations.signer_requests(), 1);
        assert_eq!(harness.counted(RefusedMessage::Prevote), (1, 0));
        assert_eq!(
            observations.next().await,
            Observed::Append(Box::new(propose_timeout()))
        );
        assert_eq!(
            observations.next().await,
            Observed::Append(Box::new(Input::Abstained(
                RecordKind::Prevote,
                Round::new(0)
            )))
        );
        assert!(observations.nothing_more(), "nothing may be published");
        assert!(observations.safety_failures.try_recv().is_err());
    }

    /// The replay reaches a step the log holds no record of, and the signer cannot be reached.
    /// Consensus abstains, as on the live path, instead of hanging.
    #[tokio::test]
    async fn a_signer_error_during_replay_abstains_instead_of_hanging() {
        let (harness, mut observations) = Harness::with_signer(Answer::Fail).await;

        let replayed = harness
            .replay(&mut observations, vec![propose_timeout()])
            .await;

        assert!(matches!(replayed, Replayed::Completed), "{replayed:?}");
        assert_eq!(
            observations.signer_requests(),
            1,
            "the log holds no record of our prevote, so the signer is asked"
        );
        assert_eq!(harness.counted(RefusedMessage::Prevote), (1, 0));
        assert!(
            observations.nothing_more(),
            "nothing is published, and nothing is appended while recovering"
        );
    }

    #[tokio::test]
    async fn a_recorded_abstention_is_replayed_without_asking_the_signer() {
        let (harness, mut observations) = Harness::with_signer(Answer::Sign).await;
        let abstained = Input::Abstained(RecordKind::Prevote, Round::new(0));

        let replayed = harness
            .replay(&mut observations, vec![propose_timeout(), abstained])
            .await;

        assert!(matches!(replayed, Replayed::Completed), "{replayed:?}");
        assert_eq!(
            observations.signer_requests(),
            0,
            "the signer would sign now, but the log says we abstained"
        );
        assert_eq!(
            harness.counted(RefusedMessage::Prevote),
            (0, 0),
            "a replayed abstention is not counted again"
        );
        assert!(observations.nothing_more(), "nothing may be published");
    }

    #[tokio::test]
    async fn a_signer_that_answers_during_replay_signs_the_missing_vote() {
        let (harness, mut observations) = Harness::with_signer(Answer::Sign).await;

        let replayed = harness
            .replay(&mut observations, vec![propose_timeout()])
            .await;

        assert!(matches!(replayed, Replayed::Completed), "{replayed:?}");
        assert_eq!(observations.signer_requests(), 1);
        assert_eq!(observations.next().await, Observed::Publish);
    }

    /// Only a signer error is survivable: any other error from a replayed entry still hangs.
    #[tokio::test]
    async fn a_diverging_record_still_hangs_the_replay() {
        let (harness, mut observations) = Harness::with_signer(Answer::Sign).await;
        let (_, address) = four_validators();
        let recorded = Vote::new_prevote(
            Height::new(1),
            Round::new(0),
            NilOrVal::Val(Value::new(42).id()),
            address,
        );
        let recorded = Input::Vote(SignedVote::new(recorded, Signature::test()));

        let replayed = harness
            .replay(&mut observations, vec![propose_timeout(), recorded])
            .await;

        let Replayed::Hung(reason) = replayed else {
            panic!("a diverging record must hang the replay, got {replayed:?}");
        };
        assert!(
            reason.contains("WAL replay entry cannot be applied"),
            "reason was: {reason}"
        );
        assert_eq!(observations.signer_requests(), 0);
    }
}
