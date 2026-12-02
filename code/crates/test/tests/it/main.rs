mod byzantine_engine;
mod equivocation;
mod finalization;
mod full_nodes;
mod liveness;
mod middlewares;
mod n3f0;
mod n3f0_consensus_mode;
mod n3f0_pubsub_protocol;
mod n3f1;
mod persistent_peers_only;
mod safety_hang;
mod signer_outage;
mod timeout_updates;
mod validator_set;
mod validity_change_on_restart;
mod value_sync;
mod vote_extensions;
mod vote_rebroadcast;
mod wal;

use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rand::rngs::StdRng;
use rand::SeedableRng;
use tempfile::TempDir;

use malachitebft_app::types::Keypair as NetworkKeypair;
use malachitebft_signing_ed25519::PrivateKey;
use malachitebft_test_app::config::Config;
use malachitebft_test_app::node::{App, Handle};
use malachitebft_test_framework::HasTestRunner;
use malachitebft_test_framework::{ConfigModifier, NodeRunner, TestNode};

pub use malachitebft_test_framework::TestBuilder as GenTestBuilder;
pub use malachitebft_test_framework::{HandlerResult, NodeId, TestParams};

use arc_malachitebft_test::middleware::Middleware;
use arc_malachitebft_test::node::Node;
use arc_malachitebft_test::{Height, TestContext, Validator, ValidatorSet};

pub type TestBuilder<S> = GenTestBuilder<TestContext, S>;

impl HasTestRunner<TestRunner> for TestContext {
    type Runner = TestRunner;
}

#[derive(Clone)]
pub struct TestRunner {
    pub id: usize,
    pub params: TestParams,
    pub nodes_info: HashMap<NodeId, NodeInfo>,
    pub private_keys: HashMap<NodeId, PrivateKey>,
    pub validator_set: ValidatorSet,
    pub consensus_base_port: usize,
    pub mempool_base_port: usize,
    pub metrics_base_port: usize,
}

fn temp_dir(id: NodeId) -> PathBuf {
    TempDir::with_prefix(format!("malachitebft-test-app-{id}"))
        .unwrap()
        .keep()
}

#[derive(Clone)]
pub struct NodeInfo {
    start_height: Height,
    home_dir: PathBuf,
    middleware: Arc<dyn Middleware>,
    config_modifier: ConfigModifier<Config>,
    validator: bool,
    /// Pre-generated network keypair for this node (used to build persistent_peers with /p2p/<peer_id>)
    network_keypair: NetworkKeypair,
}

fn global_slot() -> Option<usize> {
    if let Ok(slot_str) = std::env::var("NEXTEST_TEST_GLOBAL_SLOT") {
        Some(
            slot_str
                .parse::<usize>()
                .expect("NEXTEST_TEST_GLOBAL_SLOT must be a non-negative integer"),
        )
    } else {
        None
    }
}

const BASE_PORT: usize = 5000;
const PORTS_PER_NODE: usize = 10;
const PORTS_PER_SLOT: usize = 200; // ample space for 20 nodes

#[async_trait]
impl NodeRunner<TestContext> for TestRunner {
    type NodeHandle = Handle;

    fn new<S>(id: usize, nodes: &[TestNode<TestContext, S>], params: TestParams) -> Self {
        // Check if the NEXTEST_TEST_GLOBAL_SLOT environment variable is set.
        //
        // Global slot numbers are non-negative integers starting from 0 that
        // are unique within the run for the lifetime of the test,
        // but are reused after the test finishes.
        //
        // We use them to assign ports to nodes in a way that allows multiple tests
        // to run in parallel without port conflicts.
        let global_slot = global_slot().unwrap_or(0);

        let port_offset = global_slot * PORTS_PER_SLOT + id * PORTS_PER_NODE;
        let base_port = BASE_PORT + port_offset;

        if base_port > 60000 {
            panic!("Calculated port {base_port} is too high. Reduce concurrency or port spacing.");
        }

        let (validators, private_keys) = make_validators(nodes, &params);
        let validator_set = ValidatorSet::new(validators);

        let nodes_info = nodes
            .iter()
            .map(|node| {
                (
                    node.id,
                    NodeInfo {
                        start_height: node.start_height,
                        home_dir: temp_dir(node.id),
                        middleware: Arc::clone(&node.middleware),
                        config_modifier: Arc::clone(&node.config_modifier),
                        validator: node.voting_power > 0,
                        network_keypair: NetworkKeypair::generate_ed25519(),
                    },
                )
            })
            .collect();

        Self {
            id,
            params,
            nodes_info,
            private_keys,
            validator_set,
            consensus_base_port: base_port,
            mempool_base_port: base_port + 100,
            metrics_base_port: base_port + 200,
        }
    }

