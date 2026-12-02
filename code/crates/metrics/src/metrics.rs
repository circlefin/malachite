use std::fmt::Write;
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use malachitebft_core_state_machine::state::Step;
use prometheus_client::encoding::{EncodeLabelSet, EncodeLabelValue};
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::{exponential_buckets, linear_buckets, Histogram};

#[derive(Clone, Debug)]
pub struct Metrics(Arc<Inner>);

impl Deref for Metrics {
    type Target = Inner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Label set for the `time_per_step` metric.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct TimePerStep {
    step: AsLabelValue<Step>,
}

impl TimePerStep {
    pub fn new(step: Step) -> Self {
        Self {
            step: AsLabelValue(step),
        }
    }
}

/// Label set for the `dropped_buffered_messages` metric.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct DropReasonLabel {
    reason: DropReason,
}

impl DropReasonLabel {
    pub fn new(reason: DropReason) -> Self {
        Self { reason }
    }
}

/// Why a message was dropped from the buffer.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum DropReason {
    /// The buffer was already at capacity.
    BufferFull,
}

/// Encoded by hand rather than derived: the derive emits the variant name
/// verbatim, which would render label values in CamelCase.
impl EncodeLabelValue for DropReason {
    fn encode(
        &self,
        encoder: &mut prometheus_client::encoding::LabelValueEncoder,
    ) -> Result<(), std::fmt::Error> {
        encoder.write_str(match self {
            DropReason::BufferFull => "buffer_full",
        })
    }
}

/// Label set for the `signing_refusals` metric.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct SigningRefusalLabel {
    kind: RefusedMessage,
}

impl SigningRefusalLabel {
    pub fn new(kind: RefusedMessage) -> Self {
        Self { kind }
    }
}

/// Label set for the `signing_errors` metric.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct SigningErrorLabel {
    kind: RefusedMessage,
}

impl SigningErrorLabel {
    pub fn new(kind: RefusedMessage) -> Self {
        Self { kind }
    }
}

/// The kind of message the signer refused, or failed, to sign.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum RefusedMessage {
    Prevote,
    Precommit,
    Proposal,
}

/// Encoded by hand rather than derived, for the same reason as [`DropReason`].
impl EncodeLabelValue for RefusedMessage {
    fn encode(
        &self,
        encoder: &mut prometheus_client::encoding::LabelValueEncoder,
    ) -> Result<(), std::fmt::Error> {
        encoder.write_str(match self {
            RefusedMessage::Prevote => "prevote",
            RefusedMessage::Precommit => "precommit",
            RefusedMessage::Proposal => "proposal",
        })
    }
}

/// This wrapper allows us to derive `AsLabelValue` for `Step` without
/// running into Rust orphan rules, cf. <https://rust-lang.github.io/chalk/book/clauses/coherence.html>
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct AsLabelValue<T>(T);

impl EncodeLabelValue for AsLabelValue<Step> {
    fn encode(
        &self,
        encoder: &mut prometheus_client::encoding::LabelValueEncoder,
    ) -> Result<(), std::fmt::Error> {
        encoder.write_fmt(format_args!("{:?}", self.0))
    }
}

#[derive(Clone, Debug)]
pub struct Inner {
    /// Consensus time, in seconds
    pub consensus_time: Histogram,

    /// Time taken to finalize a block, in seconds
    pub time_per_block: Histogram,

    /// Time taken for a step within a round, in secodns
    pub time_per_step: Family<TimePerStep, Histogram>,

    /// The consensus round in which the node was when it finalized a block
    pub consensus_round: Histogram,

    /// The round of the proposal that was decided on
    pub proposal_round: Histogram,

    /// Number of times consensus rebroadcasted Prevote or Precommit votes due to no round progress
    pub rebroadcast_timeouts: Counter,

    /// Number of connected peers, ie. for each consensus node, how many peers is it connected to)
    pub connected_peers: Gauge,

    /// Current height
    pub height: Gauge,

    /// Current round
    pub round: Gauge,

    /// Time taken to sign a message
    pub signature_signing_time: Histogram,

    /// Time taken to verify a signature
    pub signature_verification_time: Histogram,

