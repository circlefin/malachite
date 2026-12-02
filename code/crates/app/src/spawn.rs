//! Utility functions for spawning the actor system and connecting it to the application.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use eyre::{eyre, Result};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::Span;

use malachitebft_engine::consensus::{Consensus, ConsensusCodec, ConsensusParams, ConsensusRef};
use malachitebft_engine::host::HostRef;
use malachitebft_engine::network::{Network, NetworkRef};
use malachitebft_engine::node::{Node, NodeRef};
use malachitebft_engine::sync::{Params as SyncParams, Sync, SyncCodec, SyncRef};
use malachitebft_engine::util::events::TxEvent;
use malachitebft_engine::util::value_admission::ValueAdmissionPublisher;
use malachitebft_engine::wal::{Wal, WalCodec, WalRef};
use malachitebft_network::{
    ChannelNames, Config as NetworkConfig, DiscoveryConfig, GossipSubConfig, NetworkIdentity,
};
use malachitebft_signing::{Signer, Verifier};
use malachitebft_sync as sync;

use crate::config::{ConsensusConfig, ValueSyncConfig};
use crate::metrics::{Metrics, SharedRegistry};
use crate::types::core::Context;
use crate::types::ValuePayload;

/// Spawn the [`Node`] supervisor.
///
/// Spawned **first**, before any children, so its [`NodeRef`] can be threaded
/// into actors that signal safety-critical failures (the WAL worker thread and
/// the Consensus actor). Children link to it after they are spawned.
///
/// Also returns the receiver for the Node's safety-hang state.
pub async fn spawn_node_actor(
    metrics: Metrics,
) -> Result<(NodeRef, JoinHandle<()>, watch::Receiver<Option<String>>)> {
    let node = Node::new(metrics, tracing::Span::current());
    let safety_hang = node.safety_hang_receiver();
    let (actor_ref, handle) = node.spawn().await?;
    Ok((actor_ref, handle, safety_hang))
}

pub async fn spawn_network_actor<Ctx, Codec>(
    consensus_cfg: &ConsensusConfig,
    value_sync_cfg: &ValueSyncConfig,
    identity: NetworkIdentity,
    registry: &SharedRegistry,
    codec: Codec,
) -> Result<NetworkRef<Ctx>>
where
    Ctx: Context,
    Codec: ConsensusCodec<Ctx>,
    Codec: SyncCodec<Ctx>,
{
    consensus_cfg
        .p2p
        .channel_names
        .validate()
        .map_err(|e| eyre!("Invalid P2P channel names: {e}"))?;

    let config = make_network_config(consensus_cfg, value_sync_cfg);

    Network::spawn(identity, config, registry.clone(), codec, Span::current())
        .await
        .map_err(Into::into)
}

#[allow(clippy::too_many_arguments)]
pub async fn spawn_consensus_actor<Ctx>(
    ctx: Ctx,
    address: Ctx::Address,
    cfg: ConsensusConfig,
    verifier: Box<dyn Verifier<Ctx>>,
    signer: Option<Box<dyn Signer<Ctx>>>,
    network: NetworkRef<Ctx>,
    host: HostRef<Ctx>,
    wal: WalRef<Ctx>,
    sync: Arc<OnceLock<SyncRef<Ctx>>>,
    metrics: Metrics,
    tx_event: TxEvent<Ctx>,
    value_admission: ValueAdmissionPublisher<Ctx>,
    node: NodeRef,
) -> Result<ConsensusRef<Ctx>>
where
    Ctx: Context,
{
    use crate::config;

    let value_payload = match cfg.value_payload {
        config::ValuePayload::ProposalOnly => ValuePayload::ProposalOnly,
        config::ValuePayload::ProposalAndParts => ValuePayload::ProposalAndParts,
    };

    let consensus_params = ConsensusParams {
        address,
        threshold_params: Default::default(),
        value_payload,
        enabled: cfg.enabled,
    };

    Consensus::spawn(
        ctx,
        consensus_params,
        cfg,
        verifier,
        signer,
        network,
        host,
        wal,
        sync,
        metrics,
        tx_event,
        value_admission,
        node,
        Span::current(),
    )
    .await
    .map_err(Into::into)
}

pub async fn spawn_wal_actor<Ctx, Codec>(
    ctx: &Ctx,
    codec: Codec,
    path: &Path,
    registry: &SharedRegistry,
    node: NodeRef,
) -> Result<WalRef<Ctx>>
where
    Ctx: Context,
    Codec: WalCodec<Ctx>,
{
    if !path.exists() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
    }

    Wal::spawn(
        ctx,
        codec,
        path.to_owned(),
        registry.clone(),
        Span::current(),
        node,
    )
    .await
    .map_err(Into::into)
}

