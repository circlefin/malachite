//! Builder pattern for constructing the consensus engine with optional custom actors.
//!
//! This module provides a type-safe builder that uses const generics to track
//! at compile-time which actors have been configured. The `build()` method is
//! only available when all required actors have been configured.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use eyre::Result;
use tokio::sync::mpsc::{self, Sender};

use malachitebft_app::types::codec::HasEncodedLen;
use malachitebft_engine::network::{NetworkIdentity, NetworkRef};
use malachitebft_engine::sync::SyncRef;
use malachitebft_engine::util::events::TxEvent;
use malachitebft_engine::util::value_admission::ValueAdmissionPublisher;
use malachitebft_engine::wal::WalRef;
use malachitebft_signing::{Signer, Verifier};

use crate::app::config::NodeConfig;
use crate::app::metrics::{Metrics, SharedRegistry};
use crate::app::spawn::{
    spawn_consensus_actor, spawn_node_actor, spawn_sync_actor, spawn_wal_actor,
};
use crate::app::types::codec;
use crate::app::types::core::Context;
use crate::msgs::NetworkMsg;
use crate::spawn::{spawn_host_actor, spawn_network_actor};
use crate::{Channels, EngineHandle};

pub enum NoCodec {}

impl<T> codec::Codec<T> for NoCodec {
    type Error = std::convert::Infallible;

    fn decode(&self, _: bytes::Bytes) -> std::result::Result<T, Self::Error> {
        unreachable!()
    }

    fn encode(&self, _: &T) -> std::result::Result<bytes::Bytes, Self::Error> {
        unreachable!()
    }
}

impl<T> HasEncodedLen<T> for NoCodec {
    fn encoded_len(&self, _: &T) -> Result<usize, Self::Error> {
        unreachable!()
    }
}

/// Context for spawning the WAL actor.
pub struct WalContext<Codec> {
    pub path: PathBuf,
    pub codec: Codec,
}

impl<Codec> WalContext<Codec> {
    pub fn new(path: PathBuf, codec: Codec) -> Self {
        Self { path, codec }
    }
}

/// Context for spawning the Network actor.
pub struct NetworkContext<Codec> {
    pub identity: NetworkIdentity,
    pub codec: Codec,
}

impl<Codec> NetworkContext<Codec> {
    pub fn new(identity: NetworkIdentity, codec: Codec) -> Self {
        Self { identity, codec }
    }
}

/// Context for spawning the Consensus actor.
pub struct ConsensusContext<Ctx: Context> {
    pub address: Ctx::Address,
    pub verifier: Box<dyn Verifier<Ctx>>,
    pub signer: Option<Box<dyn Signer<Ctx>>>,
}

impl<Ctx: Context> ConsensusContext<Ctx> {
    /// Create a consensus context for a validator node (has both verifier and signer).
    pub fn new_validator(
        address: Ctx::Address,
        verifier: Box<dyn Verifier<Ctx>>,
        signer: Box<dyn Signer<Ctx>>,
    ) -> Self {
        Self {
            address,
            verifier,
            signer: Some(signer),
        }
    }

    /// Create a consensus context for a full (non-validator) node (verifier only).
    pub fn new_full_node(address: Ctx::Address, verifier: Box<dyn Verifier<Ctx>>) -> Self {
        Self {
            address,
            verifier,
            signer: None,
        }
    }
}

/// Context for spawning the Sync actor.
pub struct SyncContext<Codec> {
    pub codec: Codec,
}

impl<Codec> SyncContext<Codec> {
    pub fn new(codec: Codec) -> Self {
        Self { codec }
    }
}

/// Context for request channels.
pub struct RequestContext {
    pub channel_size: usize,
}

impl RequestContext {
    pub fn new(channel_size: usize) -> Self {
        Self { channel_size }
    }
}

/// Builder for the WAL actor - either default or custom.
pub enum WalBuilder<Ctx: Context, Codec> {
    /// Use the default WAL actor with the given context.
    Default(WalContext<Codec>),
    /// Use a custom WAL actor reference.
    Custom(WalRef<Ctx>),
}

/// Builder for the Network actor - either default or custom.
#[allow(clippy::large_enum_variant)]
pub enum NetworkBuilder<Ctx: Context, Codec> {
    /// Use the default Network actor with the given context.
    Default(NetworkContext<Codec>),
    /// Use a custom Network actor reference and message sender.
    Custom((NetworkRef<Ctx>, Sender<NetworkMsg<Ctx>>)),
}

