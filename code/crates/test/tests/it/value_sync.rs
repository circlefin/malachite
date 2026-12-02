use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use bytesize::ByteSize;
use rstest::rstest;

use arc_malachitebft_test::middleware::{Middleware, RotateEpochValidators};
use arc_malachitebft_test::{Height, TestContext, Value};
use malachitebft_config::ValuePayload;
use malachitebft_core_types::{CommitCertificate, Round};
use malachitebft_test_app::state::encode_value;

use crate::{TestBuilder, TestParams};

pub async fn crash_restart_from_start(params: TestParams) {
    const HEIGHT: u64 = 6;
    const CRASH_HEIGHT: u64 = 4;

    let mut test = TestBuilder::<()>::new();

    // Node 1 starts with 10 voting power.
    test.add_node()
        .with_voting_power(10)
        .start()
        // Wait until it reaches height 10
        .wait_until(HEIGHT)
        // Record a successful test for this node
        .success();

    // Node 2 starts with 10 voting power, in parallel with node 1 and with the same behaviour
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    // Node 3 starts with 5 voting power, in parallel with node 1 and 2.
    test.add_node()
        .with_voting_power(5)
        .start()
        // Wait until the node reaches height 2...
        .wait_until(CRASH_HEIGHT)
        // ...and then kills it
        .crash()
        // Reset the database so that the node has to do Sync from height 1
        .reset_db()
        // After that, it waits 5 seconds before restarting the node
        .restart_after(Duration::from_secs(5))
        // Wait until the node reached the expected height
        .wait_until(HEIGHT)
        // Record a successful test for this node
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60), // Timeout for the whole test
            TestParams {
                target_time: Some(Duration::from_millis(15)),
                enable_value_sync: true, // Enable Sync
                ..params
            },
        )
        .await
}

#[rstest]
#[case::proposal_and_parts_eager(ValuePayload::ProposalAndParts, Duration::ZERO)]
#[case::proposal_and_parts_interval(ValuePayload::ProposalAndParts, Duration::from_secs(1))]
#[tokio::test]
pub async fn crash_restart_from_start_ok(
    #[case] value_payload: ValuePayload,
    #[case] status_update_interval: Duration,
) {
    crash_restart_from_start(TestParams {
        value_payload,
        status_update_interval,
        ..Default::default()
    })
    .await
}