    /// Number of messages the signer refused to sign, by message kind
    pub signing_refusals: Family<SigningRefusalLabel, Counter>,

    /// Number of messages the signer failed to sign, by message kind
    pub signing_errors: Family<SigningErrorLabel, Counter>,

    /// Number of heights in the consensus input queue
    pub queue_heights: Gauge,

    /// Number of inputs in the consensus input queue across all heights
    pub queue_size: Gauge,

    /// Number of equivocating votes
    pub equivocation_votes: Counter,

    /// Number of equivocating proposals
    pub equivocation_proposals: Counter,

    /// Number of additional precommits received during finalization period
    pub additional_precommits: Counter,

    /// Node-level safety failure indicator.
    /// 1 when the node has entered the safety-hang state (e.g. WAL failure or WAL worker thread panic), 0 otherwise.
    pub node_safety_failure: Gauge,

    /// Number of votes dropped because their round exceeded the future-round lookahead
    pub dropped_future_round_votes: Counter,

    /// Number of proposals dropped because their round exceeded the future-round lookahead
    pub dropped_future_round_proposals: Counter,

    /// Number of proposals dropped because the per-(height, round) cap was reached
    pub dropped_capped_proposals: Counter,

    /// Number of proposed values dropped because the per-(height, round) cap was reached
    pub dropped_capped_proposed_values: Counter,

    /// Number of messages that were discarded instead of being delivered to
    /// consensus because the buffer was full when they arrived
    pub dropped_buffered_messages: Family<DropReasonLabel, Counter>,

    /// Internal state for measuring time taken for consensus
    instant_consensus_started: Arc<AtomicInstant>,

    /// Internal state for measuring time taken to finalize a block
    instant_block_started: Arc<AtomicInstant>,

    /// Internal state for measuring time taken for a step within a round
    instant_step_started: Arc<Mutex<(Step, Instant)>>,
}

impl Metrics {
    pub fn new() -> Self {
        Self(Arc::new(Inner {
            // 50ms to ~14.6s (exp, factor 1.5): dense resolution in the 100-500ms
            // hot range while still capturing multi-round / abnormal block times.
            consensus_time: Histogram::new(exponential_buckets(0.05, 1.5, 15)),
            time_per_block: Histogram::new(exponential_buckets(0.05, 1.5, 15)),
            time_per_step: Family::new_with_constructor(|| {
                Histogram::new(exponential_buckets(0.05, 1.5, 15))
            }),
            consensus_round: Histogram::new(linear_buckets(0.0, 1.0, 20)),
            proposal_round: Histogram::new(linear_buckets(0.0, 1.0, 20)),
            rebroadcast_timeouts: Counter::default(),
            connected_peers: Gauge::default(),
            height: Gauge::default(),
            round: Gauge::default(),
            // 0.1ms to ~819ms (exp, factor 2.0): captures sub-millisecond
            // verification times and signing outliers up to the rebroadcast timeout.
            signature_signing_time: Histogram::new(exponential_buckets(0.0001, 2.0, 14)),
            signature_verification_time: Histogram::new(exponential_buckets(0.0001, 2.0, 14)),
            signing_refusals: Family::default(),
            signing_errors: Family::default(),
            queue_heights: Gauge::default(),
            queue_size: Gauge::default(),
            equivocation_votes: Counter::default(),
            equivocation_proposals: Counter::default(),
            additional_precommits: Counter::default(),
            node_safety_failure: Gauge::default(),
            dropped_future_round_votes: Counter::default(),
            dropped_future_round_proposals: Counter::default(),
            dropped_capped_proposals: Counter::default(),
            dropped_capped_proposed_values: Counter::default(),
            dropped_buffered_messages: Family::default(),
            instant_consensus_started: Arc::new(AtomicInstant::empty()),
            instant_block_started: Arc::new(AtomicInstant::empty()),
            instant_step_started: Arc::new(Mutex::new((Step::Unstarted, Instant::now()))),
        }))
    }

