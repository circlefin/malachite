//! Real-swarm tests that `persistent_peers_only` holds against a peer that never
//! identifies.
//!
//! rust-libp2p does not run identify before other protocols, so a peer can open a
//! connection and go straight to broadcast without ever identifying. The peer below
//! speaks only the broadcast protocol: it subscribes to the Sync channel and, once
//! it sees the node's subscription, pushes a frame on it, the way a sync status
//! message would arrive.

use std::time::Duration;

use arc_malachitebft_network::handle::Handle;
use arc_malachitebft_network::{
    spawn, Bytes, Channel, ChannelNames, Config, DiscoveryConfig, Event, GossipSubConfig, Keypair,
    Multiaddr, NetworkIdentity, PeerId, PeerIdExt, ProtocolNames, PubSubProtocol,
    TransportProtocol,
};
use libp2p::futures::StreamExt;
use libp2p::swarm::SwarmEvent;
use libp2p::{noise, tcp, yamux, Swarm, SwarmBuilder};
use libp2p_broadcast as broadcast;
use malachitebft_metrics::SharedRegistry;
use malachitebft_sync::RawMessage;

/// Kept well above the test window so the connection never closes from an idle
/// timeout: a close is always the node rejecting the peer.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Upper bound for the node to close the connection.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to keep watching the node's events after the close, so a frame that
/// was already in flight still gets caught.
const GRACE: Duration = Duration::from_millis(500);

fn node_config(persistent_peers: Vec<Multiaddr>) -> Config {
    Config {
        listen_addr: "/ip4/127.0.0.1/tcp/0".parse().unwrap(),
        persistent_peers,
        persistent_peers_only: true,
        discovery: DiscoveryConfig {
            enabled: false,
            persistent_peers_only: true,
            ..Default::default()
        },
        idle_connection_timeout: IDLE_TIMEOUT,
        transport: TransportProtocol::Tcp,
        gossipsub: GossipSubConfig::default(),
        pubsub_protocol: PubSubProtocol::default(),
        channel_names: ChannelNames::default(),
        rpc_max_size: 10 * 1024 * 1024,
        pubsub_max_size: 4 * 1024 * 1024,
        pubsub_max_size_per_topic: Default::default(),
        sync_request_timeout: Duration::from_secs(10),
        sync_max_request_size: 1024 * 1024,
        sync_parallel_requests: 5,
        enable_consensus: true,
        enable_sync: true,
        protocol_names: ProtocolNames::default(),
    }
}

/// A peer with no identify behaviour at all, only broadcast.
fn build_unidentified_peer() -> Swarm<broadcast::Behaviour> {
    SwarmBuilder::with_new_identity()
        .with_tokio()
        .with_tcp(
            tcp::Config::default(),
            noise::Config::new,
            yamux::Config::default,
        )
        .expect("tcp transport")
        .with_behaviour(|_| broadcast::Behaviour::new(broadcast::Config::default()))
        .expect("behaviour")
        .with_swarm_config(|c| c.with_idle_connection_timeout(IDLE_TIMEOUT))
        .build()
}

/// Whether the event carries something the peer sent.
fn is_from(event: &Event, peer: PeerId) -> bool {
    match event {
        Event::ConsensusMessage(_, from, _, _) | Event::LivenessMessage(_, from, _) => {
            *from == peer
        }
        Event::PeerConnected(from)
        | Event::PeerSubscribed(from, _)
        | Event::PeerUnsubscribed(from, _) => *from == peer,
        Event::Sync(
            RawMessage::Request { peer: from, .. } | RawMessage::Response { peer: from, .. },
        ) => *from == peer,
        _ => false,
    }
}

/// What the peer saw of the connection, and what reached the node's engine from it.
struct Outcome {
    connected: bool,
    closed: bool,
    delivered: Vec<String>,
}

/// Spawn a node with `config` and wait for its listen address.
async fn spawn_node(moniker: &str, keypair: Keypair, config: Config) -> (Handle, Multiaddr) {
    let mut node = spawn(
        NetworkIdentity::new(moniker.to_string(), keypair, None),
        config,
        SharedRegistry::global().with_moniker(moniker.to_string()),
    )
    .await
    .expect("spawn node");

    let node_addr = tokio::time::timeout(CLOSE_TIMEOUT, async {
        loop {
            if let Some(Event::Listening(addr)) = node.recv().await {
                return addr;
            }
        }
    })
    .await
    .expect("node listens");

    (node, node_addr)
}

/// Connect a peer that never identifies to a node configured with
/// `persistent_peers`, and run until the node closes the connection.
async fn connect_unidentified_peer(moniker: &str, persistent_peers: Vec<Multiaddr>) -> Outcome {
    let (mut node, node_addr) = spawn_node(
        moniker,
        Keypair::generate_ed25519(),
        node_config(persistent_peers),
    )
    .await;
    let node_id = node.peer_id().to_libp2p();

    let names = ChannelNames::default();
    let topic = Channel::Sync.to_broadcast_topic(&names);

    let mut peer = build_unidentified_peer();
    let peer_id = PeerId::from_libp2p(peer.local_peer_id());
    peer.behaviour_mut().subscribe(topic);
    peer.dial(node_addr).expect("dial node");

    let mut outcome = Outcome {
        connected: false,
        closed: false,
        delivered: Vec::new(),
    };

    let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
        loop {
            tokio::select! {
                event = peer.select_next_some() => match event {
                    SwarmEvent::ConnectionEstablished { peer_id, .. } if peer_id == node_id => {
                        outcome.connected = true;
                    }
                    // Broadcast only reaches peers subscribed to the topic, so the
                    // frame goes out once the node's subscription has arrived.
                    SwarmEvent::Behaviour(broadcast::Event::Subscribed(from, t))
                        if from == node_id && t == topic =>
                    {
                        peer.behaviour_mut()
                            .broadcast(topic, Bytes::from_static(b"status"))
                            .expect("status payload fits the default limit");
                    }
                    SwarmEvent::ConnectionClosed { peer_id, num_established: 0, .. }
                        if peer_id == node_id =>
                    {
                        outcome.closed = true;
                        break;
                    }
                    _ => {}
                },
                Some(event) = node.recv() => {
                    if is_from(&event, peer_id) {
                        outcome.delivered.push(format!("{event:?}"));
                    }
                }
            }
        }
    })
    .await;

    // Frames already in flight when the connection closed must not surface late.
    let _ = tokio::time::timeout(GRACE, async {
        while let Some(event) = node.recv().await {
            if is_from(&event, peer_id) {
                outcome.delivered.push(format!("{event:?}"));
            }
        }
    })
    .await;

    node.shutdown().await.unwrap();

    outcome
}

/// The node closes the connection as it opens, before the peer can send a frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unidentified_peer_outside_persistent_list_is_disconnected() {
    let outcome = connect_unidentified_peer("node-ppo-unidentified-rejected", vec![]).await;

    assert!(
        outcome.connected,
        "the peer reaches the node at the transport level"
    );
    assert!(
        outcome.closed,
        "the node must close a connection from a peer outside the persistent list, \
         even though it never identifies"
    );
    assert!(
        outcome.delivered.is_empty(),
        "nothing the unidentified peer sent may reach the engine: {:?}",
        outcome.delivered
    );
}
