use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::time::timeout;

use malachitebft_core_consensus::SignedConsensusMsg;
use malachitebft_core_types::Round;
use malachitebft_engine::util::events::{Event, RxEvent};
use malachitebft_test_framework::{NodeHandle, NodeRunner, TestNode};

use arc_malachitebft_test::middleware::Middleware;
use arc_malachitebft_test::{Address, Height, TestContext};

use crate::{TestParams, TestRunner};

/// The validator whose signer goes down.
const VICTIM: usize = 4;

/// The first height at which the signer of [`VICTIM`] fails.
const OUTAGE_HEIGHT: u64 = 3;

const PATIENCE: Duration = Duration::from_secs(30);

/// A signer that is not reachable for the votes and proposals from [`OUTAGE_HEIGHT`] on, until
/// the outage ends.
#[derive(Clone, Debug, Default)]
struct SignerOutage {
    ended: Arc<AtomicBool>,
    failures: Arc<AtomicUsize>,
}

impl SignerOutage {
    fn end(&self) {
        self.ended.store(true, Ordering::SeqCst);
    }

    fn failures(&self) -> usize {
        self.failures.load(Ordering::SeqCst)
    }
}

impl Middleware for SignerOutage {
    fn fail_signing(&self, height: Height, _round: Round) -> bool {
        let fail = height.as_u64() >= OUTAGE_HEIGHT && !self.ended.load(Ordering::SeqCst);

        if fail {
            self.failures.fetch_add(1, Ordering::SeqCst);
        }

        fail
    }
}

/// Four validators of equal power. The signers of `victims` share one outage.
fn validators(outage: &SignerOutage, victims: &[usize]) -> Vec<TestNode<TestContext>> {
    (1..=4)
        .map(|i| {
            let mut node = TestNode::new(i);
            node.with_voting_power(10);
            if victims.contains(&i) {
                node.with_middleware(outage.clone());
            }
            node
        })
        .collect()
}

fn params() -> TestParams {
    TestParams {
        enable_value_sync: true,
        ..TestParams::default()
    }
}