    async fn spawn(&self, id: NodeId) -> eyre::Result<Handle> {
        let node_info = &self.nodes_info[&id];
        let app = App {
            config: self.generate_config(id),
            home_dir: node_info.home_dir.clone(),
            validator_set: self.validator_set.clone(),
            private_key: self.private_keys[&id].clone(),
            start_height: Some(node_info.start_height),
            middleware: Some(Arc::clone(&node_info.middleware)),
            validator: node_info.validator,
            network_keypair: Some(node_info.network_keypair.clone()),
        };

        app.start().await
    }

    async fn reset_db(&self, id: NodeId) -> eyre::Result<()> {
        let db_dir = self.nodes_info[&id].home_dir.join("db");
        std::fs::remove_dir_all(&db_dir)?;
        std::fs::create_dir_all(&db_dir)?;
        Ok(())
    }
}

impl TestRunner {
    fn generate_config(&self, node: NodeId) -> Config {
        let mut config = self.generate_default_config(node);
        self.params.apply_to_config(&mut config);

        // Apply node-specific config customizations
        let node_info = &self.nodes_info[&node];
        (node_info.config_modifier)(&mut config);

        config
    }

    fn generate_default_config(&self, node: NodeId) -> Config {
        use malachitebft_config::*;

        let transport = transport_from_env(TransportProtocol::Tcp);
        let protocol = PubSubProtocol::default();

        let i = node - 1;

        Config {
            moniker: format!("node-{node}"),
            logging: LoggingConfig::default(),
            consensus: ConsensusConfig {
                // Current test app does not support proposal-only value payload properly as Init does not include valid_round
                value_payload: ValuePayload::ProposalAndParts,
                queue_capacity: 100,
                p2p: P2pConfig {
                    protocol,
                    discovery: DiscoveryConfig {
                        // All test nodes share 127.0.0.1; raise the per-IP cap so
                        // multi-node topologies aren't clipped by DoS hardening.
                        max_connections_per_ip: usize::MAX,
                        ..DiscoveryConfig::default()
                    },
                    listen_addr: transport.multiaddr("127.0.0.1", self.consensus_base_port + i),
                    persistent_peers: {
                        (0..self.nodes_info.len())
                            .filter(|j|
                                // Don't connect to self or nodes that are excluded from persistent peers.
                                // Simulates validators or full nodes that joined after initial network setup
                                i != *j &&
                                    !self
                                        .params
                                        .exclude_from_persistent_peers
                                        .contains(&((*j + 1) as u64)))
                            .map(|j| {
                                let node_id = j + 1;
                                let peer_id = self.nodes_info[&node_id]
                                    .network_keypair
                                    .public()
                                    .to_peer_id();
                                transport
                                    .multiaddr("127.0.0.1", self.consensus_base_port + j)
                                    .with(multiaddr::Protocol::P2p(peer_id))
                            })
                            .collect()
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
            value_sync: ValueSyncConfig {
                enabled: true,
                status_update_interval: Duration::from_secs(2),
                request_timeout: Duration::from_secs(5),
                ..Default::default()
            },
            metrics: MetricsConfig {
                enabled: false,
                listen_addr: format!("127.0.0.1:{}", self.metrics_base_port + i)
                    .parse()
                    .unwrap(),
            },
            runtime: RuntimeConfig::single_threaded(),
            test: TestConfig::default(),
            byzantine: None,
            validator_rotation: Default::default(),
        }
    }
}

use malachitebft_config::TransportProtocol;

fn transport_from_env(default: TransportProtocol) -> TransportProtocol {
    if let Ok(protocol) = std::env::var("MALACHITE_TRANSPORT") {
        TransportProtocol::from_str(&protocol).unwrap_or(default)
    } else {
        default
    }
}

fn make_validators<S>(
    nodes: &[TestNode<TestContext, S>],
    params: &TestParams,
) -> (Vec<Validator>, HashMap<NodeId, PrivateKey>) {
    let mut rng = StdRng::seed_from_u64(0x42);

    let mut validators = Vec::new();
    let mut private_keys = HashMap::new();

    let sk = PrivateKey::generate(&mut rng);
    // Assign the same private key to all nodes in the shared group
    for &nid in params.shared_key_group.iter() {
        private_keys.insert(nid, sk.clone());
    }
    // Combine voting power of all nodes in the group into a single validator entry
    let total_power: u64 = params
        .shared_key_group
        .iter()
        .filter_map(|nid| nodes.iter().find(|n| n.id == *nid))
        .map(|n| n.voting_power)
        .sum();
    if total_power > 0 {
        validators.push(Validator::new(sk.public_key(), total_power));
    }

    for node in nodes {
        if params.shared_key_group.contains(&node.id) {
            continue;
        }
        let sk = PrivateKey::generate(&mut rng);
        let val = Validator::new(sk.public_key(), node.voting_power);

        private_keys.insert(node.id, sk);

        if node.voting_power > 0 {
            validators.push(val);
        }
    }

    (validators, private_keys)
}
