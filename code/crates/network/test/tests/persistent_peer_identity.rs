use std::time::Duration;

use arc_malachitebft_discovery_test::quic_multiaddr_with_peer_id;
use malachitebft_config::TransportProtocol;
use malachitebft_network::{
    spawn, Config, DiscoveryConfig, Event, Keypair, Multiaddr, NetworkIdentity,
    PersistentPeerError, ProtocolNames,
};
use tokio::time::sleep;

fn make_config(port: usize) -> Config {
    Config {
        listen_addr: TransportProtocol::Quic.multiaddr("127.0.0.1", port),
        persistent_peers: vec![],
        persistent_peers_only: false,
        discovery: DiscoveryConfig {
            enabled: false,
            ..Default::default()
        },
        idle_connection_timeout: Duration::from_secs(60),
        transport: malachitebft_network::TransportProtocol::Quic,
        gossipsub: malachitebft_network::GossipSubConfig::default(),
        pubsub_protocol: malachitebft_network::PubSubProtocol::default(),
        channel_names: malachitebft_network::ChannelNames::default(),
        rpc_max_size: 10 * 1024 * 1024,
        pubsub_max_size: 4 * 1024 * 1024,
        pubsub_max_size_per_topic: Default::default(),
        sync_request_timeout: Duration::from_secs(10),
        sync_max_request_size: 1024 * 1024,
        sync_parallel_requests: 5,
        enable_consensus: true,
        enable_sync: false,
        protocol_names: ProtocolNames::default(),
    }
}

/// Spawn fails when persistent_peers contains an address without PeerId.
#[tokio::test]
async fn spawn_rejects_persistent_peers_without_peer_id() {
    init_logging();

    let keypair = Keypair::generate_ed25519();
    let mut config = make_config(38000);
    config.persistent_peers = vec!["/ip4/127.0.0.1/udp/38001/quic-v1"
        .parse()
        .expect("valid multiaddr")];

    let result = spawn(
        NetworkIdentity::new(
            "node-1".to_string(),
            keypair,
            Some("test-address-1".to_string()),
        ),
        config,
        malachitebft_metrics::SharedRegistry::global().with_moniker("node-1".to_string()),
    )
    .await;

    let err = match result {
        Ok(_) => panic!("expected spawn to fail with persistent_peers without PeerId"),
        Err(e) => e,
    };
    let typed = err
        .downcast_ref::<PersistentPeerError>()
        .unwrap_or_else(|| panic!("expected PersistentPeerError, got: {err}"));
    let addr: Multiaddr = "/ip4/127.0.0.1/udp/38001/quic-v1".parse().unwrap();
    assert_eq!(*typed, PersistentPeerError::PeerIdRequired(addr));
}

/// Spawn fails when two persistent peers share host:port with different PeerIds.
#[tokio::test]
async fn spawn_rejects_ambiguous_transport_address() {
    init_logging();

    let keypair = Keypair::generate_ed25519();
    let peer_a = Keypair::generate_ed25519().public().to_peer_id();
    let peer_b = Keypair::generate_ed25519().public().to_peer_id();

    let mut config = make_config(38010);
    config.persistent_peers = vec![
        quic_multiaddr_with_peer_id("127.0.0.1", 38011, peer_a),
        quic_multiaddr_with_peer_id("127.0.0.1", 38011, peer_b),
    ];

    let result = spawn(
        NetworkIdentity::new(
            "node-1".to_string(),
            keypair,
            Some("test-address-1".to_string()),
        ),
        config,
        malachitebft_metrics::SharedRegistry::global().with_moniker("node-1".to_string()),
    )
    .await;

    let err = match result {
        Ok(_) => panic!("expected spawn to fail with AmbiguousTransportAddress"),
        Err(e) => e,
    };
    let typed = err
        .downcast_ref::<PersistentPeerError>()
        .unwrap_or_else(|| panic!("expected PersistentPeerError, got: {err}"));
    let conflicting = quic_multiaddr_with_peer_id("127.0.0.1", 38011, peer_b);
    assert_eq!(
        *typed,
        PersistentPeerError::AmbiguousTransportAddress(conflicting)
    );
}

