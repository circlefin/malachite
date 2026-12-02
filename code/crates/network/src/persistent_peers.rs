//! Persistent peer set: PeerId-required addresses with transport uniqueness.

use std::collections::HashSet;

use libp2p::Multiaddr;
use malachitebft_discovery::util::{eq_ignore_peer_id, is_peer_id_only, peer_id_from_multiaddr};

use crate::PersistentPeerError;

/// Persistent peers configured for this node.
///
/// Invariant: every address includes `/p2p/<peer_id>`, and no two entries share
/// the same transport address with different PeerIds.
/// One PeerId may appear on multiple addresses (for example TCP and QUIC).
/// Each entry stores the PeerId parsed from its address, so removal does not
/// parse the address again.
#[derive(Debug, Default)]
pub(crate) struct PersistentPeers {
    peers: Vec<(libp2p::PeerId, Multiaddr)>,
}

impl PersistentPeers {
    pub(crate) fn try_from_addrs(addrs: Vec<Multiaddr>) -> Result<Self, PersistentPeerError> {
        let mut peers = Self::default();
        for addr in addrs {
            peers.add(addr)?;
        }
        Ok(peers)
    }

    pub(crate) fn addrs(&self) -> Vec<Multiaddr> {
        self.peers.iter().map(|(_, addr)| addr.clone()).collect()
    }

    pub(crate) fn ids(&self) -> HashSet<libp2p::PeerId> {
        self.peers.iter().map(|(peer_id, _)| *peer_id).collect()
    }

    pub(crate) fn contains_id(&self, peer_id: &libp2p::PeerId) -> bool {
        self.peers.iter().any(|(id, _)| id == peer_id)
    }

    /// PeerId configured for a persistent peer whose transport address matches `addr`.
    ///
    /// A peer-id-only address has no transport to match, so it returns `None`.
    pub(crate) fn expected_id_for(&self, addr: &Multiaddr) -> Option<libp2p::PeerId> {
        if is_peer_id_only(addr) {
            return None;
        }
        self.peers.iter().find_map(|(peer_id, persistent_addr)| {
            eq_ignore_peer_id(addr, persistent_addr).then_some(*peer_id)
        })
    }

    /// Add a peer. Rejects exact duplicates and transport collisions with a different PeerId.
    pub(crate) fn add(&mut self, addr: Multiaddr) -> Result<libp2p::PeerId, PersistentPeerError> {
        if self.peers.iter().any(|(_, stored)| stored == &addr) {
            return Err(PersistentPeerError::AlreadyExists);
        }

        let Some(peer_id) = peer_id_from_multiaddr(&addr) else {
            return Err(PersistentPeerError::PeerIdRequired(addr));
        };

        if !is_peer_id_only(&addr)
            && self.peers.iter().any(|(existing_id, existing)| {
                eq_ignore_peer_id(existing, &addr) && *existing_id != peer_id
            })
        {
            return Err(PersistentPeerError::AmbiguousTransportAddress(addr));
        }

        self.peers.push((peer_id, addr));
        Ok(peer_id)
    }