/// Follow a node until it starts height `target`. Return the votes and proposals it published on
/// the way for the heights of the outage.
async fn follow_to(
    rx: &mut RxEvent<TestContext>,
    target: u64,
) -> Vec<SignedConsensusMsg<TestContext>> {
    let mut published = Vec::new();

    timeout(PATIENCE, async {
        loop {
            match rx.recv().await.expect("event stream") {
                Event::StartedHeight(height) if height.as_u64() >= target => return,
                Event::Published(msg) if msg.height().as_u64() >= OUTAGE_HEIGHT => {
                    published.push(msg)
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the node does not reach height {target}"));

    published
}

async fn wait_for_own_vote(rx: &mut RxEvent<TestContext>) {
    timeout(PATIENCE, async {
        loop {
            if let Event::Published(SignedConsensusMsg::Vote(_)) =
                rx.recv().await.expect("event stream")
            {
                return;
            }
        }
    })
    .await
    .expect("the node votes again once its signer is back");
}

async fn assert_running(victim: &crate::Handle) {
    assert_eq!(
        *victim.engine.safety_hang.borrow(),
        None,
        "a signer outage must not cause a safety hang"
    );
    assert!(
        victim
            .engine
            .actor
            .wait(Some(Duration::from_millis(200)))
            .await
            .is_err(),
        "a signer outage must not stop the node"
    );
}

/// The signer of a validator goes down. The validator abstains instead of stopping: it keeps
/// following the chain without voting, and votes again once its signer is back.
#[tokio::test]
async fn a_validator_whose_signer_is_down_follows_the_chain_without_voting() {
    let outage = SignerOutage::default();
    let runner = TestRunner::new(1, &validators(&outage, &[VICTIM]), params());

    let mut others = Vec::new();
    for id in 1..VICTIM {
        others.push(runner.spawn(id).await.expect("spawn peer"));
    }
    let victim = runner.spawn(VICTIM).await.expect("spawn victim");
    let mut rx = victim.subscribe();

    let published = follow_to(&mut rx, OUTAGE_HEIGHT + 3).await;
    assert!(
        published.is_empty(),
        "the victim must not publish while its signer is down: {published:?}"
    );
    assert!(
        outage.failures() > 0,
        "the victim must have asked its signer"
    );
    assert_running(&victim).await;

    outage.end();
    wait_for_own_vote(&mut rx).await;

    victim.kill(None).await.ok();
    for node in others {
        node.kill(None).await.ok();
    }
}

/// The validator restarts while its signer is down, so it replays its write-ahead log without a
/// signer. The replay must not hang: the validator keeps following the chain without voting, and
/// votes again once its signer is back.
#[tokio::test]
async fn a_validator_that_restarts_while_its_signer_is_down_replays_without_hanging() {
    let outage = SignerOutage::default();
    let runner = TestRunner::new(2, &validators(&outage, &[VICTIM]), params());

    let mut others = Vec::new();
    for id in 1..VICTIM {
        others.push(runner.spawn(id).await.expect("spawn peer"));
    }
    let victim = runner.spawn(VICTIM).await.expect("spawn victim");
    let mut rx = victim.subscribe();

    let restart_height = OUTAGE_HEIGHT + 1;
    follow_to(&mut rx, restart_height).await;

    // Restart once the log holds something to replay at this height.
    timeout(PATIENCE, async {
        loop {
            if let Event::Received(msg) = rx.recv().await.expect("event stream") {
                if msg.height().as_u64() == restart_height {
                    return;
                }
            }
        }
    })
    .await
    .expect("the victim receives a message at the restart height");
    victim.kill(None).await.ok();

    let victim = runner.spawn(VICTIM).await.expect("respawn victim");
    let mut rx = victim.subscribe();

    let published = follow_to(&mut rx, restart_height + 2).await;
    assert!(
        published.is_empty(),
        "the victim must not publish while its signer is down: {published:?}"
    );
    assert_running(&victim).await;

    outage.end();
    wait_for_own_vote(&mut rx).await;

    victim.kill(None).await.ok();
    for node in others {
        node.kill(None).await.ok();
    }
}

/// How long the chain must stay at the outage height for the test to call it stalled. Longer than
/// a round of the default timeouts, rebroadcast included.
const STALL: Duration = Duration::from_secs(8);

/// Two validators whose signers go down together, and a healthy one to observe the chain. The two
/// hold half of the voting power, so the others cannot decide without them. The observer proposes
/// at [`OUTAGE_HEIGHT`] in round 0, so that both victims prevote, abstain from it, and record it.
fn victims_and_observer() -> ([usize; 2], usize) {
    let probe = TestRunner::new(0, &validators(&SignerOutage::default(), &[]), params());
    let proposer = TestContext::new()
        .select_proposer(
            &probe.validator_set,
            Height::new(OUTAGE_HEIGHT),
            Round::new(0),
        )
        .address;
    let observer = probe
        .private_keys
        .iter()
        .find(|(_, key)| Address::from_public_key(&key.public_key()) == proposer)
        .map(|(id, _)| *id)
        .expect("the proposer is one of the nodes");
    let others: Vec<usize> = (1..=4).filter(|id| *id != observer).collect();

    ([others[1], others[2]], observer)
}

/// Assert that the observer does not leave `height` for [`STALL`].
async fn assert_stalled_at(rx: &mut RxEvent<TestContext>, height: u64) {
    let left = timeout(STALL, async {
        loop {
            if let Event::StartedHeight(h) = rx.recv().await.expect("event stream") {
                if h.as_u64() > height {
                    return h;
                }
            }
        }
    })
    .await;

    if let Ok(h) = left {
        panic!("the chain must stall while half of the voting power cannot sign, reached {h}");
    }
}

/// The signers of half of the voting power go down together. Nobody holds two-thirds of any
/// votes, so no round timeout fires and the round cannot end by itself. Once the signers are
/// back, the abstainers must vote, and the chain must resume.
#[tokio::test]
async fn a_chain_stalled_by_a_signer_outage_resumes_once_the_signers_are_back() {
    let (victims, observer) = victims_and_observer();
    let outage = SignerOutage::default();
    let runner = TestRunner::new(3, &validators(&outage, &victims), params());

    let mut nodes = Vec::new();
    for id in 1..=4 {
        nodes.push(runner.spawn(id).await.expect("spawn node"));
    }
    let mut rx = nodes[observer - 1].subscribe();

    follow_to(&mut rx, OUTAGE_HEIGHT).await;
    assert_stalled_at(&mut rx, OUTAGE_HEIGHT).await;
    assert!(
        outage.failures() >= victims.len(),
        "every victim must have asked its signer"
    );

    outage.end();
    follow_to(&mut rx, OUTAGE_HEIGHT + 2).await;

    for node in nodes {
        node.kill(None).await.ok();
    }
}

/// As above, but the abstainers restart while the chain is stalled and their signers are still
/// down, so only the restarted nodes can cast their votes. Replay reproduces the abstentions
/// recorded in the log, and the abstainers must still vote once their signers are back.
#[tokio::test]
async fn abstainers_that_restart_during_the_stall_vote_once_their_signers_are_back() {
    let (victims, observer) = victims_and_observer();
    let outage = SignerOutage::default();
    let runner = TestRunner::new(4, &validators(&outage, &victims), params());

    let mut others = Vec::new();
    let mut rx = None;
    for id in (1..=4).filter(|id| !victims.contains(id)) {
        let node = runner.spawn(id).await.expect("spawn node");
        if id == observer {
            rx = Some(node.subscribe());
        }
        others.push(node);
    }
    let mut rx = rx.expect("the observer is not a victim");
    let mut stalled = Vec::new();
    for id in victims {
        stalled.push(runner.spawn(id).await.expect("spawn victim"));
    }

    follow_to(&mut rx, OUTAGE_HEIGHT).await;
    assert_stalled_at(&mut rx, OUTAGE_HEIGHT).await;

    for victim in stalled.drain(..) {
        victim.kill(None).await.ok();
    }
    for id in victims {
        stalled.push(runner.spawn(id).await.expect("respawn victim"));
    }

    outage.end();
    follow_to(&mut rx, OUTAGE_HEIGHT + 2).await;

    for node in stalled.into_iter().chain(others) {
        node.kill(None).await.ok();
    }
}