/// libp2p rejects the dial when the PeerId in a persistent address is not the peer listening there.
///
/// The rejection happens before Identify, so this test does not cover the Identify check.
#[tokio::test]
async fn dial_rejects_persistent_address_with_a_different_peer_id() {
    init_logging();

    let keypair_a = Keypair::generate_ed25519();
    let keypair_b = Keypair::generate_ed25519(); // PeerId A expects at the address
    let keypair_c = Keypair::generate_ed25519(); // node actually listening there
    let base_port = 38050;

    let expected_b = keypair_b.public().to_peer_id();
    let addr_expecting_b = quic_multiaddr_with_peer_id("127.0.0.1", base_port + 1, expected_b);

    let mut config_a = make_config(base_port);
    config_a.persistent_peers = vec![addr_expecting_b];

    let mut handle_a = spawn(
        NetworkIdentity::new(
            "node-a".to_string(),
            keypair_a,
            Some("test-address-a".to_string()),
        ),
        config_a,
        malachitebft_metrics::SharedRegistry::global().with_moniker("node-a-imr".to_string()),
    )
    .await
    .unwrap();

    let handle_c = spawn(
        NetworkIdentity::new(
            "node-c".to_string(),
            keypair_c,
            Some("test-address-c".to_string()),
        ),
        make_config(base_port + 1),
        malachitebft_metrics::SharedRegistry::global().with_moniker("node-c-imr".to_string()),
    )
    .await
    .unwrap();

    let mut connected = false;
    for _ in 0..30 {
        tokio::select! {
            event = handle_a.recv() => {
                if let Some(Event::PeerConnected(_)) = event {
                    connected = true;
                    break;
                }
            }
            _ = sleep(Duration::from_millis(100)) => {}
        }
    }

    assert!(
        !connected,
        "libp2p must refuse the dial when the persistent address names a different PeerId"
    );

    handle_a.shutdown().await.unwrap();
    handle_c.shutdown().await.unwrap();
}

/// add_persistent_peer returns PeerIdRequired when the address has no PeerId.
#[tokio::test]
async fn add_persistent_peer_requires_peer_id() {
    init_logging();

    let keypair1 = Keypair::generate_ed25519();
    let base_port = 38200;

    let handle = spawn(
        NetworkIdentity::new(
            "node-1".to_string(),
            keypair1,
            Some("test-address-1".to_string()),
        ),
        make_config(base_port),
        malachitebft_metrics::SharedRegistry::global().with_moniker("node-1".to_string()),
    )
    .await
    .unwrap();

    let addr_without_peer_id: Multiaddr = "/ip4/127.0.0.1/udp/38201/quic-v1"
        .parse()
        .expect("valid multiaddr");

    let result = handle
        .add_persistent_peer(addr_without_peer_id.clone())
        .await
        .unwrap();
    assert_eq!(
        result,
        Err(PersistentPeerError::PeerIdRequired(addr_without_peer_id))
    );

    handle.shutdown().await.unwrap();
}

/// add_persistent_peer rejects same host:port with a different PeerId.
#[tokio::test]
async fn add_persistent_peer_rejects_ambiguous_transport_address() {
    init_logging();

    let keypair1 = Keypair::generate_ed25519();
    let peer_a = Keypair::generate_ed25519().public().to_peer_id();
    let peer_b = Keypair::generate_ed25519().public().to_peer_id();
    let base_port = 38210;

    let mut config = make_config(base_port);
    config.persistent_peers = vec![quic_multiaddr_with_peer_id(
        "127.0.0.1",
        base_port + 1,
        peer_a,
    )];

    let handle = spawn(
        NetworkIdentity::new(
            "node-1".to_string(),
            keypair1,
            Some("test-address-1".to_string()),
        ),
        config,
        malachitebft_metrics::SharedRegistry::global().with_moniker("node-1".to_string()),
    )
    .await
    .unwrap();

    let conflicting = quic_multiaddr_with_peer_id("127.0.0.1", base_port + 1, peer_b);
    let result = handle
        .add_persistent_peer(conflicting.clone())
        .await
        .unwrap();
    assert_eq!(
        result,
        Err(PersistentPeerError::AmbiguousTransportAddress(conflicting))
    );

    handle.shutdown().await.unwrap();
}

fn init_logging() {
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, FmtSubscriber};

    let filter = EnvFilter::builder()
        .parse("info,arc_malachitebft=debug,ractor=error")
        .unwrap_or_else(|_| EnvFilter::new("info"));

    let builder = FmtSubscriber::builder()
        .with_target(false)
        .with_env_filter(filter)
        .with_writer(std::io::stdout)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .with_thread_ids(false);

    let _ = builder.finish().try_init();
}