/// Builder for the Sync actor - either default, custom, or disabled.
pub enum SyncBuilder<Ctx: Context, Codec> {
    /// Use the default Sync actor with the given context.
    Default(SyncContext<Codec>),
    /// Use a custom Sync actor reference, or `None` to disable sync.
    Custom(Option<SyncRef<Ctx>>),
}

/// Builder for the Consensus actor.
pub enum ConsensusBuilder<Ctx: Context> {
    /// Use the default Consensus actor with the given context.
    Default(ConsensusContext<Ctx>),
}

/// Builder for request channels.
pub enum RequestBuilder {
    /// Use the default request channel configuration.
    Default(RequestContext),
}

/// Builder for constructing the consensus engine with optional custom actors.
///
/// This builder uses const generics to track at compile-time which actors have been
/// configured. The `build()` method is only available when all required actors
/// (WAL, Network, Sync, Consensus, Request) have been configured.
///
/// This builder allows you to:
/// - Use all default actors (simplest case)
/// - Replace specific actors with custom implementations
/// - Mix and match default and custom actors
///
/// # Example: All defaults
/// ```rust,ignore
/// // Sign the validator proof (ADR-006) and build the network identity
/// let proof = signer.sign_validator_proof(public_key_bytes, peer_id_bytes).await?;
/// let proof_bytes = codec.encode(&proof)?;
/// let identity = NetworkIdentity::new_validator(moniker, keypair, address, proof_bytes);
///
/// let (channels, handle) = EngineBuilder::new(ctx, config)
///     .with_default_wal(WalContext::new(path, codec))
///     .with_default_network(NetworkContext::new(identity, codec))
///     .with_default_sync(SyncContext::new(sync_codec))
///     .with_default_consensus(ConsensusContext::new_validator(address, verifier, signer))
///     .with_default_request(RequestContext::new(100))
///     .build()
///     .await?;
/// ```
///
/// # Example: Full (non-validator) node
/// ```rust,ignore
/// let (channels, handle) = EngineBuilder::new(ctx, config)
///     .with_default_wal(WalContext::new(path, codec))
///     .with_default_network(NetworkContext::new(identity, codec))
///     .with_default_sync(SyncContext::new(sync_codec))
///     .with_default_consensus(ConsensusContext::new_full_node(address, verifier))
///     .with_default_request(RequestContext::new(100))
///     .build()
///     .await?;
/// ```
///
/// # Example: Custom network actor
/// ```rust,ignore
/// let (network_ref, tx_network) = spawn_custom_network_actor().await?;
///
/// let (channels, handle) = EngineBuilder::new(ctx, config)
///     .with_default_wal(WalContext::new(path, codec))
///     .with_custom_network(network_ref, tx_network)
///     .with_default_sync(SyncContext::new(sync_codec))
///     .with_default_consensus(ConsensusContext::new_validator(address, verifier, signer))
///     .with_default_request(RequestContext::new(100))
///     .build()
///     .await?;
/// ```
pub struct EngineBuilder<
    Ctx,
    Config,
    WalCodec,
    NetCodec,
    SyncCodec,
    const HAS_WAL: bool = false,
    const HAS_NETWORK: bool = false,
    const HAS_SYNC: bool = false,
    const HAS_CONSENSUS: bool = false,
    const HAS_REQUEST: bool = false,
> where
    Ctx: Context,
{
    // Required context parameters
    ctx: Ctx,
    config: Config,

    // Actor builders (stored as enums that hold either default context or custom actor)
    wal: Option<WalBuilder<Ctx, WalCodec>>,
    network: Option<NetworkBuilder<Ctx, NetCodec>>,
    sync: Option<SyncBuilder<Ctx, SyncCodec>>,
    consensus: Option<ConsensusBuilder<Ctx>>,
    request: Option<RequestBuilder>,
}

// Implementation for creating a new builder (all flags start as false, codec types default to NoCodec)
impl<Ctx, Config> EngineBuilder<Ctx, Config, NoCodec, NoCodec, NoCodec>
where
    Ctx: Context,
{
    /// Create a new engine builder with the required context and configuration.
    ///
    /// All actor configurations start unconfigured. You must configure all required
    /// actors (WAL, Network, Sync, Consensus, Request) before `build()` becomes available.
    ///
    /// The codec type parameters default to `NoCodec` and will be inferred based on
    /// the methods used to configure each actor:
    /// - `with_default_*` methods will set the codec type based on the context provided
    /// - `with_custom_*` methods keep the codec type as `NoCodec`
    pub fn new(ctx: Ctx, config: Config) -> Self {
        Self {
            ctx,
            config,
            wal: None,
            network: None,
            sync: None,
            consensus: None,
            request: None,
        }
    }
}

