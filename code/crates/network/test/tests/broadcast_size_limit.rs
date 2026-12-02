use std::time::Duration;

use arc_malachitebft_discovery_test::quic_multiaddr_with_peer_id;
use malachitebft_config::TransportProtocol;
use malachitebft_metrics::SharedRegistry;
use malachitebft_network::handle::RecvHandle;
use malachitebft_network::{
    spawn, Channel, ChannelNames, Config, DiscoveryConfig, Event, GossipSubConfig, Keypair,
    Multiaddr, NetworkIdentity, PeerId, ProtocolNames, PubSubMaxSizePerTopic, PubSubProtocol,
};
use rand::Rng;
use tokio::time::timeout;

const PUBSUB_MAX_SIZE: usize = 64 * 1024;

fn make_config(port: u16, persistent_peers: Vec<Multiaddr>) -> Config {
    Config {
        listen_addr: TransportProtocol::Quic.multiaddr("127.0.0.1", port as usize),
        persistent_peers,
        persistent_peers_only: false,
        discovery: DiscoveryConfig {
            enabled: false,
            max_connections_per_ip: usize::MAX,
            ..Default::default()
        },
        idle_connection_timeout: Duration::from_secs(60),
        transport: malachitebft_network::TransportProtocol::Quic,
        gossipsub: GossipSubConfig::default(),
        pubsub_protocol: PubSubProtocol::Broadcast,
        channel_names: ChannelNames::default(),
        rpc_max_size: 10 * 1024 * 1024,
        pubsub_max_size: PUBSUB_MAX_SIZE,
        pubsub_max_size_per_topic: PubSubMaxSizePerTopic::default(),
        sync_request_timeout: Duration::from_secs(10),
        sync_max_request_size: 1024 * 1024,
        sync_parallel_requests: 5,
        enable_consensus: true,
        enable_sync: false,
        protocol_names: ProtocolNames::default(),
    }
}

async fn wait_for_subscription(handle: &mut RecvHandle, peer: PeerId, channel: Channel) {
    timeout(Duration::from_secs(10), async {
        loop {
            match handle.recv().await {
                Some(Event::PeerSubscribed(p, c)) if p == peer && c == channel => return,
                Some(_) => {}
                None => panic!("network stopped before the peer subscribed"),
            }
        }
    })
    .await
    .expect("timed out waiting for the peer to subscribe");
}

async fn receive_message(handle: &mut RecvHandle, channel: Channel) -> usize {
    timeout(Duration::from_secs(10), async {
        loop {
            match handle.recv().await {
                Some(Event::ConsensusMessage(c, _, _, data)) if c == channel => return data.len(),
                Some(_) => {}
                None => panic!("network stopped before receiving the message"),
            }
        }
    })
    .await
    .expect("timed out waiting for the broadcast message")
}

#[tokio::test]
async fn broadcast_delivers_a_payload_at_the_configured_limit() {
    check_broadcast_size_limit(&[PUBSUB_MAX_SIZE]).await;
}

#[tokio::test]
async fn broadcast_drops_a_payload_over_the_configured_limit() {
    check_broadcast_size_limit(&[PUBSUB_MAX_SIZE + 1, PUBSUB_MAX_SIZE]).await;
}

/// Publishes payloads of `sizes` in order and checks that the first message
/// the receiver gets is the one of `PUBSUB_MAX_SIZE` bytes.
async fn check_broadcast_size_limit(sizes: &[usize]) {
    let base_port: u16 = rand::thread_rng().gen_range(30_000..50_000);
    let receiver_port = base_port;
    let sender_port = base_port + 1;

    let receiver_keypair = Keypair::generate_ed25519();
    let receiver_addr = quic_multiaddr_with_peer_id(
        "127.0.0.1",
        receiver_port as usize,
        receiver_keypair.public().to_peer_id(),
    );

    let receiver_moniker = format!("broadcast-limit-receiver-{base_port}");
    let receiver_handle = spawn(
        NetworkIdentity::new(receiver_moniker.clone(), receiver_keypair, None),
        make_config(receiver_port, vec![]),
        SharedRegistry::global().with_moniker(receiver_moniker),
    )
    .await
    .unwrap();

    let sender_moniker = format!("broadcast-limit-sender-{base_port}");
    let sender_handle = spawn(
        NetworkIdentity::new(sender_moniker.clone(), Keypair::generate_ed25519(), None),
        make_config(sender_port, vec![receiver_addr]),
        SharedRegistry::global().with_moniker(sender_moniker),
    )
    .await
    .unwrap();

    let receiver_peer_id = receiver_handle.peer_id();
    let (mut receiver_recv, receiver_ctrl) = receiver_handle.split();
    let (mut sender_recv, sender_ctrl) = sender_handle.split();

    wait_for_subscription(&mut sender_recv, receiver_peer_id, Channel::Consensus).await;

    for &size in sizes {
        sender_ctrl
            .publish(Channel::Consensus, vec![0x2a; size].into())
            .await
            .unwrap();
    }
    assert_eq!(
        receive_message(&mut receiver_recv, Channel::Consensus).await,
        PUBSUB_MAX_SIZE
    );

    let (sender_result, receiver_result) =
        tokio::join!(sender_ctrl.wait_shutdown(), receiver_ctrl.wait_shutdown());
    sender_result.unwrap();
    receiver_result.unwrap();
}
