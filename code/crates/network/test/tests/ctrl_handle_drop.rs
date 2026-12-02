use std::time::Duration;

use arc_malachitebft_discovery_test::tcp_multiaddr_with_peer_id;
use malachitebft_config::TransportProtocol;
use malachitebft_metrics::SharedRegistry;
use malachitebft_network::handle::RecvHandle;
use malachitebft_network::{
    spawn, ChannelNames, Config, DiscoveryConfig, Event, GossipSubConfig, Keypair, Multiaddr,
    NetworkIdentity, PeerId, ProtocolNames, PubSubMaxSizePerTopic, PubSubProtocol,
};
use rand::Rng;
use tokio::time::timeout;

fn make_config(port: u16, persistent_peers: Vec<Multiaddr>) -> Config {
    Config {
        listen_addr: TransportProtocol::Tcp.multiaddr("127.0.0.1", port as usize),
        persistent_peers,
        persistent_peers_only: false,
        discovery: DiscoveryConfig {
            enabled: false,
            ..Default::default()
        },
        idle_connection_timeout: Duration::from_secs(60),
        transport: malachitebft_network::TransportProtocol::Tcp,
        gossipsub: GossipSubConfig::default(),
        pubsub_protocol: PubSubProtocol::GossipSub,
        channel_names: ChannelNames::default(),
        rpc_max_size: 10 * 1024 * 1024,
        pubsub_max_size: 4 * 1024 * 1024,
        pubsub_max_size_per_topic: PubSubMaxSizePerTopic::default(),
        sync_request_timeout: Duration::from_secs(10),
        sync_max_request_size: 1024 * 1024,
        sync_parallel_requests: 5,
        enable_consensus: true,
        enable_sync: false,
        protocol_names: ProtocolNames::default(),
    }
}

async fn wait_for_event(
    handle: &mut RecvHandle,
    what: &str,
    mut matches: impl FnMut(&Event) -> bool,
) {
    timeout(Duration::from_secs(10), async {
        loop {
            match handle.recv().await {
                Some(event) if matches(&event) => return,
                Some(_) => {}
                None => panic!("network stopped while waiting for {what}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

/// When every control handle of a network is gone, the swarm stops:
/// its peers see the connection close and its event channel ends.
#[tokio::test]
async fn swarm_stops_when_control_handle_is_dropped() {
    let base_port: u16 = rand::thread_rng().gen_range(30_000..50_000);
    let (port_a, port_b) = (base_port, base_port + 1);

    let keypair_a = Keypair::generate_ed25519();
    let addr_a = tcp_multiaddr_with_peer_id(port_a as usize, keypair_a.public().to_peer_id());

    let moniker_a = format!("ctrl-drop-a-{base_port}");
    let handle_a = spawn(
        NetworkIdentity::new(moniker_a.clone(), keypair_a, None),
        make_config(port_a, vec![]),
        SharedRegistry::global().with_moniker(moniker_a),
    )
    .await
    .unwrap();

    let moniker_b = format!("ctrl-drop-b-{base_port}");
    let handle_b = spawn(
        NetworkIdentity::new(moniker_b.clone(), Keypair::generate_ed25519(), None),
        make_config(port_b, vec![addr_a]),
        SharedRegistry::global().with_moniker(moniker_b),
    )
    .await
    .unwrap();

    let peer_a: PeerId = handle_a.peer_id();
    let peer_b: PeerId = handle_b.peer_id();
    let (mut recv_a, ctrl_a) = handle_a.split();
    let (mut recv_b, ctrl_b) = handle_b.split();

    wait_for_event(
        &mut recv_a,
        "B to connect",
        |e| matches!(e, Event::PeerConnected(p) if *p == peer_b),
    )
    .await;
    wait_for_event(
        &mut recv_b,
        "A to connect",
        |e| matches!(e, Event::PeerConnected(p) if *p == peer_a),
    )
    .await;

    // Drop A's control handle without a shutdown request.
    drop(ctrl_a);

    wait_for_event(
        &mut recv_b,
        "A to disconnect",
        |e| matches!(e, Event::PeerDisconnected(p) if *p == peer_a),
    )
    .await;

    timeout(Duration::from_secs(10), async {
        while recv_a.recv().await.is_some() {}
    })
    .await
    .expect("event channel of A must close after its swarm stops");

    ctrl_b.wait_shutdown().await.unwrap();
}
