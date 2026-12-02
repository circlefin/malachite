//! Channel-based interface for Malachite applications.

// TODO: Enforce proper documentation
// #![warn(
//     missing_docs,
//     clippy::empty_docs,
//     clippy::missing_errors_doc,
//     rustdoc::broken_intra_doc_links,
//     rustdoc::missing_crate_level_docs,
//     rustdoc::missing_doc_code_examples
// )]

pub use malachitebft_app as app;

mod builder;
mod connector;
pub mod spawn;

mod msgs;
pub use msgs::{
    AppMsg, Channels, ConsensusMsg, ConsensusRequest, ConsensusRequestError, NetworkMsg,
    NetworkRequest, Reply, SyncRequest,
};

/// One peer's resolved tip hash, returned by [`SyncRequest::probe_peer_tips`].
pub use malachitebft_engine::sync::PeerTip;

mod run;
pub use run::*;

pub use builder::{
    ConsensusContext, EngineBuilder, NetworkContext, RequestContext, SyncContext, WalContext,
};

#[cfg(feature = "byzantine")]
pub use builder::ByzantineContext;
