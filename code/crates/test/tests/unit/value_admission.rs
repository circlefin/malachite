use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ractor::{Actor, ActorRef};
use tokio::time::{sleep, timeout};

use arc_malachitebft_test::utils::validators::make_validators;
use arc_malachitebft_test::{
    Address, Ed25519Verifier, Height, LinearTimeouts, PrivateKey, TestContext, Validator,
    ValidatorSet, Value, Vote,
};

use malachitebft_config::ConsensusConfig;
use malachitebft_core_consensus::full_proposal::MAX_PROPOSALS_PER_ROUND;
use malachitebft_core_consensus::ValueAdmission;
use malachitebft_core_types::{
    HeightParams, NilOrVal, Round, SignedVote, ThresholdParams, Validity, ValueOrigin, ValuePayload,
};
use malachitebft_engine::consensus::{Consensus, ConsensusMsg, ConsensusParams};
use malachitebft_engine::host::{HostMsg, ProposedValue};
use malachitebft_engine::network::{NetworkEvent, NetworkMsg};
use malachitebft_engine::node::NodeMsg;
use malachitebft_engine::sync::SyncRef;
use malachitebft_engine::util::events::TxEvent;
use malachitebft_engine::util::value_admission::{ValueAdmissionPublisher, ValueAdmissionReader};
use malachitebft_engine::wal::Msg as WalMsg;
use malachitebft_peer::PeerId;

use crate::consensus_liveness::{
    metrics_in_isolated_registry, spawn_ignore_actor, HostStub, WalStub,
};

/// A consensus actor with stub host, network and WAL actors, and the reader of the snapshot it
/// publishes.
struct Harness {
    consensus: ActorRef<ConsensusMsg<TestContext>>,
    published: ValueAdmissionReader<TestContext>,
    network: ActorRef<NetworkMsg<TestContext>>,
    host: ActorRef<HostMsg<TestContext>>,
    wal: ActorRef<WalMsg<TestContext>>,
    node: ActorRef<NodeMsg>,
}

impl Harness {
    async fn spawn() -> Self {
        let network = spawn_ignore_actor::<NetworkMsg<TestContext>>().await;
        let (host, _) = Actor::spawn(None, HostStub, ()).await.expect("spawn host");
        let (wal, _) = Actor::spawn(None, WalStub, ()).await.expect("spawn wal");
        let node = spawn_ignore_actor::<NodeMsg>().await;

        let publisher = ValueAdmissionPublisher::new();
        let published = publisher.reader();

        let consensus = Consensus::spawn(
            TestContext::default(),
            ConsensusParams {
                // Not a member of the validator set below, so StartHeight does not
                // require a signer and does not attempt to propose.
                address: Address::new([0; 20]),
                threshold_params: ThresholdParams::default(),
                value_payload: ValuePayload::ProposalAndParts,
                enabled: true,
            },
            ConsensusConfig::default(),
            Box::new(Ed25519Verifier),
            None,
            network.clone(),
            host.clone(),
            wal.clone(),
            Arc::new(OnceLock::<SyncRef<TestContext>>::new()),
            metrics_in_isolated_registry(),
            TxEvent::new(),
            publisher,
            node.clone(),
            tracing::Span::current(),
        )
        .await
        .expect("spawn consensus");

        Self {
            consensus,
            published,
            network,
            host,
            wal,
            node,
        }
    }

    fn start_height(&self, height: Height, validators: &[Validator]) {
        let params = HeightParams::<TestContext>::new(
            ValidatorSet::new(validators.to_vec()),
            LinearTimeouts::default(),
            None,
        );
        self.consensus
            .cast(ConsensusMsg::StartHeight(height, params))
            .expect("cast StartHeight");
    }

    /// Hand consensus the values `0..MAX_PROPOSALS_PER_ROUND` for `(height, round)`, filling the
    /// round.
    fn fill_round(&self, height: Height, round: Round, proposer: Address) {
        for value in 0..MAX_PROPOSALS_PER_ROUND as u64 {
            self.consensus
                .cast(ConsensusMsg::ReceivedProposedValue(
                    ProposedValue {
                        height,
                        round,
                        valid_round: Round::Nil,
                        proposer,
                        value: Value::new(value),
                        validity: Validity::Valid,
                    },
                    ValueOrigin::Consensus,
                ))
                .expect("cast ReceivedProposedValue");
        }
    }