    /// Remove a peer by exact address.
    ///
    /// Returns the PeerId from that address and whether it was the last address
    /// stored for that PeerId.
    pub(crate) fn remove(
        &mut self,
        addr: &Multiaddr,
    ) -> Result<(libp2p::PeerId, bool), PersistentPeerError> {
        let pos = self
            .peers
            .iter()
            .position(|(_, stored)| stored == addr)
            .ok_or(PersistentPeerError::NotFound)?;
        let (peer_id, _) = self.peers.remove(pos);
        let last_address = !self.contains_id(&peer_id);
        Ok((peer_id, last_address))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libp2p::identity::Keypair;

    fn peer_id() -> libp2p::PeerId {
        Keypair::generate_ed25519().public().to_peer_id()
    }

    fn quic(port: u16, id: libp2p::PeerId) -> Multiaddr {
        format!("/ip4/127.0.0.1/udp/{port}/quic-v1/p2p/{id}")
            .parse()
            .unwrap()
    }

    fn peer_only(id: libp2p::PeerId) -> Multiaddr {
        format!("/p2p/{id}").parse().unwrap()
    }

    #[test]
    fn try_from_requires_peer_id() {
        let addr: Multiaddr = "/ip4/127.0.0.1/udp/1/quic-v1".parse().unwrap();
        assert_eq!(
            PersistentPeers::try_from_addrs(vec![addr.clone()]).unwrap_err(),
            PersistentPeerError::PeerIdRequired(addr)
        );
    }

    #[test]
    fn try_from_rejects_ambiguous_transport() {
        let a = peer_id();
        let b = peer_id();
        let second = quic(100, b);
        assert_eq!(
            PersistentPeers::try_from_addrs(vec![quic(100, a), second.clone()]).unwrap_err(),
            PersistentPeerError::AmbiguousTransportAddress(second)
        );
    }

    #[test]
    fn try_from_rejects_exact_duplicate() {
        let id = peer_id();
        let addr = quic(100, id);
        assert_eq!(
            PersistentPeers::try_from_addrs(vec![addr.clone(), addr]).unwrap_err(),
            PersistentPeerError::AlreadyExists
        );
    }

    #[test]
    fn peer_only_does_not_collide_with_transport() {
        let id = peer_id();
        let other = peer_id();
        let peers = PersistentPeers::try_from_addrs(vec![peer_only(id), quic(100, other)]).unwrap();
        assert!(peers.contains_id(&id));
        assert!(peers.contains_id(&other));
    }

    #[test]
    fn add_rejects_duplicate_and_ambiguous() {
        let a = peer_id();
        let b = peer_id();
        let mut peers = PersistentPeers::try_from_addrs(vec![quic(100, a)]).unwrap();

        assert_eq!(
            peers.add(quic(100, a)).unwrap_err(),
            PersistentPeerError::AlreadyExists
        );
        let conflicting = quic(100, b);
        assert_eq!(
            peers.add(conflicting.clone()).unwrap_err(),
            PersistentPeerError::AmbiguousTransportAddress(conflicting)
        );

        let id = peers.add(quic(101, b)).unwrap();
        assert_eq!(id, b);
        assert!(peers.contains_id(&b));
    }

    #[test]
    fn remove_of_address_without_peer_id_returns_not_found() {
        let id = peer_id();
        let stored = quic(100, id);
        let without_id: Multiaddr = "/ip4/127.0.0.1/udp/100/quic-v1".parse().unwrap();
        let mut peers = PersistentPeers::try_from_addrs(vec![stored.clone()]).unwrap();

        assert_eq!(
            peers.remove(&without_id).unwrap_err(),
            PersistentPeerError::NotFound
        );
        assert_eq!(peers.addrs(), &[stored]);
        assert!(peers.contains_id(&id));
    }

    #[test]
    fn remove_updates_ids_and_not_found() {
        let id = peer_id();
        let addr = quic(100, id);
        let mut peers = PersistentPeers::try_from_addrs(vec![addr.clone()]).unwrap();

        assert_eq!(peers.remove(&addr).unwrap(), (id, true));
        assert!(!peers.contains_id(&id));
        assert!(peers.addrs().is_empty());
        assert_eq!(
            peers.remove(&addr).unwrap_err(),
            PersistentPeerError::NotFound
        );
    }

    #[test]
    fn remove_keeps_id_when_other_addresses_remain() {
        let id = peer_id();
        let a = quic(100, id);
        let b = quic(200, id);
        let mut peers = PersistentPeers::try_from_addrs(vec![a.clone(), b.clone()]).unwrap();

        assert_eq!(peers.remove(&a).unwrap(), (id, false));
        assert!(peers.contains_id(&id));
        assert_eq!(peers.addrs(), vec![b.clone()]);

        assert_eq!(peers.remove(&b).unwrap(), (id, true));
        assert!(!peers.contains_id(&id));
        assert!(peers.addrs().is_empty());
    }

    #[test]
    fn expected_id_for_matches_stripped_transport() {
        let id = peer_id();
        let peers = PersistentPeers::try_from_addrs(vec![quic(100, id)]).unwrap();

        let with_id = quic(100, peer_id()); // different PeerId suffix, same transport
        let without_id: Multiaddr = "/ip4/127.0.0.1/udp/100/quic-v1".parse().unwrap();
        assert_eq!(peers.expected_id_for(&with_id), Some(id));
        assert_eq!(peers.expected_id_for(&without_id), Some(id));

        let other: Multiaddr = "/ip4/127.0.0.1/udp/101/quic-v1".parse().unwrap();
        assert_eq!(peers.expected_id_for(&other), None);

        // Peer-id-only query addresses have no transport to match.
        assert_eq!(peers.expected_id_for(&peer_only(id)), None);
    }
}