pub async fn spawn_sync_actor<Ctx, Codec>(
    ctx: Ctx,
    network: NetworkRef<Ctx>,
    host: HostRef<Ctx>,
    consensus: ConsensusRef<Ctx>,
    sync_codec: Codec,
    config: &ValueSyncConfig,
    registry: &SharedRegistry,
) -> Result<Option<SyncRef<Ctx>>>
where
    Ctx: Context,
    Codec: SyncCodec<Ctx>,
{
    if !config.enabled {
        return Ok(None);
    }

    validate_value_sync_config(config)?;

    let params = SyncParams {
        status_update_interval: config.status_update_interval,
        request_timeout: config.request_timeout,
    };

    let sync_config = sync_config(config);

    let metrics = sync::Metrics::register(registry, params.status_update_interval);

    let actor_ref = Sync::spawn(
        ctx,
        network,
        host,
        consensus,
        params,
        sync_codec,
        sync_config,
        metrics,
        Span::current(),
    )
    .await?;

    Ok(Some(actor_ref))
}

/// Check that an enabled [`ValueSyncConfig`] describes a workable ValueSync setup.
fn validate_value_sync_config(config: &ValueSyncConfig) -> Result<()> {
    if config.request_timeout.is_zero() {
        return Err(eyre!("Value sync request_timeout cannot be zero"));
    }

    if config.max_request_size.as_u64() == 0 {
        return Err(eyre!("Value sync max_request_size cannot be zero"));
    }

    if config.parallel_requests == 0 {
        return Err(eyre!("Value sync parallel_requests cannot be zero"));
    }

    if config.batch_size == 0 {
        return Err(eyre!("Value sync batch size cannot be zero"));
    }

    if config.max_inbound_requests_per_window == 0 {
        return Err(eyre!(
            "Value sync max_inbound_requests_per_window cannot be zero"
        ));
    }

    if config.inbound_request_rate_limit_window.is_zero() {
        return Err(eyre!(
            "Value sync inbound_request_rate_limit_window cannot be zero"
        ));
    }

    if config.max_concurrent_inbound_requests == 0 && config.max_pending_inbound_requests > 0 {
        return Err(eyre!(
            "Value sync max_concurrent_inbound_requests cannot be zero \
             when max_pending_inbound_requests is non-zero"
        ));
    }

    if config.max_concurrent_inbound_requests == 0 && config.max_pending_inbound_requests == 0 {
        return Err(eyre!(
            "Value sync admission capacity is zero: \
             set max_concurrent_inbound_requests > 0 or disable value sync via `enabled = false`"
        ));
    }

    // `sync::State::new` divides window by burst to build the GCRA quota; if
    // the result rounds down to zero it panics. Fail fast with a clear error.
    let replenish_interval = config
        .inbound_request_rate_limit_window
        .checked_div(config.max_inbound_requests_per_window);
    if !matches!(replenish_interval, Some(interval) if !interval.is_zero()) {
        return Err(eyre!(
            "Value sync inbound_request_rate_limit_window is too small relative to \
             max_inbound_requests_per_window: derived replenish interval must be non-zero"
        ));
    }

    Ok(())
}

/// The one place where [`ValueSyncConfig`] becomes [`sync::Config`].
fn sync_config(config: &ValueSyncConfig) -> sync::Config {
    let scoring_strategy = match config.scoring_strategy {
        malachitebft_config::ScoringStrategy::Ema => sync::scoring::Strategy::Ema,
    };

    sync::Config {
        enabled: config.enabled,
        max_request_size: config.max_request_size.as_u64() as usize,
        max_response_size: config.max_response_size.as_u64() as usize,
        request_timeout: config.request_timeout,
        parallel_requests: config.parallel_requests,
        scoring_strategy,
        inactive_threshold: (!config.inactive_threshold.is_zero())
            .then_some(config.inactive_threshold),
        batch_size: config.batch_size,
        inbound_request_rate_limit_window: config.inbound_request_rate_limit_window,
        max_inbound_requests_per_window: config.max_inbound_requests_per_window,
        max_concurrent_inbound_requests: config.max_concurrent_inbound_requests,
        max_pending_inbound_requests: config.max_pending_inbound_requests,
    }
}

