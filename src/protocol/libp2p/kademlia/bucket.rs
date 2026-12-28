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

use crate::{
    protocol::libp2p::kademlia::types::{ConnectionType, KademliaPeer, Key},
    PeerId,
};

use std::time::{Duration, Instant};

const K_VALUE: usize = 20;

/// How long a probed entry has to answer before the pending peer takes its slot.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// K-bucket entry.
#[derive(Debug)]
pub enum KBucketEntry<'a> {
    /// Entry points to local node.
    LocalNode,

    /// The peer is in the bucket or waiting to replace a probed entry.
    Occupied(&'a mut KademliaPeer),

    /// The peer is not in the bucket but can be inserted.
    Vacant(&'a mut KBucket),

    /// Entry not found and any present entry cannot be replaced.
    NoSlot,
}

impl KBucketEntry<'_> {
    /// Insert new entry into the entry if possible.
    ///
    /// Returns the peer to probe if the bucket is full and the new entry has to wait for it to
    /// be evicted.
    pub fn insert(self, new: KademliaPeer) -> Option<PeerId> {
        match self {
            KBucketEntry::Vacant(bucket) => bucket.insert(new),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct Pending {
    peer: KademliaPeer,
    probed: Key<PeerId>,
    deadline: Instant,
}

/// Kademlia k-bucket.
#[derive(Debug)]
pub struct KBucket {
    /// Ordered from least to most recently seen.
    nodes: Vec<KademliaPeer>,

    /// Peer waiting for a disconnected entry to fail its probe.
    pending: Option<Pending>,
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
            pending: None,
        }
    }

    /// Get entry into the bucket.
    pub fn entry<K: Clone>(&mut self, key: Key<K>) -> KBucketEntry<'_> {
        self.replace_if_expired();

        if let Some(index) = self.nodes.iter().position(|node| node.key == key) {
            return KBucketEntry::Occupied(&mut self.nodes[index]);
        }

        if self.pending.as_ref().is_some_and(|pending| pending.peer.key == key) {
            let pending = self.pending.as_mut().expect("pending peer exists; qed");
            return KBucketEntry::Occupied(&mut pending.peer);
        }

        if self.nodes.len() < K_VALUE
            || (self.pending.is_none() && self.nodes.iter().any(is_replaceable))
        {
            return KBucketEntry::Vacant(self);
        }

        KBucketEntry::NoSlot
    }

    fn insert(&mut self, new: KademliaPeer) -> Option<PeerId> {
        if self.nodes.len() < K_VALUE {
            self.nodes.push(new);
            return None;
        }

        let probed = self
            .nodes
            .iter()
            .find(|node| node.connection == ConnectionType::CannotConnect)
            .or_else(|| self.nodes.iter().find(|node| is_replaceable(node)))?;
        let peer = probed.peer;
        self.pending = Some(Pending {
            peer: new,
            probed: probed.key.clone(),
            deadline: Instant::now() + PROBE_TIMEOUT,
        });

        Some(peer)
    }

    /// Mark the peer as connected and most recently seen.
    ///
    /// A probed peer answering keeps its slot and the pending peer is dropped.
    pub fn on_connected<K: Clone>(&mut self, key: &Key<K>) -> Option<&mut KademliaPeer> {
        let node = self.on_seen(key)?;
        node.connection = ConnectionType::Connected;
        Some(node)
    }

    /// Mark the peer as most recently seen without changing its connection state.
    ///
    /// A probed peer answering keeps its slot and the pending peer is dropped.
    pub fn on_seen<K: Clone>(&mut self, key: &Key<K>) -> Option<&mut KademliaPeer> {
        self.cancel_probe(key);
        self.replace_if_expired();

        let Some(index) = self.nodes.iter().position(|node| &node.key == key) else {
            let pending = self.pending.as_mut().filter(|pending| &pending.peer.key == key)?;
            return Some(&mut pending.peer);
        };

        self.nodes[index..].rotate_left(1);
        self.nodes.last_mut()
    }

    /// Replace the probed peer with the pending peer if `key` is the one being probed.
    pub fn on_probe_failure<K: Clone>(&mut self, key: &Key<K>) {
        if self.pending.as_ref().is_some_and(|pending| &pending.probed == key) {
            self.replace_probed();
        }
    }

    /// Drop the pending peer if `key` is the one being probed.
    pub fn cancel_probe<K: Clone>(&mut self, key: &Key<K>) {
        if self.pending.as_ref().is_some_and(|pending| &pending.probed == key) {
            self.pending = None;
        }
    }

    fn replace_if_expired(&mut self) {
        if self.pending.as_ref().is_some_and(|pending| pending.deadline <= Instant::now()) {
            self.replace_probed();
        }
    }

    /// The probed peer is evicted only if it is still disconnected, otherwise the pending peer is
    /// dropped.
    fn replace_probed(&mut self) {
        let Some(Pending { peer, probed, .. }) = self.pending.take() else {
            return;
        };

        if let Some(index) =
            self.nodes.iter().position(|node| node.key == probed && is_replaceable(node))
        {
            self.nodes.remove(index);
            self.nodes.push(peer);
        }
    }

    /// Least recently seen disconnected peer, unless the bucket is already probing one.
    pub fn peer_to_revalidate(&mut self) -> Option<PeerId> {
        self.replace_if_expired();

        if self.pending.is_some() {
            return None;
        }

        self.nodes
            .iter()
            .find(|node| node.connection == ConnectionType::NotConnected)
            .map(|node| node.peer)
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

    fn full_bucket(connection: ConnectionType) -> (KBucket, Vec<PeerId>) {
        let mut bucket = KBucket::new();
        let peers: Vec<_> = (0..K_VALUE).map(|_| PeerId::random()).collect();

        for peer in &peers {
            bucket
                .entry(Key::from(*peer))
                .insert(KademliaPeer::new(*peer, vec![], connection));
        }

        (bucket, peers)
    }

    fn contains(bucket: &KBucket, peer: PeerId) -> bool {
        bucket.nodes.iter().any(|node| node.peer == peer)
    }

    #[test]
    fn full_bucket_probes_least_recently_seen_disconnected_peer() {
        let (mut bucket, peers) = full_bucket(ConnectionType::NotConnected);
        bucket.on_connected(&Key::from(peers[0]));

        let pending = PeerId::random();
        let probed = bucket.entry(Key::from(pending)).insert(KademliaPeer::new(
            pending,
            vec![],
            ConnectionType::Connected,
        ));

        assert_eq!(probed, Some(peers[1]));
        assert!(!contains(&bucket, pending));
        assert!(std::matches!(
            bucket.entry(Key::from(pending)),
            KBucketEntry::Occupied(_)
        ));
        assert!(std::matches!(
            bucket.entry(Key::from(PeerId::random())),
            KBucketEntry::NoSlot
        ));
    }

    #[test]
    fn full_bucket_probes_unreachable_peer_first() {
        let (mut bucket, peers) = full_bucket(ConnectionType::NotConnected);
        bucket.nodes[5].connection = ConnectionType::CannotConnect;

        let pending = PeerId::random();
        let probed = bucket.entry(Key::from(pending)).insert(KademliaPeer::new(
            pending,
            vec![],
            ConnectionType::Connected,
        ));

        assert_eq!(probed, Some(peers[5]));
    }

    #[test]
    fn probing_bucket_is_not_revalidated() {
        let (mut bucket, peers) = full_bucket(ConnectionType::NotConnected);
        assert_eq!(bucket.peer_to_revalidate(), Some(peers[0]));

        let pending = PeerId::random();
        bucket.entry(Key::from(pending)).insert(KademliaPeer::new(
            pending,
            vec![],
            ConnectionType::Connected,
        ));
        assert_eq!(bucket.peer_to_revalidate(), None);

        bucket.pending.as_mut().unwrap().deadline = Instant::now();
        assert_eq!(bucket.peer_to_revalidate(), Some(peers[1]));
    }

    #[test]
    fn full_bucket_of_connected_peers_has_no_slot() {
        let (mut bucket, _) = full_bucket(ConnectionType::Connected);

        assert!(std::matches!(
            bucket.entry(Key::from(PeerId::random())),
            KBucketEntry::NoSlot
        ));
    }

    #[test]
    fn probed_peer_answering_keeps_its_slot() {
        let (mut bucket, peers) = full_bucket(ConnectionType::NotConnected);
        let pending = PeerId::random();
        bucket.entry(Key::from(pending)).insert(KademliaPeer::new(
            pending,
            vec![],
            ConnectionType::Connected,
        ));

        bucket.on_connected(&Key::from(peers[0]));

        assert!(bucket.pending.is_none());
        assert_eq!(bucket.nodes.last().unwrap().peer, peers[0]);
        assert!(!contains(&bucket, pending));
    }

    #[test]
    fn failed_probe_replaces_probed_peer() {
        let (mut bucket, peers) = full_bucket(ConnectionType::NotConnected);
        let pending = PeerId::random();
        bucket.entry(Key::from(pending)).insert(KademliaPeer::new(
            pending,
            vec![],
            ConnectionType::Connected,
        ));

        bucket.on_probe_failure(&Key::from(peers[1]));
        assert!(contains(&bucket, peers[0]));

        bucket.on_probe_failure(&Key::from(peers[0]));
        assert!(!contains(&bucket, peers[0]));
        assert_eq!(bucket.nodes.last().unwrap().peer, pending);
        assert!(bucket.pending.is_none());
    }

    #[test]
    fn expired_probe_replaces_probed_peer() {
        let (mut bucket, peers) = full_bucket(ConnectionType::NotConnected);
        let pending = PeerId::random();
        bucket.entry(Key::from(pending)).insert(KademliaPeer::new(
            pending,
            vec![],
            ConnectionType::Connected,
        ));

        bucket.pending.as_mut().unwrap().deadline = Instant::now();
        let _ = bucket.entry(Key::from(PeerId::random()));

        assert!(!contains(&bucket, peers[0]));
        assert_eq!(bucket.nodes.last().unwrap().peer, pending);
    }

    #[test]
    fn probed_peer_answering_after_deadline_keeps_its_slot() {
        let (mut bucket, peers) = full_bucket(ConnectionType::NotConnected);
        let pending = PeerId::random();
        bucket.entry(Key::from(pending)).insert(KademliaPeer::new(
            pending,
            vec![],
            ConnectionType::Connected,
        ));

        bucket.pending.as_mut().unwrap().deadline = Instant::now();
        assert!(bucket.on_connected(&Key::from(peers[0])).is_some());

        assert!(bucket.pending.is_none());
        assert_eq!(bucket.nodes.last().unwrap().peer, peers[0]);
        assert!(!contains(&bucket, pending));
    }

    #[test]
    fn reconnected_probed_peer_is_not_replaced() {
        let (mut bucket, peers) = full_bucket(ConnectionType::NotConnected);
        let pending = PeerId::random();
        bucket.entry(Key::from(pending)).insert(KademliaPeer::new(
            pending,
            vec![],
            ConnectionType::Connected,
        ));

        match bucket.entry(Key::from(peers[0])) {
            KBucketEntry::Occupied(entry) => entry.connection = ConnectionType::Connected,
            state => panic!("invalid state for `KBucketEntry`: {state:?}"),
        }
        bucket.on_probe_failure(&Key::from(peers[0]));

        assert!(contains(&bucket, peers[0]));
        assert!(!contains(&bucket, pending));
        assert!(bucket.pending.is_none());
    }
}