// Implementation for configuration methods (available on any builder state)
impl<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        SyncCodec,
        const HAS_WAL: bool,
        const HAS_NETWORK: bool,
        const HAS_SYNC: bool,
        const HAS_CONSENSUS: bool,
        const HAS_REQUEST: bool,
    >
    EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        SyncCodec,
        HAS_WAL,
        HAS_NETWORK,
        HAS_SYNC,
        HAS_CONSENSUS,
        HAS_REQUEST,
    >
where
    Ctx: Context,
{
    /// Use the default Consensus actor with the given context.
    #[must_use]
    pub fn with_default_consensus(
        self,
        context: ConsensusContext<Ctx>,
    ) -> EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        SyncCodec,
        HAS_WAL,
        HAS_NETWORK,
        HAS_SYNC,
        true,
        HAS_REQUEST,
    > {
        EngineBuilder {
            ctx: self.ctx,
            config: self.config,
            wal: self.wal,
            network: self.network,
            sync: self.sync,
            consensus: Some(ConsensusBuilder::Default(context)),
            request: self.request,
        }
    }

    /// Use the default request channel configuration.
    #[must_use]
    pub fn with_default_request(
        self,
        context: RequestContext,
    ) -> EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        SyncCodec,
        HAS_WAL,
        HAS_NETWORK,
        HAS_SYNC,
        HAS_CONSENSUS,
        true,
    > {
        EngineBuilder {
            ctx: self.ctx,
            config: self.config,
            wal: self.wal,
            network: self.network,
            sync: self.sync,
            consensus: self.consensus,
            request: Some(RequestBuilder::Default(context)),
        }
    }
}

// Implementation for default WAL actor (allows changing the WalCodec type)
impl<
        Ctx,
        Config,
        NetCodec,
        SyncCodec,
        const HAS_NETWORK: bool,
        const HAS_SYNC: bool,
        const HAS_CONSENSUS: bool,
        const HAS_REQUEST: bool,
    >
    EngineBuilder<
        Ctx,
        Config,
        NoCodec,
        NetCodec,
        SyncCodec,
        false,
        HAS_NETWORK,
        HAS_SYNC,
        HAS_CONSENSUS,
        HAS_REQUEST,
    >
where
    Ctx: Context,
{
    /// Use the default WAL actor with the given context.
    #[must_use]
    pub fn with_default_wal<WalCodec>(
        self,
        context: WalContext<WalCodec>,
    ) -> EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        SyncCodec,
        true,
        HAS_NETWORK,
        HAS_SYNC,
        HAS_CONSENSUS,
        HAS_REQUEST,
    > {
        EngineBuilder {
            ctx: self.ctx,
            config: self.config,
            wal: Some(WalBuilder::Default(context)),
            network: self.network,
            sync: self.sync,
            consensus: self.consensus,
            request: self.request,
        }
    }
}

// Implementation for default Network actor (allows changing the NetCodec type)
impl<
        Ctx,
        Config,
        WalCodec,
        SyncCodec,
        const HAS_WAL: bool,
        const HAS_SYNC: bool,
        const HAS_CONSENSUS: bool,
        const HAS_REQUEST: bool,
    >
    EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NoCodec,
        SyncCodec,
        HAS_WAL,
        false,
        HAS_SYNC,
        HAS_CONSENSUS,
        HAS_REQUEST,
    >
where
    Ctx: Context,
{
    /// Use the default Network actor with the given context.
    #[must_use]
    pub fn with_default_network<NetCodec>(
        self,
        context: NetworkContext<NetCodec>,
    ) -> EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        SyncCodec,
        HAS_WAL,
        true,
        HAS_SYNC,
        HAS_CONSENSUS,
        HAS_REQUEST,
    > {
        EngineBuilder {
            ctx: self.ctx,
            config: self.config,
            wal: self.wal,
            network: Some(NetworkBuilder::Default(context)),
            sync: self.sync,
            consensus: self.consensus,
            request: self.request,
        }
    }
}

// Implementation for default Sync actor (allows changing the SyncCodec type)
impl<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        const HAS_WAL: bool,
        const HAS_NETWORK: bool,
        const HAS_CONSENSUS: bool,
        const HAS_REQUEST: bool,
    >
    EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        NoCodec,
        HAS_WAL,
        HAS_NETWORK,
        false,
        HAS_CONSENSUS,
        HAS_REQUEST,
    >