    pub fn register(registry: &SharedRegistry) -> Self {
        let metrics = Self::new();

        registry.with_prefix("malachitebft_core_consensus", |registry| {
            registry.register(
                "consensus_time",
                "Consensus time, in seconds",
                metrics.consensus_time.clone(),
            );

            registry.register(
                "time_per_block",
                "Time taken to finalize a block, in seconds",
                metrics.time_per_block.clone(),
            );

            registry.register(
                "time_per_step",
                "Time taken for a step in a round, in seconds",
                metrics.time_per_step.clone(),
            );

            registry.register(
                "consensus_round",
                "The consensus round in which the node was when it finalized a block",
                metrics.consensus_round.clone(),
            );

            registry.register(
                "proposal_round",
                "The round of the proposal that was decided on",
                metrics.proposal_round.clone(),
            );

            registry.register(
                "rebroadcast_timeouts",
                "Number of times consensus rebroadcasted its vote due to no round progress",
                metrics.rebroadcast_timeouts.clone(),
            );

            registry.register(
                "connected_peers",
                "Number of connected peers, ie. for each consensus node, how many peers is it connected to",
                metrics.connected_peers.clone(),
            );

            registry.register(
                "height",
                "Current height",
                metrics.height.clone(),
            );

            registry.register(
                "round",
                "Current round",
                metrics.round.clone(),
            );

            registry.register(
                "signature_signing_time",
                "Time taken to sign a message, in seconds",
                metrics.signature_signing_time.clone(),
            );

            registry.register(
                "signature_verification_time",
                "Time taken to verify a signature, in seconds",
                metrics.signature_verification_time.clone(),
            );

            registry.register(
                "signing_refusals",
                "Number of messages the signer refused to sign, by message kind: prevote, precommit or proposal. Consensus abstains, and asks again for a vote at every rebroadcast timeout of the round, each counted here",
                metrics.signing_refusals.clone(),
            );

            registry.register(
                "signing_errors",
                "Number of messages the signer failed to sign because it returned an error, by message kind: prevote, precommit or proposal. Consensus abstains, and asks again for a vote at every rebroadcast timeout of the round, each counted here",
                metrics.signing_errors.clone(),
            );

            registry.register(
                "queue_heights",
                "Number of heights in the consensus input queue",
                metrics.queue_heights.clone(),
            );

            registry.register(
                "queue_size",
                "Number of inputs in the consensus input queue across all heights",
                metrics.queue_size.clone(),
            );

            registry.register(
                "equivocation_votes",
                "Number of equivocating votes",
                metrics.equivocation_votes.clone(),
            );

            registry.register(
                "equivocation_proposals",
                "Number of equivocating proposals",
                metrics.equivocation_proposals.clone(),
            );

            registry.register(
                "additional_precommits",
                "Number of additional precommits received during finalization period",
                metrics.additional_precommits.clone(),
            );

            registry.register(
                "dropped_future_round_votes",
                "Number of votes dropped because their round exceeded the future-round lookahead",
                metrics.dropped_future_round_votes.clone(),
            );

            registry.register(
                "dropped_future_round_proposals",
                "Number of proposals dropped because their round exceeded the future-round lookahead",
                metrics.dropped_future_round_proposals.clone(),
            );

            registry.register(
                "dropped_capped_proposals",
                "Number of proposals dropped because the per-(height, round) cap was reached",
                metrics.dropped_capped_proposals.clone(),
            );

            registry.register(
                "dropped_capped_proposed_values",
                "Number of proposed values dropped because the per-(height, round) cap was reached",
                metrics.dropped_capped_proposed_values.clone(),
            );

            registry.register(
                "dropped_buffered_messages",
                "Number of messages that were discarded instead of being delivered to consensus, by drop reason: the buffer was full when the message arrived",
                metrics.dropped_buffered_messages.clone(),
            );

            registry.register(
                "node_safety_failure",
                "1 when the node has entered the safety-hang state (e.g. WAL failure or WAL worker thread panic), 0 otherwise. Stays at 1 until the operator restarts the process.",
                metrics.node_safety_failure.clone(),
            );
        });

        metrics
    }

    pub fn consensus_start(&self) {
        self.instant_consensus_started.set_now();
    }

