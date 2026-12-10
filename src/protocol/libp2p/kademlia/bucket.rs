// Copyright 2018-2019 Parity Technologies (UK) Ltd.
// Copyright 2023 litep2p developers
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

//! Kademlia k-bucket implementation.

use crate::protocol::libp2p::kademlia::types::{ConnectionType, KademliaPeer, Key};

const K_VALUE: usize = 20;

/// K-bucket entry.
#[derive(Debug)]
pub enum KBucketEntry<'a> {
    /// Entry points to local node.
    LocalNode,

    /// Occupied entry to a connected node.
    Occupied(&'a mut KademliaPeer),

    /// The peer is not in the bucket but can be inserted.
    Vacant(&'a mut KBucket),

    /// Entry not found and any present entry cannot be replaced.
    NoSlot,
}

impl KBucketEntry<'_> {
    /// Insert new entry into the entry if possible.
    pub fn insert(self, new: KademliaPeer) {
        if let KBucketEntry::Vacant(bucket) = self {
            bucket.insert(new);
        }
    }
}

/// Kademlia k-bucket.
#[derive(Debug)]
pub struct KBucket {
    /// Ordered from least to most recently seen.
    nodes: Vec<KademliaPeer>,
}

fn is_replaceable(peer: &KademliaPeer) -> bool {
    std::matches!(
        peer.connection,
        ConnectionType::NotConnected | ConnectionType::CannotConnect
    )
}

impl KBucket {
    /// Create new [`KBucket`].
    pub fn new() -> Self {
        Self {
            nodes: Vec::with_capacity(K_VALUE),
        }
    }

    /// Get entry into the bucket.
    // TODO: https://github.com/paritytech/litep2p/pull/184 should optimize this
    pub fn entry<K: Clone>(&mut self, key: Key<K>) -> KBucketEntry<'_> {
        if let Some(index) = self.nodes.iter().position(|node| node.key == key) {
            return KBucketEntry::Occupied(&mut self.nodes[index]);
        }

        if self.nodes.len() < K_VALUE || self.nodes.iter().any(is_replaceable) {
            return KBucketEntry::Vacant(self);
        }

        KBucketEntry::NoSlot
    }

    fn insert(&mut self, new: KademliaPeer) {
        if self.nodes.len() == K_VALUE {
            match self.nodes.iter().position(is_replaceable) {
                Some(index) => self.nodes.remove(index),
                None => return,
            };
        }

        self.nodes.push(new);
    }

    /// Mark the peer as connected and most recently seen.
    pub fn on_connected<K: Clone>(&mut self, key: &Key<K>) -> Option<&mut KademliaPeer> {
        let index = self.nodes.iter().position(|node| &node.key == key)?;
        self.nodes[index..].rotate_left(1);

        let node = self.nodes.last_mut()?;
        node.connection = ConnectionType::Connected;
        Some(node)
    }

    /// Get iterator over the k-bucket, sorting the k-bucket entries in increasing order
    /// by distance.
    pub fn closest_iter<K: Clone>(&self, target: &Key<K>) -> impl Iterator<Item = &KademliaPeer> {
        let mut nodes: Vec<_> = self.nodes.iter().collect();
        nodes.sort_by_key(|a| target.distance(&a.key));
        nodes.into_iter().filter(|peer| !peer.address_store.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PeerId;

    #[test]
    fn closest_iter() {
        let mut bucket = KBucket::new();

        // add some random nodes to the bucket
        let _ = (0..10)
            .map(|_| {
                let peer = PeerId::random();
                bucket.nodes.push(KademliaPeer::new(peer, vec![], ConnectionType::Connected));

                peer
            })
            .collect::<Vec<_>>();

        let target = Key::from(PeerId::random());
        let iter = bucket.closest_iter(&target);
        let mut prev = None;

        for node in iter {
            if let Some(distance) = prev {
                assert!(distance < target.distance(&node.key));
            }

            prev = Some(target.distance(&node.key));
        }
    }

    #[test]
    fn ignore_peers_with_no_addresses() {
        let mut bucket = KBucket::new();

        // add peers with no addresses to the bucket
        let _ = (0..10)
            .map(|_| {
                let peer = PeerId::random();
                bucket.nodes.push(KademliaPeer::new(
                    peer,
                    vec![],
                    ConnectionType::NotConnected,
                ));

                peer
            })
            .collect::<Vec<_>>();

        // add three peers with an address
        let _ = (0..3)
            .map(|_| {
                let peer = PeerId::random();
                bucket.nodes.push(KademliaPeer::new(
                    peer,
                    vec!["/ip6/::/tcp/0".parse().unwrap()],
                    ConnectionType::Connected,
                ));

                peer
            })
            .collect::<Vec<_>>();

        let target = Key::from(PeerId::random());
        let iter = bucket.closest_iter(&target);
        let mut prev = None;
        let mut num_peers = 0usize;

        for node in iter {
            if let Some(distance) = prev {
                assert!(distance < target.distance(&node.key));
            }

            num_peers += 1;
            prev = Some(target.distance(&node.key));
        }

        assert_eq!(num_peers, 3usize);
    }

    #[test]
    fn lookups_do_not_take_slots() {
        let mut bucket = KBucket::new();

        for _ in 0..K_VALUE {
            assert!(std::matches!(
                bucket.entry(Key::from(PeerId::random())),
                KBucketEntry::Vacant(_)
            ));
        }

        assert!(bucket.nodes.is_empty());
    }

    #[test]
    fn connected_peer_becomes_most_recently_seen() {
        let mut bucket = KBucket::new();
        let peers: Vec<_> = (0..3).map(|_| PeerId::random()).collect();

        for peer in &peers {
            bucket.entry(Key::from(*peer)).insert(KademliaPeer::new(
                *peer,
                vec![],
                ConnectionType::NotConnected,
            ));
        }

        let connected = bucket.on_connected(&Key::from(peers[0])).unwrap();
        assert_eq!(connected.connection, ConnectionType::Connected);

        let order: Vec<_> = bucket.nodes.iter().map(|node| node.peer).collect();
        assert_eq!(order, vec![peers[1], peers[2], peers[0]]);
    }
}