where
    Ctx: Context,
{
    /// Use the default Sync actor with the given context.
    #[must_use]
    pub fn with_default_sync<SyncCodec>(
        self,
        context: SyncContext<SyncCodec>,
    ) -> EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        SyncCodec,
        HAS_WAL,
        HAS_NETWORK,
        true,
        HAS_CONSENSUS,
        HAS_REQUEST,
    > {
        EngineBuilder {
            ctx: self.ctx,
            config: self.config,
            wal: self.wal,
            network: self.network,
            sync: Some(SyncBuilder::Default(context)),
            consensus: self.consensus,
            request: self.request,
        }
    }
}

// Implementation for custom WAL actor
impl<
        Ctx,
        Config,
        NetCodec,
        SyncCodec,
        const HAS_NETWORK: bool,
        const HAS_SYNC: bool,
        const HAS_CONSENSUS: bool,
        const HAS_REQUEST: bool,
    >
    EngineBuilder<
        Ctx,
        Config,
        NoCodec,
        NetCodec,
        SyncCodec,
        false,
        HAS_NETWORK,
        HAS_SYNC,
        HAS_CONSENSUS,
        HAS_REQUEST,
    >
where
    Ctx: Context,
{
    /// Use a custom WAL actor reference.
    #[must_use]
    pub fn with_custom_wal(
        self,
        wal_ref: WalRef<Ctx>,
    ) -> EngineBuilder<
        Ctx,
        Config,
        NoCodec,
        NetCodec,
        SyncCodec,
        true,
        HAS_NETWORK,
        HAS_SYNC,
        HAS_CONSENSUS,
        HAS_REQUEST,
    > {
        EngineBuilder {
            ctx: self.ctx,
            config: self.config,
            wal: Some(WalBuilder::Custom(wal_ref)),
            network: self.network,
            sync: self.sync,
            consensus: self.consensus,
            request: self.request,
        }
    }
}

// Implementation for custom Network actor
impl<
        Ctx,
        Config,
        WalCodec,
        SyncCodec,
        const HAS_WAL: bool,
        const HAS_SYNC: bool,
        const HAS_CONSENSUS: bool,
        const HAS_REQUEST: bool,
    >
    EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NoCodec,
        SyncCodec,
        HAS_WAL,
        false,
        HAS_SYNC,
        HAS_CONSENSUS,
        HAS_REQUEST,
    >
where
    Ctx: Context,
{
    /// Use a custom Network actor reference and message sender.
    #[must_use]
    pub fn with_custom_network(
        self,
        network_ref: NetworkRef<Ctx>,
        tx_network: Sender<NetworkMsg<Ctx>>,
    ) -> EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NoCodec,
        SyncCodec,
        HAS_WAL,
        true,
        HAS_SYNC,
        HAS_CONSENSUS,
        HAS_REQUEST,
    > {
        EngineBuilder {
            ctx: self.ctx,
            config: self.config,
            wal: self.wal,
            network: Some(NetworkBuilder::Custom((network_ref, tx_network))),
            sync: self.sync,
            consensus: self.consensus,
            request: self.request,
        }
    }
}

// Implementation for custom Sync actor
impl<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        const HAS_WAL: bool,
        const HAS_NETWORK: bool,
        const HAS_CONSENSUS: bool,
        const HAS_REQUEST: bool,
    >
    EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        NoCodec,
        HAS_WAL,
        HAS_NETWORK,
        false,
        HAS_CONSENSUS,
        HAS_REQUEST,
    >
where
    Ctx: Context,
{
    /// Use a custom Sync actor reference.
    #[must_use]
    pub fn with_custom_sync(
        self,
        sync_ref: SyncRef<Ctx>,
    ) -> EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        NoCodec,
        HAS_WAL,
        HAS_NETWORK,
        true,
        HAS_CONSENSUS,
        HAS_REQUEST,
    > {
        EngineBuilder {
            ctx: self.ctx,
            config: self.config,
            wal: self.wal,
            network: self.network,
            sync: Some(SyncBuilder::Custom(Some(sync_ref))),
            consensus: self.consensus,
            request: self.request,
        }
    }

    /// Disable the Sync actor.
    #[must_use]
    pub fn with_no_sync(
        self,
    ) -> EngineBuilder<
        Ctx,
        Config,
        WalCodec,
        NetCodec,
        NoCodec,
        HAS_WAL,
        HAS_NETWORK,
        true,
        HAS_CONSENSUS,
        HAS_REQUEST,
    > {
        EngineBuilder {
            ctx: self.ctx,
            config: self.config,
            wal: self.wal,
            network: self.network,
            sync: Some(SyncBuilder::Custom(None)),
            consensus: self.consensus,
            request: self.request,
        }
    }
}

// Implementation for build() - only available when ALL actors are configured
impl<Ctx, Config, WalCodec, NetCodec, SyncCodec>
    EngineBuilder<Ctx, Config, WalCodec, NetCodec, SyncCodec, true, true, true, true, true>