    pub fn consensus_end(&self) {
        if !self.instant_consensus_started.is_empty() {
            let elapsed = self.instant_consensus_started.elapsed().as_secs_f64();
            self.consensus_time.observe(elapsed);

            self.instant_consensus_started.set_millis(0);
        }
    }

    pub fn block_start(&self) {
        self.instant_block_started.set_now();
    }

    pub fn block_end(&self) {
        if !self.instant_block_started.is_empty() {
            let elapsed = self.instant_block_started.elapsed().as_secs_f64();
            self.time_per_block.observe(elapsed);

            self.instant_block_started.set_millis(0);
        }
    }

    pub fn step_start(&self, step: Step) {
        let mut guard = self.instant_step_started.lock().expect("poisoned mutex");
        *guard = (step, Instant::now());
    }

    /// Mark the node as having entered the safety-hang state.
    ///
    /// Idempotent — repeated calls are a no-op. The gauge stays at 1
    /// until the process is restarted.
    pub fn set_safety_failure(&self) {
        self.node_safety_failure.set(1);
    }

    pub fn step_end(&self, step: Step) {
        let mut guard = self.instant_step_started.lock().expect("poisoned mutex");

        let (current_step, started) = *guard;
        debug_assert_eq!(current_step, step, "step_end called for wrong step");

        // If the step was never started, ignore
        if current_step == Step::Unstarted {
            return;
        }

        self.time_per_step
            .get_or_create(&TimePerStep::new(step))
            .observe(started.elapsed().as_secs_f64());

        *guard = (Step::Unstarted, Instant::now());
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

use crate::SharedRegistry;

#[derive(Default, Debug)]
struct AtomicInstant(AtomicU64);

#[allow(dead_code)]
impl AtomicInstant {
    pub fn now() -> Self {
        Self(AtomicU64::new(Self::now_millis()))
    }

    pub fn empty() -> Self {
        Self(AtomicU64::new(0))
    }

    pub const fn from_millis(millis: u64) -> Self {
        Self(AtomicU64::new(millis))
    }

    pub fn elapsed(&self) -> Duration {
        Duration::from_millis(Self::now_millis().saturating_sub(self.as_millis()))
    }

    pub fn as_millis(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }

    pub fn set_now(&self) {
        self.set_millis(Self::now_millis());
    }

    pub fn set_millis(&self, millis: u64) {
        self.0.store(millis, Ordering::SeqCst);
    }

    pub fn is_empty(&self) -> bool {
        self.as_millis() == 0
    }

    fn now_millis() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }
}

#[cfg(test)]
mod tests {
    use prometheus_client::encoding::text::encode;
    use prometheus_client::registry::Registry;

    use super::*;

    #[test]
    fn signing_refusals_are_labelled_by_message_kind() {
        let metrics = Metrics::new();
        let mut registry = Registry::default();
        registry.register("signing_refusals", "", metrics.signing_refusals.clone());

        for (kind, label) in [
            (RefusedMessage::Prevote, "prevote"),
            (RefusedMessage::Precommit, "precommit"),
            (RefusedMessage::Proposal, "proposal"),
        ] {
            metrics
                .signing_refusals
                .get_or_create(&SigningRefusalLabel::new(kind))
                .inc();

            let mut out = String::new();
            encode(&mut out, &registry).unwrap();

            let expected = format!("signing_refusals_total{{kind=\"{label}\"}} 1");
            assert!(out.contains(&expected), "missing `{expected}` in:\n{out}");
        }
    }

    #[test]
    fn signing_errors_are_labelled_by_message_kind() {
        let metrics = Metrics::new();
        let mut registry = Registry::default();
        registry.register("signing_errors", "", metrics.signing_errors.clone());

        for (kind, label) in [
            (RefusedMessage::Prevote, "prevote"),
            (RefusedMessage::Precommit, "precommit"),
            (RefusedMessage::Proposal, "proposal"),
        ] {
            metrics
                .signing_errors
                .get_or_create(&SigningErrorLabel::new(kind))
                .inc();

            let mut out = String::new();
            encode(&mut out, &registry).unwrap();

            let expected = format!("signing_errors_total{{kind=\"{label}\"}} 1");
            assert!(out.contains(&expected), "missing `{expected}` in:\n{out}");
        }
    }
}
