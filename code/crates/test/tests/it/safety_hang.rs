use std::time::Duration;

use malachitebft_engine::node::NodeMsg;
use malachitebft_test_framework::{NodeRunner, TestNode};

use arc_malachitebft_test::TestContext;

use crate::{TestParams, TestRunner};

/// The safety-hang reason must be readable from the `EngineHandle` by the time
/// the consensus channel closes as a result of the Node stopping its children.
#[tokio::test]
async fn safety_hang_reason_is_readable_when_consensus_channel_closes() {
    let node = TestNode::<TestContext>::new(1);
    let runner = TestRunner::new(1, &[node], TestParams::default());

    let handle = runner.spawn(1).await.expect("spawn node");
    assert_eq!(*handle.engine.safety_hang.borrow(), None);

    handle
        .engine
        .actor
        .cast(NodeMsg::SafetyFailure("simulated safety failure".into()))
        .expect("cast SafetyFailure");

    // The test app's consensus loop returns once its channel closes.
    tokio::time::timeout(Duration::from_secs(10), handle.app)
        .await
        .expect("consensus channel should close after safety-hang")
        .expect("app task should not panic");

    assert_eq!(
        handle.engine.safety_hang.borrow().as_deref(),
        Some("simulated safety failure")
    );

    // The Node must stay alive: a safety hang is not a stop.
    assert!(
        handle
            .engine
            .actor
            .wait(Some(Duration::from_millis(200)))
            .await
            .is_err(),
        "Node must stay alive after a safety failure"
    );

    handle
        .engine
        .actor
        .kill_and_wait(None)
        .await
        .expect("kill Node");
    handle.engine.handle.abort();
}