where
    Ctx: Context,
    Config: NodeConfig,
    WalCodec: codec::WalCodec<Ctx>,
    NetCodec: codec::ConsensusCodec<Ctx> + codec::SyncCodec<Ctx>,
    SyncCodec: codec::SyncCodec<Ctx>,
{
    /// Build and start the engine with the configured actors.
    ///
    /// This method is only available when all required actors have been configured:
    /// - WAL (via `with_wal_builder`)
    /// - Network (via `with_network_builder`)
    /// - Consensus (via `with_consensus_builder`)
    /// - Sync (via `with_sync_builder`)
    /// - Request (via `with_request_builder`)
    ///
    /// The build process will:
    /// 1. Spawn actors in dependency order (node → network → wal → host → consensus → sync)
    /// 2. Set up request handling tasks
    /// 3. Return channels for the application and the engine handle
    pub async fn build(self) -> Result<(Channels<Ctx>, EngineHandle)> {
        // SAFETY: All these unwrap() calls are safe because the const generic
        // constraints guarantee that all configurations are present.
        let RequestBuilder::Default(request_ctx) = self.request.unwrap();
        let ConsensusBuilder::Default(consensus_ctx) = self.consensus.unwrap();
        let wal_builder = self.wal.unwrap();
        let network_builder = self.network.unwrap();
        let sync_builder = self.sync.unwrap();

        // Move owned fields out of `self` so the inner `async move` block can
        // capture them without a partial borrow.
        let ctx = self.ctx;
        let config = self.config;

        // Set up metrics
        let registry = SharedRegistry::global().with_moniker(config.moniker());
        let metrics = Metrics::register(&registry);

        // 1. Node actor — spawned first so its NodeRef can be threaded into the
        //    WAL worker thread and Consensus actor. Children link to it once spawned.
        let (node, node_join_handle, safety_hang) = spawn_node_actor(metrics.clone()).await?;

        // Spawn the children in an async block so a failed `?` can be caught and
        // the Node (plus children linked so far) stopped, rather than leaked.
        let node_for_cleanup = node.clone();
        let result: Result<(Channels<Ctx>, EngineHandle)> = async move {
            // 2. Network actor (default or custom)
            let (network, tx_network) = match network_builder {
                NetworkBuilder::Custom(custom) => custom,
                NetworkBuilder::Default(network_ctx) => {
                    spawn_network_actor(
                        network_ctx.identity,
                        config.consensus(),
                        config.value_sync(),
                        &registry,
                        network_ctx.codec,
                    )
                    .await?
                }
            };
            network.link(node.get_cell());

            // 3. WAL actor (default or custom)
            let wal = match wal_builder {
                WalBuilder::Custom(wal_ref) => wal_ref,
                WalBuilder::Default(wal_ctx) => {
                    spawn_wal_actor(&ctx, wal_ctx.codec, &wal_ctx.path, &registry, node.clone())
                        .await?
                }
            };
            wal.link(node.get_cell());

            // 4. Host actor (use the default channel-based Connector)
            let (connector, rx_consensus) = spawn_host_actor(metrics.clone()).await?;
            connector.link(node.get_cell());

            let tx_event = TxEvent::new();
            let value_admission = ValueAdmissionPublisher::new();
            let value_admission_reader = value_admission.reader();
            // Late-bound handle to the Sync actor, filled in once Sync is spawned
            // below (Consensus is spawned first so Sync can hold a ConsensusRef).
            let sync_ref_cell = Arc::new(OnceLock::new());

            // 5. Consensus actor (spawned before sync so sync can reference it)
            let consensus = spawn_consensus_actor(
                ctx.clone(),
                consensus_ctx.address,
                config.consensus().clone(),
                consensus_ctx.verifier,
                consensus_ctx.signer,
                network.clone(),
                connector.clone(),
                wal.clone(),
                sync_ref_cell.clone(),
                metrics,
                tx_event.clone(),
                value_admission,
                node.clone(),
            )
            .await?;
            consensus.link(node.get_cell());

            // 6. Sync actor (default or custom)
            let sync = match sync_builder {
                SyncBuilder::Custom(sync_ref) => sync_ref,
                SyncBuilder::Default(sync_ctx) => {
                    spawn_sync_actor(
                        ctx.clone(),
                        network.clone(),
                        connector.clone(),
                        consensus.clone(),
                        sync_ctx.codec,
                        config.value_sync(),
                        &registry,
                    )
                    .await?
                }
            };
            if let Some(sync) = &sync {
                sync.link(node.get_cell());
            }

            // Wire the SyncRef into consensus now that Sync exists. When value
            // sync is disabled the cell stays empty and notifications are no-ops.
            if let Some(sync) = &sync {
                let _ = sync_ref_cell.set(sync.clone());
            }

            // Drop the owned Ctx now that all children have been spawned.
            drop(ctx);

            // Spawn request handling tasks
            let (tx_request, rx_request) = mpsc::channel(request_ctx.channel_size);
            crate::run::spawn_consensus_request_task(rx_request, consensus);

            let (tx_net_request, rx_net_request) = mpsc::channel(request_ctx.channel_size);
            crate::run::spawn_network_request_task(rx_net_request, network);

            // Sync request task — only when a sync actor exists.
            let sync_requests = sync.as_ref().map(|sync| {
                let (tx_sync_request, rx_sync_request) = mpsc::channel(request_ctx.channel_size);
                crate::run::spawn_sync_request_task(rx_sync_request, sync.clone());
                tx_sync_request
            });

            // Build channels and handle
            let channels = Channels {
                consensus: rx_consensus,
                network: tx_network,
                events: tx_event,
                requests: tx_request,
                net_requests: tx_net_request,
                sync_requests,
                value_admission: value_admission_reader,
            };

            let handle = EngineHandle::new(node, node_join_handle, safety_hang);

            Ok((channels, handle))
        }
        .await;

        match result {
            Ok(built) => Ok(built),
            Err(e) => {
                // Stop children, then the Node. Fire-and-forget — the caller is
                // bailing with an error, no value in waiting.
                node_for_cleanup
                    .get_cell()
                    .stop_children(Some("engine build failed".into()));
                node_for_cleanup.stop(Some("engine build failed".into()));
                Err(e)
            }
        }
    }
}

