//! Tests for the `Wal` actor's `Append` handler: an append is acknowledged as
//! durable only at the WAL's current height; a mismatched-height append is
//! refused with an error and does not replay.

use std::path::PathBuf;
use std::time::Duration;

use tempfile::TempDir;
use tokio::time::Instant;

use arc_malachitebft_test::codec::proto::ProtobufCodec;
use arc_malachitebft_test::{Address, Height, Signature, TestContext, Value, Vote};

use malachitebft_core_consensus::Input;
use malachitebft_core_types::{NilOrVal, Round, SignedVote};
use malachitebft_engine::node::{Node, NodeRef};
use malachitebft_engine::wal::{Msg as WalMsg, Wal, WalRef};
use malachitebft_metrics::{Metrics, SharedRegistry};

async fn spawn_node() -> NodeRef {
    let registry = SharedRegistry::new(Default::default(), None);
    let metrics = Metrics::register(&registry);
    let node = Node::new(metrics, tracing::Span::current());
    let (node_ref, _) = node.spawn().await.expect("spawn Node");
    node_ref
}

/// Open the WAL at `path`, retrying while the file's exclusive advisory lock is
/// still held by a stopped instance's worker thread.
async fn open_wal(node: NodeRef, path: PathBuf) -> WalRef<TestContext> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let attempt = Wal::<TestContext, ProtobufCodec>::spawn(
            &TestContext::default(),
            ProtobufCodec,
            path.clone(),
            SharedRegistry::new(Default::default(), None),
            tracing::Span::current(),
            node.clone(),
        )
        .await;

        match attempt {
            Ok(wal) => return wal,
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => panic!("failed to open WAL: {e}"),
        }
    }
}

fn prevote(height: Height, value: u64) -> Input<TestContext> {
    Input::Vote(SignedVote::new(
        Vote::new_prevote(
            height,
            Round::new(0),
            NilOrVal::Val(Value::new(value).id()),
            Address::new([0; 20]),
        ),
        Signature::test(),
    ))
}

/// A mismatched-height append is refused with an error, and the refused entry
/// does not survive a crash and reopen — only the matching-height entry replays.
#[tokio::test]
async fn append_at_mismatched_height_fails_closed_and_is_not_replayed() {
    let node = spawn_node().await;

    let tmp = TempDir::new().expect("tempdir");
    let wal_path = tmp.path().join("wal");

    let wal = open_wal(node.clone(), wal_path.clone()).await;

    // Drive the WAL to height 1.
    let _: Vec<_> = ractor::call!(wal, WalMsg::StartedHeight, Height::new(1))
        .expect("StartedHeight call")
        .expect("StartedHeight reply");

    let matching = prevote(Height::new(1), 100);
    ractor::call!(wal, WalMsg::Append, Height::new(1), matching.clone())
        .expect("Append call")
        .expect("matching-height append is persisted");

    // An append at a different height is refused.
    let refused = ractor::call!(
        wal,
        WalMsg::Append,
        Height::new(2),
        prevote(Height::new(2), 200)
    )
    .expect("Append call");
    assert!(
        refused.is_err(),
        "append at mismatched height must fail closed"
    );

    ractor::call!(wal, WalMsg::Flush)
        .expect("Flush call")
        .expect("Flush reply");

    // Simulate a crash and reopen the same WAL file.
    wal.stop_and_wait(None, None).await.expect("stop WAL");
    let wal = open_wal(node.clone(), wal_path).await;

    let replayed: Vec<_> = ractor::call!(wal, WalMsg::StartedHeight, Height::new(1))
        .expect("StartedHeight call")
        .expect("StartedHeight reply");

    assert_eq!(
        replayed.len(),
        1,
        "only the matching-height entry should survive replay"
    );

    let Input::Vote(got) = replayed
        .into_iter()
        .next()
        .unwrap()
        .expect("decode replayed entry")
    else {
        panic!("expected a replayed Vote entry");
    };
    let Input::Vote(expected) = matching else {
        unreachable!("matching entry is a Vote");
    };
    assert_eq!(got.message, expected.message);

    node.stop(None);
}