    /// Wait until the published snapshot satisfies `check`, or fail after a timeout.
    async fn wait_for_published(
        &self,
        what: &str,
        mut check: impl FnMut(ValueAdmission<TestContext>) -> bool,
    ) {
        let poll = async {
            while !check(self.published.snapshot()) {
                sleep(Duration::from_millis(10)).await;
            }
        };

        timeout(Duration::from_secs(2), poll)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for the published snapshot: {what}"));
    }

    fn stop(self) {
        self.consensus.stop(None);
        self.network.stop(None);
        self.host.stop(None);
        self.wal.stop(None);
        self.node.stop(None);
    }
}

fn signed_prevote(
    height: Height,
    round: Round,
    value: &Value,
    (validator, key): &(Validator, PrivateKey),
) -> SignedVote<TestContext> {
    let vote = Vote::new_prevote(height, round, NilOrVal::Val(value.id()), validator.address);
    let signature = key.sign(&vote.to_sign_bytes());
    SignedVote::new(vote, signature)
}

/// The consensus actor keeps the published snapshot current: it follows the height consensus
/// starts and the values consensus stores, which is what an application relies on when it reads
/// the snapshot outside `StartedRound`.
#[tokio::test]
async fn published_value_admission_follows_the_height_and_the_values_consensus_holds() {
    let harness = Harness::spawn().await;
    let validators: Vec<_> = make_validators([1, 1, 1])
        .into_iter()
        .map(|(validator, _)| validator)
        .collect();

    let height = Height::new(1);
    let round = Round::new(0);
    let fresh = Value::new(MAX_PROPOSALS_PER_ROUND as u64).id();

    harness.start_height(height, &validators);
    harness
        .wait_for_published("height 1", |admission| admission.height() == Some(height))
        .await;

    harness.fill_round(height, round, validators[1].address);
    harness
        .wait_for_published("a full round 0", |mut admission| {
            !admission.admit(height, round, &fresh)
        })
        .await;
    assert!(harness
        .published
        .snapshot()
        .admit(height, round, &Value::new(0).id()));

    let next = height.increment();
    harness.start_height(next, &validators);
    harness
        .wait_for_published("height 2", |admission| admission.height() == Some(next))
        .await;
    assert!(harness.published.snapshot().admit(next, round, &fresh));

    harness.stop();
}

/// Prevotes that form a polka change the published snapshot too: a value with a polka is admitted
/// beyond a full round, as consensus would keep it. Missing the polka would make the application
/// drop a value the network converged on.
#[tokio::test]
async fn published_value_admission_admits_a_value_with_a_polka_beyond_a_full_round() {
    let harness = Harness::spawn().await;
    let signers = make_validators([1, 1, 1]);
    let validators: Vec<_> = signers
        .iter()
        .map(|(validator, _)| validator.clone())
        .collect();

    let height = Height::new(1);
    let round = Round::new(0);
    let polka_value = Value::new(MAX_PROPOSALS_PER_ROUND as u64);
    let other = Value::new(MAX_PROPOSALS_PER_ROUND as u64 + 1).id();

    harness.start_height(height, &validators);
    harness.fill_round(height, round, validators[1].address);
    harness
        .wait_for_published("a full round 0", |mut admission| {
            admission.height() == Some(height) && !admission.admit(height, round, &polka_value.id())
        })
        .await;

    for signer in &signers {
        harness
            .consensus
            .cast(ConsensusMsg::NetworkEvent(NetworkEvent::Vote(
                PeerId::random(),
                signed_prevote(height, round, &polka_value, signer),
            )))
            .expect("cast prevote");
    }
    harness
        .wait_for_published("a polka for the value beyond the cap", |mut admission| {
            admission.admit(height, round, &polka_value.id())
        })
        .await;

    // The exemption covers the value with the polka only.
    assert!(!harness.published.snapshot().admit(height, round, &other));

    harness.stop();
}