// Byzantine builder surface — gated behind the `byzantine` feature so the
// `malachitebft-engine-byzantine` dep is optional.
#[cfg(feature = "byzantine")]
mod byzantine {
    use super::*;

    use malachitebft_engine::consensus::ConsensusCodec;
    use malachitebft_engine::sync::SyncCodec;
    use malachitebft_engine_byzantine::{
        ByzantineConfig, ByzantineNetworkProxy, ConflictingValueFn, ConflictingVoteValueFn,
    };
    use malachitebft_signing::Signer;

    /// Context for spawning a Byzantine-proxied Network actor.
    ///
    /// Mirrors [`NetworkContext`] but carries the extra data that
    /// [`ByzantineNetworkProxy::spawn`] needs to wrap the real network.
    pub struct ByzantineContext<Ctx: Context, Codec> {
        /// Network identity (see [`NetworkContext::identity`]).
        pub identity: NetworkIdentity,
        /// Codec used by the real network actor.
        pub codec: Codec,
        /// Byzantine attack configuration (drop / equivocate triggers).
        pub config: ByzantineConfig,
        /// Signer used to sign conflicting votes / proposals.
        pub signer: Box<dyn Signer<Ctx>>,
        /// This validator's address (embedded in fabricated votes/proposals).
        pub address: Ctx::Address,
        /// Optional factory producing a conflicting [`Ctx::Value`] for
        /// proposal equivocation. Typically a closure that flips the last
        /// byte of the value's canonical byte representation. If `None`,
        /// proposal equivocation is skipped.
        pub conflicting_value_fn: Option<ConflictingValueFn<Ctx>>,
        /// Optional factory producing a conflicting
        /// [`ValueId`](malachitebft_core_types::ValueId) for vote
        /// equivocation. If `None`, non-nil votes are equivocated to nil
        /// and nil votes are left alone (nothing to equivocate to).
        pub conflicting_vote_value_fn: Option<ConflictingVoteValueFn<Ctx>>,
    }

