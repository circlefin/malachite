use std::marker::PhantomData;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use ractor::{Actor, ActorProcessingErr, ActorRef};
use rstest::rstest;
use tokio::time::timeout;

use arc_malachitebft_test::utils::validators::make_validators;
use arc_malachitebft_test::{
    Address, Ed25519Verifier, Height, LinearTimeouts, TestContext, ValidatorSet,
};

use malachitebft_config::ConsensusConfig;
use malachitebft_core_types::{HeightParams, ThresholdParams, ValuePayload};
use malachitebft_engine::consensus::{Consensus, ConsensusMsg, ConsensusParams};
use malachitebft_engine::host::HostMsg;
use malachitebft_engine::network::NetworkMsg;
use malachitebft_engine::node::NodeMsg;
use malachitebft_engine::sync::SyncRef;
use malachitebft_engine::util::events::{Event, TxEvent};
use malachitebft_engine::util::value_admission::ValueAdmissionPublisher;
use malachitebft_engine::wal::Msg as WalMsg;
use malachitebft_metrics::{Metrics, SharedRegistry};

pub(crate) struct IgnoreActor<Msg> {
    _marker: PhantomData<fn(Msg)>,
}

#[async_trait]
impl<Msg> Actor for IgnoreActor<Msg>
where
    Msg: ractor::Message,
{
    type Msg = Msg;
    type State = ();
    type Arguments = ();

    async fn pre_start(&self, _myself: ActorRef<Msg>, _args: ()) -> Result<(), ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Msg>,
        _msg: Msg,
        _state: &mut (),
    ) -> Result<(), ActorProcessingErr> {
        Ok(())
    }
}

/// WAL stub that answers the RPC-style WAL commands a height start issues.
///
/// `IgnoreActor` would leave `ractor::call!(WalMsg::Reset)` hanging forever.
pub(crate) struct WalStub;

#[async_trait]
impl Actor for WalStub {
    type Msg = WalMsg<TestContext>;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        _args: (),
    ) -> Result<(), ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        _state: &mut (),
    ) -> Result<(), ActorProcessingErr> {
        match msg {
            WalMsg::Reset(_, reply_to) => {
                let _ = reply_to.send(Ok(()));
            }
            WalMsg::StartedHeight(_, reply_to) => {
                let _ = reply_to.send(Ok(Vec::new()));
            }
            WalMsg::Append(_, _, reply_to) => {
                let _ = reply_to.send(Ok(()));
            }
            WalMsg::Flush(reply_to) => {
                let _ = reply_to.send(Ok(()));
            }
            WalMsg::Dump => {}
        }

        Ok(())
    }
}

/// Host stub that answers the blocking `StartedRound` call during height start.
pub(crate) struct HostStub;

#[async_trait]
impl Actor for HostStub {
    type Msg = HostMsg<TestContext>;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        _args: (),
    ) -> Result<(), ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        msg: Self::Msg,
        _state: &mut (),
    ) -> Result<(), ActorProcessingErr> {
        if let HostMsg::StartedRound { reply_to, .. } = msg {
            let _ = reply_to.send(Vec::new());
        }

        Ok(())
    }
}

pub(crate) async fn spawn_ignore_actor<Msg>() -> ActorRef<Msg>
where
    Msg: ractor::Message,
{
    let (actor, _) = Actor::spawn(
        None,
        IgnoreActor {
            _marker: PhantomData,
        },
        (),
    )
    .await
    .expect("spawn ignore actor");

    actor
}

pub(crate) fn metrics_in_isolated_registry() -> Metrics {
    let registry = SharedRegistry::new(Default::default(), None);
    Metrics::register(&registry)
}

#[tokio::test]
async fn consensus_actor_terminates_on_start_height_error() {
    let ctx = TestContext::default();
    let network = spawn_ignore_actor::<NetworkMsg<TestContext>>().await;
    let host = spawn_ignore_actor::<HostMsg<TestContext>>().await;
    let wal = spawn_ignore_actor::<WalMsg<TestContext>>().await;
    let node = spawn_ignore_actor::<NodeMsg>().await;

    let consensus = Consensus::spawn(
        ctx,
        ConsensusParams {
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
        ValueAdmissionPublisher::new(),
        node.clone(),
        tracing::Span::current(),
    )
    .await
    .expect("spawn consensus");

    let empty_validator_set = ValidatorSet {
        validators: Arc::new(Vec::new()),
    };
    let params =
        HeightParams::<TestContext>::new(empty_validator_set, LinearTimeouts::default(), None);

    consensus
        .cast(ConsensusMsg::StartHeight(Height::new(1), params))
        .expect("cast StartHeight");

    consensus
        .wait(Some(Duration::from_secs(2)))
        .await
        .expect("consensus actor should terminate on StartHeight error");

    network.stop(None);
    host.stop(None);
    wal.stop(None);
    node.stop(None);
}

#[rstest]
#[case::same_height(Height::new(2))]
#[case::lower_height(Height::new(1))]
#[case::skipped_height(Height::new(4))]
#[tokio::test]
async fn consensus_actor_terminates_on_start_height_other_than_next(#[case] next_height: Height) {
    let ctx = TestContext::default();
    let network = spawn_ignore_actor::<NetworkMsg<TestContext>>().await;
    let (host, _) = Actor::spawn(None, HostStub, ()).await.expect("spawn host");
    let (wal, _) = Actor::spawn(None, WalStub, ()).await.expect("spawn wal");
    let node = spawn_ignore_actor::<NodeMsg>().await;

    let tx_event = TxEvent::new();
    let mut events = tx_event.subscribe();

    let consensus = Consensus::spawn(
        ctx,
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
        tx_event,
        ValueAdmissionPublisher::new(),
        node.clone(),
        tracing::Span::current(),
    )
    .await
    .expect("spawn consensus");

    let [(validator, _)] = make_validators([1]);
    let params = HeightParams::<TestContext>::new(
        ValidatorSet::new([validator]),
        LinearTimeouts::default(),
        None,
    );
    let current_height = Height::new(2);

    consensus
        .cast(ConsensusMsg::StartHeight(current_height, params.clone()))
        .expect("cast StartHeight");

    timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await.expect("event channel open") {
                Event::StartedHeight(h) if h == current_height => break,
                _ => continue,
            }
        }
    })
    .await
    .expect("consensus should start the first height");

    consensus
        .cast(ConsensusMsg::StartHeight(next_height, params))
        .expect("cast StartHeight");

    consensus
        .wait(Some(Duration::from_secs(2)))
        .await
        .expect("consensus actor should terminate on a height other than the next one");

    network.stop(None);
    host.stop(None);
    wal.stop(None);
    node.stop(None);
}
