use std::time::Duration;

use arc_malachitebft_network::behaviour::Behaviour;
use arc_malachitebft_network::pubsub;
use arc_malachitebft_network::{
    Channel, ChannelNames, Config, DiscoveryConfig, GossipSubConfig, Keypair, Multiaddr,
    NetworkIdentity, ProtocolNames, PubSubProtocol, TransportProtocol,
};
use bytes::Bytes;
use libp2p::{noise, tcp, yamux, Swarm, SwarmBuilder};
use libp2p_broadcast as broadcast;
use malachitebft_metrics::Registry;

fn broadcast_config(pubsub_max_size: usize) -> Config {
    Config {
        listen_addr: Multiaddr::empty(),
        persistent_peers: vec![],
        persistent_peers_only: false,
        discovery: DiscoveryConfig {
            enabled: false,
            ..Default::default()
        },
        idle_connection_timeout: Duration::from_secs(60),
        transport: TransportProtocol::Tcp,
        gossipsub: GossipSubConfig::default(),
        pubsub_protocol: PubSubProtocol::Broadcast,
        channel_names: ChannelNames::default(),
        rpc_max_size: 10 * 1024 * 1024,
        pubsub_max_size,
        pubsub_max_size_per_topic: Default::default(),
        sync_request_timeout: Duration::from_secs(10),
        sync_max_request_size: 1024 * 1024,
        sync_parallel_requests: 5,
        enable_consensus: true,
        enable_sync: false,
        protocol_names: ProtocolNames::default(),
    }
}

fn build_swarm(config: &Config) -> Swarm<Behaviour> {
    let identity = NetworkIdentity::new("node".to_string(), Keypair::generate_ed25519(), None);
    let behaviour = Behaviour::new_with_metrics(config, &identity, &mut Registry::default())
        .expect("behaviour");

    SwarmBuilder::with_existing_identity(identity.keypair.clone())
        .with_tokio()
        .with_tcp(
            tcp::Config::new(),
            noise::Config::new,
            yamux::Config::default,
        )
        .expect("tcp transport")
        .with_behaviour(|_| behaviour)
        .expect("behaviour")
        .build()
}

#[tokio::test]
async fn broadcast_publish_returns_the_transport_error_over_the_payload_limit() {
    let config = broadcast_config(1024);
    let mut swarm = build_swarm(&config);

    let mut publish = |size: usize| {
        pubsub::publish(
            &mut swarm,
            PubSubProtocol::Broadcast,
            Channel::Consensus,
            &config.channel_names,
            Bytes::from(vec![0; size]),
            usize::MAX,
        )
    };

    publish(1024).expect("a payload at the limit is published");
    let error = publish(1025).expect_err("a payload over the limit is refused");
    assert_eq!(
        error.downcast_ref::<broadcast::BroadcastError>(),
        Some(&broadcast::BroadcastError::PayloadTooLarge {
            size: 1025,
            max_size: 1024,
        }),
        "the broadcast transport reports the refused payload"
    );
}