    // Byzantine-mode Network installer — mirrors `with_custom_network`'s
    // typestate slot (HAS_NETWORK=false, NetCodec=NoCodec) and advances to
    // HAS_NETWORK=true. Async because spawning the real network + proxy is
    // async.
    impl<
            Ctx,
            Config,
            WalCodec,
            SyncCodec_,
            const HAS_WAL: bool,
            const HAS_SYNC: bool,
            const HAS_CONSENSUS: bool,
            const HAS_REQUEST: bool,
        >
        EngineBuilder<
            Ctx,
            Config,
            WalCodec,
            NoCodec,
            SyncCodec_,
            HAS_WAL,
            false,
            HAS_SYNC,
            HAS_CONSENSUS,
            HAS_REQUEST,
        >
    where
        Ctx: Context,
        Config: NodeConfig,
    {
        /// Install a Byzantine-proxied Network actor.
        ///
        /// Spawns the real network actor internally, wraps it with
        /// [`ByzantineNetworkProxy`], and advances the builder as if
        /// [`with_custom_network`](Self::with_custom_network) had been
        /// called with the proxy. Downstream methods (`with_default_sync`,
        /// `with_default_consensus`, `build`) behave identically.
        ///
        /// Only available with the `byzantine` feature.
        pub async fn with_byzantine_network<Codec>(
            self,
            byz: ByzantineContext<Ctx, Codec>,
        ) -> Result<
            EngineBuilder<
                Ctx,
                Config,
                WalCodec,
                NoCodec,
                SyncCodec_,
                HAS_WAL,
                true,
                HAS_SYNC,
                HAS_CONSENSUS,
                HAS_REQUEST,
            >,
        >
        where
            Codec: ConsensusCodec<Ctx> + SyncCodec<Ctx>,
        {
            let span = tracing::error_span!("node", moniker = %self.config.moniker());
            let registry = SharedRegistry::global().with_moniker(self.config.moniker());

            let (real_network, tx_network) = spawn_network_actor(
                byz.identity,
                self.config.consensus(),
                self.config.value_sync(),
                &registry,
                byz.codec,
            )
            .await?;

            // Clone the real-network handle so that, if proxy spawn fails, we
            // can tear down the already-spawned actor instead of leaving it
            // orphaned. Ractor actors don't die when their last handle drops.
            let proxy_ref = match ByzantineNetworkProxy::spawn(
                byz.config,
                real_network.clone(),
                byz.signer,
                self.ctx.clone(),
                byz.address,
                span,
                byz.conflicting_value_fn,
                byz.conflicting_vote_value_fn,
            )
            .await
            {
                Ok(proxy) => proxy,
                Err(e) => {
                    real_network.stop(None);
                    return Err(e);
                }
            };

            Ok(self.with_custom_network(proxy_ref, tx_network))
        }
    }
}

#[cfg(feature = "byzantine")]
pub use byzantine::ByzantineContext;

#[cfg(test)]
mod tests {
    use malachitebft_test::codec::json::JsonCodec;
    use malachitebft_test::codec::proto::ProtobufCodec;
    use malachitebft_test::{Ed25519Signer, Ed25519Verifier, TestContext};

    use super::*;

    fn fake<A>() -> A {
        unreachable!()
    }

    struct Config;

    impl NodeConfig for Config {
        fn moniker(&self) -> &str {
            "test-node"
        }

        fn consensus(&self) -> &malachitebft_config::ConsensusConfig {
            todo!()
        }

        fn consensus_mut(&mut self) -> &mut malachitebft_config::ConsensusConfig {
            todo!()
        }

        fn value_sync(&self) -> &malachitebft_config::ValueSyncConfig {
            todo!()
        }

        fn value_sync_mut(&mut self) -> &mut malachitebft_config::ValueSyncConfig {
            todo!()
        }
    }

    // All default actors
    #[allow(dead_code)]
    async fn all_defaults_compiles() {
        let ctx = TestContext::default();

        let _ = EngineBuilder::new(ctx, Config)
            .with_default_wal(WalContext::new(fake(), ProtobufCodec))
            .with_default_network(NetworkContext::new(fake(), JsonCodec))
            .with_default_sync(SyncContext::new(JsonCodec))
            .with_default_consensus(ConsensusContext::new_validator(
                fake(),
                Box::new(Ed25519Verifier),
                Box::new(fake::<Ed25519Signer>()),
            ))
            .with_default_request(RequestContext::new(100))
            .build()
            .await;
    }

    // Full node (verifier only, no signer)
    #[allow(dead_code)]
    async fn full_node_compiles() {
        let ctx = TestContext::default();

        let _ = EngineBuilder::new(ctx, Config)
            .with_default_wal(WalContext::new(fake(), ProtobufCodec))
            .with_default_network(NetworkContext::new(fake(), JsonCodec))
            .with_default_sync(SyncContext::new(JsonCodec))
            .with_default_consensus(ConsensusContext::new_full_node(
                fake(),
                Box::new(Ed25519Verifier),
            ))
            .with_default_request(RequestContext::new(100))
            .build()
            .await;
    }

    // All custom actors
    #[allow(dead_code)]
    async fn all_custom_compiles() {
        let ctx = TestContext::default();

        let _ = EngineBuilder::new(ctx, Config)
            .with_custom_wal(fake())
            .with_custom_network(fake(), fake())
            .with_custom_sync(fake())
            .with_default_consensus(ConsensusContext::new_validator(
                fake(),
                Box::new(Ed25519Verifier),
                Box::new(fake::<Ed25519Signer>()),
            ))
            .with_default_request(RequestContext::new(100))
            .build()
            .await;
    }