#[rstest]
#[case::proposal_only_eager(Duration::ZERO)]
#[case::proposal_only_interval(Duration::from_secs(1))]
#[tokio::test]
#[ignore]
pub async fn crash_restart_from_start_proposal_only(#[case] status_update_interval: Duration) {
    crash_restart_from_start(TestParams {
        value_payload: ValuePayload::ProposalOnly,
        status_update_interval,
        ..Default::default()
    })
    .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn crash_restart_from_latest(#[case] status_update_interval: Duration) {
    const HEIGHT: u64 = 10;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(5)
        .start()
        .wait_until(2)
        .crash()
        // We do not reset the database so that the node can restart from the latest height
        .restart_after(Duration::from_secs(5))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn aggressive_pruning(#[case] status_update_interval: Duration) {
    const HEIGHT: u64 = 15;

    let mut test = TestBuilder::<()>::new();

    // Node 1 starts with 10 voting power.
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(5)
        .start()
        .wait_until(2)
        .crash()
        .reset_db()
        .restart_after(Duration::from_secs(5))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60), // Timeout for the whole test
            TestParams {
                enable_value_sync: true, // Enable Sync
                max_retain_blocks: 10,   // Prune blocks older than 10
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn start_late(#[case] status_update_interval: Duration) {
    const HEIGHT: u64 = 5;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT * 2)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT * 2)
        .success();

    test.add_node()
        .with_voting_power(5)
        .start_after(1, Duration::from_secs(10))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(30),
            TestParams {
                enable_value_sync: true,
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn start_late_parallel_requests(#[case] status_update_interval: Duration) {
    const HEIGHT: u64 = 10;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT * 2)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT * 2)
        .success();

    test.add_node()
        .with_voting_power(5)
        .start_after(1, Duration::from_secs(10))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(30),
            TestParams {
                enable_value_sync: true,
                parallel_requests: 5,
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn start_late_parallel_requests_with_batching(#[case] status_update_interval: Duration) {
    const HEIGHT: u64 = 10;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT * 2)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT * 2)
        .success();

    test.add_node()
        .with_voting_power(0)
        .start_after(1, Duration::from_secs(10))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(30),
            TestParams {
                enable_value_sync: true,
                parallel_requests: 2,
                batch_size: 2,
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn start_late_rotate_epoch_validator_set(#[case] status_update_interval: Duration) {
    const HEIGHT: u64 = 20;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .with_middleware(RotateEpochValidators {
            selection_size: 2,
            epochs_limit: 5,
        })
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(10)
        .with_middleware(RotateEpochValidators {
            selection_size: 2,
            epochs_limit: 5,
        })
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(10)
        .with_middleware(RotateEpochValidators {
            selection_size: 2,
            epochs_limit: 5,
        })
        .start()
        .wait_until(HEIGHT)
        .success();

    // Add 2 full nodes with one starting late
    test.add_node()
        .full_node()
        .with_middleware(RotateEpochValidators {
            selection_size: 2,
            epochs_limit: 5,
        })
        .start()
        .wait_until(HEIGHT)
        .success();
    test.add_node()
        .full_node()
        .with_middleware(RotateEpochValidators {
            selection_size: 2,
            epochs_limit: 5,
        })
        .start_after(1, Duration::from_secs(5))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(30),
            TestParams {
                enable_value_sync: true,
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn sync_only_fullnode_without_consensus(#[case] status_update_interval: Duration) {
    const HEIGHT: u64 = 8;

    let mut test = TestBuilder::<()>::new();

    // First two nodes are normal validators that will drive consensus
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    // Third node is a sync-only full node (0 voting power, consensus disabled)
    // It should be able to sync values but not participate in consensus
    test.add_node()
        .full_node()
        .disable_consensus()
        .start_after(1, Duration::from_secs(5)) // Start late to force syncing
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(45),
            // NOTE: consensus is enabled by default for other nodes
            TestParams {
                enable_value_sync: true,
                parallel_requests: 3,
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn full_node_sync_after_all_persistent_peer_restart(
    #[case] status_update_interval: Duration,
) {
    const HEIGHT: u64 = 10;

    let mut test = TestBuilder::<()>::new();

    // Node 1-3: validators that will restart
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .crash()
        .restart_after(Duration::from_secs(4))
        .wait_until(HEIGHT + 5)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .crash()
        .restart_after(Duration::from_secs(4))
        .wait_until(HEIGHT + 5)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .crash()
        .restart_after(Duration::from_secs(4))
        .wait_until(HEIGHT + 5)
        .success();

    // Node 4: full node that syncs and should resume syncing all validators have restarted
    test.add_node()
        .full_node()
        .start_after(1, Duration::from_secs(3))
        .wait_until(HEIGHT + 5)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(30),
            TestParams {
                enable_value_sync: true,
                parallel_requests: 3,
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn validator_persistent_peer_reconnection_discovery_enabled(
    #[case] status_update_interval: Duration,
) {
    const HEIGHT: u64 = 10;

    let mut test = TestBuilder::<()>::new();

    // Node 1: validator that stays up initially
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        // Stop this node to simulate network partition
        .crash()
        // Wait before restarting to test reconnection
        .restart_after(Duration::from_secs(3))
        .wait_until(HEIGHT + 5) // Continue after restart
        .success();

    // Node 2: validator that stays up initially
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        // Stop this node to simulate network partition
        .crash()
        // Wait before restarting to test reconnection
        .restart_after(Duration::from_secs(3))
        .wait_until(HEIGHT + 5) // Continue after restart
        .success();

    // Node 3: validator that stays up initially
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        // Stop this node to simulate network partition
        .crash()
        // Wait before restarting to test reconnection
        .restart_after(Duration::from_secs(3))
        .wait_until(HEIGHT + 5) // Continue after restart
        .success();

    // Node 4: validator that that syncs and needs to reconnect after all validators have restarted
    test.add_node()
        .with_voting_power(5)
        .start_after(1, Duration::from_secs(12))
        // This node should reconnect to peers when they restart and continue syncing
        .wait_until(HEIGHT + 5)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                parallel_requests: 3,
                enable_discovery: true,
                exclude_from_persistent_peers: vec![4], // Node 4 is a new validator, others don't have it as persistent peer
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn validator_persistent_peer_reconnection_discovery_disabled(
    #[case] status_update_interval: Duration,
) {
    const HEIGHT: u64 = 10;

    let mut test = TestBuilder::<()>::new();

    // Node 1-3: validators that will restart
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .crash()
        .restart_after(Duration::from_secs(3))
        .wait_until(HEIGHT + 5)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .crash()
        .restart_after(Duration::from_secs(3))
        .wait_until(HEIGHT + 5)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .crash()
        .restart_after(Duration::from_secs(3))
        .wait_until(HEIGHT + 5)
        .success();

    // Node 4: validator that that syncs and needs to reconnect after all validators have restarted
    test.add_node()
        .with_voting_power(5)
        .start_after(1, Duration::from_secs(12))
        .wait_until(HEIGHT + 5)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                parallel_requests: 1,
                enable_discovery: false,
                exclude_from_persistent_peers: vec![4], // Node 4 is a new validator, others don't have it as persistent peer
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn full_node_persistent_peer_reconnection_discovery_enabled(
    #[case] status_update_interval: Duration,
) {
    const HEIGHT: u64 = 10;

    let mut test = TestBuilder::<()>::new();

    // Node 1-3: validators that will restart
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .crash()
        .restart_after(Duration::from_secs(3))
        .wait_until(HEIGHT + 5)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .crash()
        .restart_after(Duration::from_secs(3))
        .wait_until(HEIGHT + 5)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .crash()
        .restart_after(Duration::from_secs(3))
        .wait_until(HEIGHT + 5)
        .success();

    // Node 4: full node that that syncs and needs to reconnect after all validators have restarted
    test.add_node()
        .full_node()
        .start_after(1, Duration::from_secs(3))
        .wait_until(HEIGHT + 5)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                parallel_requests: 3,
                enable_discovery: true,
                // Node 4 is a full node, other validators don't have it as persistent peer
                exclude_from_persistent_peers: vec![4],
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn full_node_persistent_peer_reconnection_discovery_disabled(
    #[case] status_update_interval: Duration,
) {
    const HEIGHT: u64 = 10;

    let mut test = TestBuilder::<()>::new();

    // Node 1-3: validators that will restart
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .crash()
        .restart_after(Duration::from_secs(3))
        .wait_until(HEIGHT + 5)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .crash()
        .restart_after(Duration::from_secs(3))
        .wait_until(HEIGHT + 5)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .crash()
        .restart_after(Duration::from_secs(3))
        .wait_until(HEIGHT + 5)
        .success();

    // Node 4: full node that syncs and needs to reconnect after all validators have restarted
    test.add_node()
        .full_node()
        .start_after(1, Duration::from_secs(3))
        .wait_until(HEIGHT + 5)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                parallel_requests: 3,
                enable_discovery: false,
                // Node 4 is a full node, other validators don't have it as persistent peer
                exclude_from_persistent_peers: vec![4],
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn response_size_limit_exceeded(#[case] status_update_interval: Duration) {
    const HEIGHT: u64 = 5;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    // Node 3 starts with 5 voting power, in parallel with node 1 and 2.
    test.add_node()
        .with_voting_power(5)
        .start()
        // Wait until the node reaches height 2...
        .wait_until(2)
        // ...and then kills it
        .crash()
        // Reset the database so that the node has to do Sync from height 1
        .reset_db()
        // After that, it waits 5 seconds before restarting the node
        .restart_after(Duration::from_secs(5))
        // Wait until the node reached the expected height
        .wait_until(HEIGHT)
        // Record a successful test for this node
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                // Values are around ~900 bytes, so this `max_response_size` in combination
                // with a `batch_size` of 2 leads to having a syncing peer sending partial responses.
                max_response_size: ByteSize::b(1000),
                // Values are around ~900 bytes, so we cannot have more than one value in a response.
                // In other words, if `max_response_size` is not respected, node 3 would not have been
                // able to sync in this test.
                rpc_max_size: ByteSize::b(1000),
                batch_size: 2,
                parallel_requests: 1,
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn status_update_on_decision(#[case] status_update_interval: Duration) {
    const HEIGHT: u64 = 10;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT * 2)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT * 2)
        .success();

    test.add_node()
        .with_voting_power(0)
        .start_after(1, Duration::from_secs(10))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

/// Middleware that skips early decision commit in the `AppMsg::Decided` handler
/// for a range of heights. The decision is still committed during `AppMsg::Finalized`.
#[derive(Debug)]
struct SkipEarlyCommitMiddleware {
    from_height: u64,
    to_height: u64,
}

impl Middleware for SkipEarlyCommitMiddleware {
    fn skip_early_commit(
        &self,
        _ctx: &TestContext,
        certificate: &CommitCertificate<TestContext>,
    ) -> bool {
        let h = certificate.height.as_u64();
        h >= self.from_height && h <= self.to_height
    }
}

/// A full node should be able to sync from validators even when the `Decided` handler
/// does not commit decisions (they are only committed during `Finalized`).
///
/// The sync actor must not advertise a height until the decision is confirmed committed,
/// so peers always receive complete responses.
#[rstest]
#[case::eager(Duration::ZERO)]
#[case::interval(Duration::from_secs(1))]
#[tokio::test]
pub async fn skipped_early_commit_does_not_break_sync(#[case] status_update_interval: Duration) {
    const TARGET_HEIGHT: u64 = 6;
    const SKIP_FROM: u64 = 1;
    const SKIP_TO: u64 = 100;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .with_middleware(SkipEarlyCommitMiddleware {
            from_height: SKIP_FROM,
            to_height: SKIP_TO,
        })
        .start()
        .wait_until(TARGET_HEIGHT * 2)
        .success();

    test.add_node()
        .with_voting_power(10)
        .with_middleware(SkipEarlyCommitMiddleware {
            from_height: SKIP_FROM,
            to_height: SKIP_TO,
        })
        .start()
        .wait_until(TARGET_HEIGHT * 2)
        .success();

    // Full node starts late, must sync from the validators.
    test.add_node()
        .full_node()
        .start_after(1, Duration::from_secs(10))
        .wait_until(TARGET_HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                status_update_interval,
                ..Default::default()
            },
        )
        .await
}

/// Decrement `counter` if it is above zero, and return whether it was decremented.
// `try_update` replaces the deprecated `fetch_update`, but the 1.88 MSRV does not have it.
#[allow(deprecated)]
fn take_one(counter: &AtomicU32) -> bool {
    counter
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok()
}

/// Middleware that fails synced value decode a configurable number of times.
#[derive(Debug, Clone)]
struct FailSyncDecode {
    remaining_failures: Arc<AtomicU32>,
}

impl Middleware for FailSyncDecode {
    fn fail_synced_value_decode(&self, _ctx: &TestContext, _height: Height, _round: Round) -> bool {
        take_one(&self.remaining_failures)
    }
}

/// Verifies that sync recovers when the application fails to decode a synced value.
/// A decode failure is a peer-attributable fault: the host replies with
/// `SyncedValueOutcome::PeerFault`, the engine notifies the sync state machine via
/// `PeerFault`, which penalizes the peer and re-requests from a different one.
pub async fn sync_recovers_from_decode_failure(params: TestParams) {
    const HEIGHT: u64 = 6;
    const CRASH_HEIGHT: u64 = 3;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    // Node 3 crashes, resets DB, and restarts with a middleware that fails the first
    // synced value decode. Sync re-requests from a different peer.
    let middleware = FailSyncDecode {
        remaining_failures: Arc::new(AtomicU32::new(1)),
    };

    test.add_node()
        .with_voting_power(5)
        .with_middleware(middleware)
        .start()
        .wait_until(CRASH_HEIGHT)
        .crash()
        .reset_db()
        .restart_after(Duration::from_secs(5))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                ..params
            },
        )
        .await
}

#[rstest]
#[case::proposal_and_parts_eager(ValuePayload::ProposalAndParts, Duration::ZERO)]
#[case::proposal_and_parts_interval(ValuePayload::ProposalAndParts, Duration::from_secs(1))]
#[tokio::test]
pub async fn sync_recovers_from_decode_failure_ok(
    #[case] value_payload: ValuePayload,
    #[case] status_update_interval: Duration,
) {
    sync_recovers_from_decode_failure(TestParams {
        value_payload,
        status_update_interval,
        ..Default::default()
    })
    .await
}

/// Middleware that replaces the bytes of a configurable number of synced values
/// with the encoding of a value the commit certificate does not cover, and counts
/// how many of those the application identified as a mismatch.
#[derive(Debug, Clone)]
struct ReplaceSyncedValueBytes {
    remaining_replacements: Arc<AtomicU32>,
    mismatches_detected: Arc<AtomicU32>,
}

impl Middleware for ReplaceSyncedValueBytes {
    fn replace_synced_value_bytes(
        &self,
        _ctx: &TestContext,
        _height: Height,
        _round: Round,
    ) -> Option<Bytes> {
        take_one(&self.remaining_replacements).then(|| encode_value(&Value::new(u64::MAX)))
    }

    fn on_synced_value_id_mismatch(&self, _ctx: &TestContext, _height: Height, _round: Round) {
        self.mismatches_detected.fetch_add(1, Ordering::SeqCst);
    }
}

/// Verifies that sync recovers when a peer serves bytes that the commit
/// certificate does not cover. The application decodes the bytes, derives an id
/// that differs from `certificate_value_id`, and replies with
/// `SyncedValueOutcome::PeerFault`; the sync state machine then penalizes the peer
/// and re-requests from a different one. The next synced value arrives intact,
/// its id matches the certificate, and the node catches up.
pub async fn sync_recovers_from_value_id_mismatch(params: TestParams) {
    const HEIGHT: u64 = 6;
    const CRASH_HEIGHT: u64 = 3;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    // Node 3 crashes, resets DB, and restarts with a middleware that replaces the
    // bytes of the first synced value. Sync re-requests from a different peer.
    let mismatches_detected = Arc::new(AtomicU32::new(0));
    let middleware = ReplaceSyncedValueBytes {
        remaining_replacements: Arc::new(AtomicU32::new(1)),
        mismatches_detected: Arc::clone(&mismatches_detected),
    };

    test.add_node()
        .with_voting_power(5)
        .with_middleware(middleware)
        .start()
        .wait_until(CRASH_HEIGHT)
        .crash()
        .reset_db()
        .restart_after(Duration::from_secs(5))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                ..params
            },
        )
        .await;

    // The application, not the engine's own check, is what identified the
    // replaced bytes as not covered by the certificate.
    assert_eq!(mismatches_detected.load(Ordering::SeqCst), 1);
}

#[rstest]
#[case::proposal_and_parts_eager(ValuePayload::ProposalAndParts, Duration::ZERO)]
#[case::proposal_and_parts_interval(ValuePayload::ProposalAndParts, Duration::from_secs(1))]
#[tokio::test]
pub async fn sync_recovers_from_value_id_mismatch_ok(
    #[case] value_payload: ValuePayload,
    #[case] status_update_interval: Duration,
) {
    sync_recovers_from_value_id_mismatch(TestParams {
        value_payload,
        status_update_interval,
        ..Default::default()
    })
    .await
}

/// Middleware that replies to every synced value with the round after the round
/// of its commit certificate, and counts the replies.
#[derive(Debug, Clone)]
struct ReplyWithNextRound {
    replies: Arc<AtomicU32>,
}

impl Middleware for ReplyWithNextRound {
    fn synced_value_reply_round(&self, _ctx: &TestContext, _height: Height, round: Round) -> Round {
        self.replies.fetch_add(1, Ordering::SeqCst);
        round.increment()
    }
}

/// Verifies that a node decides synced values at the round of their commit
/// certificate, even when the application replies with a different round.
pub async fn sync_decides_at_certificate_round(params: TestParams) {
    const HEIGHT: u64 = 6;
    const CRASH_HEIGHT: u64 = 3;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    // Node 3 crashes, resets DB, and restarts with a middleware that replies to
    // every synced value with a round that differs from the certificate round.
    let replies = Arc::new(AtomicU32::new(0));
    let middleware = ReplyWithNextRound {
        replies: Arc::clone(&replies),
    };

    test.add_node()
        .with_voting_power(5)
        .with_middleware(middleware)
        .start()
        .wait_until(CRASH_HEIGHT)
        .crash()
        .reset_db()
        .restart_after(Duration::from_secs(5))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                ..params
            },
        )
        .await;

    assert!(
        replies.load(Ordering::SeqCst) > 0,
        "the node must sync at least one value"
    );
}

#[rstest]
#[case::proposal_and_parts_eager(ValuePayload::ProposalAndParts, Duration::ZERO)]
#[case::proposal_and_parts_interval(ValuePayload::ProposalAndParts, Duration::from_secs(1))]
#[tokio::test]
pub async fn sync_decides_at_certificate_round_ok(
    #[case] value_payload: ValuePayload,
    #[case] status_update_interval: Duration,
) {
    sync_decides_at_certificate_round(TestParams {
        value_payload,
        status_update_interval,
        ..Default::default()
    })
    .await
}

/// Middleware that reports a transient processing failure a configurable number
/// of times before succeeding.
#[derive(Debug, Clone)]
struct FailSyncProcessing {
    remaining_failures: Arc<AtomicU32>,
}

impl Middleware for FailSyncProcessing {
    fn fail_synced_value_processing(
        &self,
        _ctx: &TestContext,
        _height: Height,
        _round: Round,
    ) -> bool {
        take_one(&self.remaining_failures)
    }
}

/// A transient, local processing failure (e.g. the execution layer being
/// temporarily unavailable) must NOT be attributed to
/// the serving peer: the host replies with `SyncedValueOutcome::LocalTransientError`,
/// the engine notifies the sync state machine via `LocalTransientError`, which
/// re-requests without penalizing or excluding the peer. The node must recover
/// once the transient failure clears, even if it is the only peer available.
pub async fn sync_recovers_from_processing_error(params: TestParams) {
    const HEIGHT: u64 = 6;
    const CRASH_HEIGHT: u64 = 3;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    // Node 3 crashes, resets DB, and restarts with a middleware that reports a
    // transient processing failure for the first few synced values. Sync must
    // re-request (without penalizing any peer) until the failure clears.
    let middleware = FailSyncProcessing {
        remaining_failures: Arc::new(AtomicU32::new(3)),
    };

    test.add_node()
        .with_voting_power(5)
        .with_middleware(middleware)
        .start()
        .wait_until(CRASH_HEIGHT)
        .crash()
        .reset_db()
        .restart_after(Duration::from_secs(5))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                ..params
            },
        )
        .await
}

#[rstest]
#[case::proposal_and_parts_eager(ValuePayload::ProposalAndParts, Duration::ZERO)]
#[case::proposal_and_parts_interval(ValuePayload::ProposalAndParts, Duration::from_secs(1))]
#[tokio::test]
pub async fn sync_recovers_from_processing_error_ok(
    #[case] value_payload: ValuePayload,
    #[case] status_update_interval: Duration,
) {
    sync_recovers_from_processing_error(TestParams {
        value_payload,
        status_update_interval,
        ..Default::default()
    })
    .await
}

/// Middleware that records the largest number of vote extensions the
/// application was asked to verify in a single call.
#[derive(Debug, Clone)]
struct RecordVoteExtensionBatchSize {
    largest_batch: Arc<AtomicU32>,
}

impl Middleware for RecordVoteExtensionBatchSize {
    fn on_verify_vote_extensions(&self, _ctx: &TestContext, count: usize) {
        self.largest_batch
            .fetch_max(count.try_into().unwrap_or(u32::MAX), Ordering::SeqCst);
    }
}

/// The extensions on a commit certificate obtained through sync must reach the
/// application, in one call covering all of them.
///
/// A live precommit carries exactly one extension, so a batch larger than one
/// can only have come from a synced certificate. Asserting on the batch size
/// therefore pins both halves: that the synced extensions are handed over at
/// all, and that they are handed over together.
pub async fn sync_asks_application_about_certificate_extensions(params: TestParams) {
    const HEIGHT: u64 = 6;
    const CRASH_HEIGHT: u64 = 3;

    let largest_batch = Arc::new(AtomicU32::new(0));

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(5)
        .with_middleware(RecordVoteExtensionBatchSize {
            largest_batch: Arc::clone(&largest_batch),
        })
        .start()
        .wait_until(CRASH_HEIGHT)
        .crash()
        .reset_db()
        .restart_after(Duration::from_secs(5))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                ..params
            }
            .enable_vote_extensions(ByteSize::b(64)),
        )
        .await;

    assert!(
        largest_batch.load(Ordering::SeqCst) > 1,
        "the application was never asked about the extensions on a synced certificate"
    );
}

#[rstest]
#[case::proposal_and_parts_eager(ValuePayload::ProposalAndParts, Duration::ZERO)]
#[tokio::test]
pub async fn sync_asks_application_about_certificate_extensions_ok(
    #[case] value_payload: ValuePayload,
    #[case] status_update_interval: Duration,
) {
    sync_asks_application_about_certificate_extensions(TestParams {
        value_payload,
        status_update_interval,
        ..Default::default()
    })
    .await
}

/// A node that syncs a past height with vote extensions must rejoin consensus
/// and keep advancing after it becomes proposer.
///
/// This exercises extension transport and verification across sync end-to-end.
#[tokio::test]
pub async fn sync_carries_vote_extensions_across_recovery() {
    const HEIGHT: u64 = 10;
    const CRASH_HEIGHT: u64 = 4;

    let mut test = TestBuilder::<()>::new();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(HEIGHT)
        .success();

    // Node 3 crashes, has its DB wiped, and must recover via the sync protocol.
    // After recovery it must continue making progress, which requires
    // extensions to be available for any height where it is the proposer.
    test.add_node()
        .with_voting_power(10)
        .start()
        .wait_until(CRASH_HEIGHT)
        .crash()
        .reset_db()
        .restart_after(Duration::from_secs(5))
        .wait_until(HEIGHT)
        .success();

    test.build()
        .run_with_params(
            Duration::from_secs(60),
            TestParams {
                enable_value_sync: true,
                target_time: Some(Duration::from_millis(15)),
                ..Default::default()
            }
            .enable_vote_extensions(ByteSize::b(64)),
        )
        .await
}