fn make_network_config(cfg: &ConsensusConfig, value_sync_cfg: &ValueSyncConfig) -> NetworkConfig {
    use malachitebft_config as config;
    use malachitebft_network as network;

    let sync_cfg = sync_config(value_sync_cfg);

    let topic_max_sizes = &cfg.p2p.pubsub_max_size_per_topic;

    NetworkConfig {
        listen_addr: cfg.p2p.listen_addr.clone(),
        persistent_peers: cfg.p2p.persistent_peers.clone(),
        persistent_peers_only: cfg.p2p.persistent_peers_only,
        discovery: DiscoveryConfig {
            enabled: cfg.p2p.discovery.enabled,
            persistent_peers_only: cfg.p2p.persistent_peers_only,
            bootstrap_protocol: match cfg.p2p.discovery.bootstrap_protocol {
                config::BootstrapProtocol::Kademlia => network::BootstrapProtocol::Kademlia,
                config::BootstrapProtocol::Full => network::BootstrapProtocol::Full,
            },
            selector: match cfg.p2p.discovery.selector {
                config::Selector::Kademlia => network::Selector::Kademlia,
                config::Selector::Random => network::Selector::Random,
                config::Selector::Score => network::Selector::Score,
            },
            num_outbound_peers: cfg.p2p.discovery.num_outbound_peers,
            num_inbound_peers: cfg.p2p.discovery.num_inbound_peers,
            max_connections_per_ip: cfg.p2p.discovery.max_connections_per_ip,
            ip_throttle_duration: cfg.p2p.discovery.ip_throttle_duration,
            max_connections_per_peer: cfg.p2p.discovery.max_connections_per_peer,
            ephemeral_connection_timeout: cfg.p2p.discovery.ephemeral_connection_timeout,
            dial_max_retries: cfg.p2p.discovery.dial_max_retries,
            request_max_retries: cfg.p2p.discovery.request_max_retries,
            connect_request_max_retries: cfg.p2p.discovery.connect_request_max_retries,
            max_peers_per_response: cfg.p2p.discovery.max_peers_per_response,
        },
        idle_connection_timeout: Duration::from_secs(15 * 60),
        transport: network::TransportProtocol::from_multiaddr(&cfg.p2p.listen_addr).unwrap_or_else(
            || {
                panic!(
                    "No valid transport protocol found in listen address: {}",
                    cfg.p2p.listen_addr
                )
            },
        ),
        pubsub_protocol: match cfg.p2p.protocol {
            config::PubSubProtocol::GossipSub(_) => network::PubSubProtocol::GossipSub,
            config::PubSubProtocol::Broadcast => network::PubSubProtocol::Broadcast,
        },
        gossipsub: match cfg.p2p.protocol {
            config::PubSubProtocol::GossipSub(config) => GossipSubConfig {
                mesh_n: config.mesh_n(),
                mesh_n_high: config.mesh_n_high(),
                mesh_n_low: config.mesh_n_low(),
                mesh_outbound_min: config.mesh_outbound_min(),
                enable_peer_scoring: config.enable_peer_scoring(),
                enable_explicit_peering: config.enable_explicit_peering(),
                enable_flood_publish: config.enable_flood_publish(),
            },
            config::PubSubProtocol::Broadcast => GossipSubConfig::default(),
        },
        channel_names: ChannelNames {
            consensus: cfg.p2p.channel_names.consensus.clone(),
            proposal_parts: cfg.p2p.channel_names.proposal_parts.clone(),
            sync: cfg.p2p.channel_names.sync.clone(),
            liveness: cfg.p2p.channel_names.liveness.clone(),
        },
        rpc_max_size: cfg.p2p.rpc_max_size.as_u64() as usize,
        pubsub_max_size: cfg.p2p.pubsub_max_size.as_u64() as usize,
        pubsub_max_size_per_topic: network::PubSubMaxSizePerTopic {
            consensus: topic_max_sizes
                .consensus
                .as_ref()
                .map(|size| size.as_u64() as usize),
            proposal_parts: topic_max_sizes
                .proposal_parts
                .as_ref()
                .map(|size| size.as_u64() as usize),
            liveness: topic_max_sizes
                .liveness
                .as_ref()
                .map(|size| size.as_u64() as usize),
        },
        sync_request_timeout: sync_cfg.request_timeout,
        sync_max_request_size: sync_cfg.max_request_size,
        sync_parallel_requests: sync_cfg.parallel_requests,
        enable_consensus: cfg.enabled,
        enable_sync: value_sync_cfg.enabled,
        protocol_names: network::ProtocolNames {
            consensus: cfg.p2p.protocol_names.consensus.clone(),
            discovery_kad: cfg.p2p.protocol_names.discovery_kad.clone(),
            discovery_regres: cfg.p2p.protocol_names.discovery_regres.clone(),
            sync: cfg.p2p.protocol_names.sync.clone(),
            validator_proof: cfg.p2p.protocol_names.validator_proof.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use malachitebft_config::DiscoveryConfig as SerdeDiscoveryConfig;
    use malachitebft_network::DiscoveryConfig as RuntimeDiscoveryConfig;

    use super::{
        make_network_config, validate_value_sync_config, ConsensusConfig, ValueSyncConfig,
    };

    /// The serde-deserialized default in `malachitebft-config` and the runtime
    /// default in `malachitebft-discovery` are defined independently. Pin them
    /// so a change in one without the other is caught immediately.
    #[test]
    fn ip_throttle_duration_default_matches_across_crates() {
        assert_eq!(
            RuntimeDiscoveryConfig::default().ip_throttle_duration,
            SerdeDiscoveryConfig::default().ip_throttle_duration,
        );
    }

    #[test]
    fn network_config_maps_pubsub_payload_limits() {
        let mut config = ConsensusConfig::default();
        config.p2p.listen_addr = "/ip4/127.0.0.1/tcp/0".parse().unwrap();
        config.p2p.pubsub_max_size_per_topic.proposal_parts = Some("130 KiB".parse().unwrap());

        let network_config = make_network_config(&config, &ValueSyncConfig::default());

        assert_eq!(
            network_config.pubsub_max_size_per_topic.proposal_parts,
            Some(130 * 1024)
        );
        assert_eq!(network_config.pubsub_max_size_per_topic.consensus, None);
        assert_eq!(network_config.pubsub_max_size_per_topic.liveness, None);
    }

    /// The checks short-circuit in order, so each rejection test asserts on the
    /// message to pin down which limit it tripped.
    fn rejection_of(config: &ValueSyncConfig) -> String {
        validate_value_sync_config(config)
            .expect_err("expected the configuration to be rejected")
            .to_string()
    }

    #[test]
    fn default_value_sync_config_is_accepted() {
        assert!(validate_value_sync_config(&ValueSyncConfig::default()).is_ok());
    }

    #[test]
    fn zero_request_timeout_is_rejected() {
        let config = ValueSyncConfig {
            request_timeout: Duration::ZERO,
            ..Default::default()
        };

        assert!(rejection_of(&config).contains("request_timeout cannot be zero"));
    }

    #[test]
    fn zero_max_request_size_is_rejected() {
        let config = ValueSyncConfig {
            max_request_size: Default::default(),
            ..Default::default()
        };

        assert!(rejection_of(&config).contains("max_request_size cannot be zero"));
    }

    #[test]
    fn zero_parallel_requests_is_rejected() {
        let config = ValueSyncConfig {
            parallel_requests: 0,
            ..Default::default()
        };

        assert!(rejection_of(&config).contains("parallel_requests cannot be zero"));
    }

    #[test]
    fn one_parallel_request_is_accepted() {
        let config = ValueSyncConfig {
            parallel_requests: 1,
            ..Default::default()
        };

        assert!(validate_value_sync_config(&config).is_ok());
    }

    #[test]
    fn zero_batch_size_is_rejected() {
        let config = ValueSyncConfig {
            batch_size: 0,
            ..Default::default()
        };

        assert!(rejection_of(&config).contains("batch size cannot be zero"));
    }

    #[test]
    fn zero_max_inbound_requests_per_window_is_rejected() {
        let config = ValueSyncConfig {
            max_inbound_requests_per_window: 0,
            ..Default::default()
        };

        assert!(rejection_of(&config).contains("max_inbound_requests_per_window cannot be zero"));
    }

    #[test]
    fn zero_inbound_request_rate_limit_window_is_rejected() {
        let config = ValueSyncConfig {
            inbound_request_rate_limit_window: Duration::ZERO,
            ..Default::default()
        };

        assert!(rejection_of(&config).contains("inbound_request_rate_limit_window cannot be zero"));
    }

    #[test]
    fn zero_concurrent_inbound_requests_is_rejected_with_pending_capacity() {
        let config = ValueSyncConfig {
            max_concurrent_inbound_requests: 0,
            max_pending_inbound_requests: 1,
            ..Default::default()
        };

        assert!(rejection_of(&config).contains("max_concurrent_inbound_requests cannot be zero"));
    }

    #[test]
    fn zero_admission_capacity_is_rejected() {
        let config = ValueSyncConfig {
            max_concurrent_inbound_requests: 0,
            max_pending_inbound_requests: 0,
            ..Default::default()
        };

        assert!(rejection_of(&config).contains("admission capacity is zero"));
    }

    #[test]
    fn rate_limit_window_smaller_than_its_burst_is_rejected() {
        let config = ValueSyncConfig {
            inbound_request_rate_limit_window: Duration::from_nanos(1),
            max_inbound_requests_per_window: 2,
            ..Default::default()
        };

        assert!(rejection_of(&config).contains("derived replenish interval must be non-zero"));
    }
}