    // Custom WAL, default everything else
    #[allow(dead_code)]
    async fn custom_wal_compiles() {
        let ctx = TestContext::default();

        let _ = EngineBuilder::new(ctx, Config)
            .with_custom_wal(fake())
            .with_default_network(NetworkContext::new(fake(), JsonCodec))
            .with_default_sync(SyncContext::new(JsonCodec))
            .with_default_consensus(ConsensusContext::new_validator(
                fake(),
                Box::new(Ed25519Verifier),
                Box::new(fake::<Ed25519Signer>()),
            ))
            .with_default_request(RequestContext::new(100))
            .build()
            .await;
    }

    // Custom network, default everything else
    #[allow(dead_code)]
    async fn custom_network_compiles() {
        let ctx = TestContext::default();

        let _ = EngineBuilder::new(ctx, Config)
            .with_default_wal(WalContext::new(fake(), ProtobufCodec))
            .with_custom_network(fake(), fake())
            .with_default_sync(SyncContext::new(JsonCodec))
            .with_default_consensus(ConsensusContext::new_validator(
                fake(),
                Box::new(Ed25519Verifier),
                Box::new(fake::<Ed25519Signer>()),
            ))
            .with_default_request(RequestContext::new(100))
            .build()
            .await;
    }

    // Custom sync, default everything else
    #[allow(dead_code)]
    async fn custom_sync_compiles() {
        let ctx = TestContext::default();

        let _ = EngineBuilder::new(ctx, Config)
            .with_default_wal(WalContext::new(fake(), ProtobufCodec))
            .with_default_network(NetworkContext::new(fake(), JsonCodec))
            .with_custom_sync(fake())
            .with_default_consensus(ConsensusContext::new_validator(
                fake(),
                Box::new(Ed25519Verifier),
                Box::new(fake::<Ed25519Signer>()),
            ))
            .with_default_request(RequestContext::new(100))
            .build()
            .await;
    }

    // Disabled sync (with_no_sync)
    #[allow(dead_code)]
    async fn no_sync_compiles() {
        let ctx = TestContext::default();

        let _ = EngineBuilder::new(ctx, Config)
            .with_default_wal(WalContext::new(fake(), ProtobufCodec))
            .with_default_network(NetworkContext::new(fake(), JsonCodec))
            .with_no_sync()
            .with_default_consensus(ConsensusContext::new_validator(
                fake(),
                Box::new(Ed25519Verifier),
                Box::new(fake::<Ed25519Signer>()),
            ))
            .with_default_request(RequestContext::new(100))
            .build()
            .await;
    }

    // Mixed: custom WAL and network, default sync
    #[allow(dead_code)]
    async fn custom_wal_and_network_compiles() {
        let ctx = TestContext::default();

        let _ = EngineBuilder::new(ctx, Config)
            .with_custom_wal(fake())
            .with_custom_network(fake(), fake())
            .with_default_sync(SyncContext::new(JsonCodec))
            .with_default_consensus(ConsensusContext::new_validator(
                fake(),
                Box::new(Ed25519Verifier),
                Box::new(fake::<Ed25519Signer>()),
            ))
            .with_default_request(RequestContext::new(100))
            .build()
            .await;
    }

    // Mixed: default WAL, custom network and sync
    #[allow(dead_code)]
    async fn custom_network_and_sync_compiles() {
        let ctx = TestContext::default();

        let _ = EngineBuilder::new(ctx, Config)
            .with_default_wal(WalContext::new(fake(), ProtobufCodec))
            .with_custom_network(fake(), fake())
            .with_custom_sync(fake())
            .with_default_consensus(ConsensusContext::new_validator(
                fake(),
                Box::new(Ed25519Verifier),
                Box::new(fake::<Ed25519Signer>()),
            ))
            .with_default_request(RequestContext::new(100))
            .build()
            .await;
    }

    // Different order of configuration (should still work)
    #[allow(dead_code)]
    async fn different_order_compiles() {
        let ctx = TestContext::default();

        let _ = EngineBuilder::new(ctx, Config)
            .with_default_consensus(ConsensusContext::new_validator(
                fake(),
                Box::new(Ed25519Verifier),
                Box::new(fake::<Ed25519Signer>()),
            ))
            .with_default_request(RequestContext::new(100))
            .with_default_wal(WalContext::new(fake(), ProtobufCodec))
            .with_default_network(NetworkContext::new(fake(), JsonCodec))
            .with_default_sync(SyncContext::new(JsonCodec))
            .build()
            .await;
    }
}
