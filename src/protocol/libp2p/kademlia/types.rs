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

// Note: This is coming from the external construct_uint crate.
#![allow(clippy::manual_div_ceil)]

//! Kademlia types.

use crate::{
    protocol::libp2p::kademlia::schema, transport::manager::address::is_global_multiaddr, PeerId,
};

use multiaddr::Multiaddr;

use sha2::digest::array::Array;

use sha2::{digest::typenum::U32, Digest, Sha256};
use uint::*;

use std::{
    borrow::Borrow,
    collections::HashSet,
    hash::{Hash, Hasher},
};

/// Maximum number of addresses to store for a peer.
pub(super) const MAX_ADDRESSES: usize = 32;

/// Maximum total size of the addresses returned for a peer.
///
/// Remote peers choose these addresses, so the bound keeps one peer from filling a response.
/// 96 bytes is the encoded size of `/dns/<48-char host>/tcp/<port>/wss/p2p/<Ed25519 peer ID>`
/// (50 + 3 + 2 + 41 bytes). 20 peers with [`MAX_ADDRESSES`] such addresses fit a 70 KiB message.
const MAX_ADDRESSES_SIZE: usize = MAX_ADDRESSES * 96;

construct_uint! {
    /// 256-bit unsigned integer.
    pub(super) struct U256(4);
}

/// A `Key` in the DHT keyspace with preserved preimage.
///
/// Keys in the DHT keyspace identify both the participating nodes, as well as
/// the records stored in the DHT.
///
/// `Key`s have an XOR metric as defined in the Kademlia paper, i.e. the bitwise XOR of
/// the hash digests, interpreted as an integer. See [`Key::distance`].
#[derive(Clone, Debug)]
pub struct Key<T: Clone> {
    preimage: T,
    bytes: KeyBytes,
}

impl<T: Clone> Key<T> {
    /// Constructs a new `Key` by running the given value through a random
    /// oracle.
    ///
    /// The preimage of type `T` is preserved.
    /// See [`Key::into_preimage`] for more details.
    pub fn new(preimage: T) -> Key<T>
    where
        T: Borrow<[u8]>,
    {
        let bytes = KeyBytes::new(preimage.borrow());
        Key { preimage, bytes }
    }

    /// Convert [`Key`] into its preimage.
    pub fn into_preimage(self) -> T {
        self.preimage
    }

    /// Computes the distance of the keys according to the XOR metric.
    pub fn distance<U>(&self, other: &U) -> Distance
    where
        U: AsRef<KeyBytes>,
    {
        self.bytes.distance(other)
    }

    /// Returns the uniquely determined key with the given distance to `self`.
    ///
    /// This implements the following equivalence:
    ///
    /// `self xor other = distance <==> other = self xor distance`
    #[cfg(test)]
    pub fn for_distance(&self, d: Distance) -> KeyBytes {
        self.bytes.for_distance(d)
    }

    /// Generate key from `KeyBytes` with a random preimage.
    ///
    /// Only used for testing
    #[cfg(test)]
    pub fn from_bytes(bytes: KeyBytes, preimage: T) -> Key<T> {
        Self { bytes, preimage }
    }
}

impl<T: Clone> From<Key<T>> for KeyBytes {
    fn from(key: Key<T>) -> KeyBytes {
        key.bytes
    }
}

impl From<PeerId> for Key<PeerId> {
    fn from(p: PeerId) -> Self {
        let bytes = KeyBytes(Sha256::digest(p.to_bytes()));
        Key { preimage: p, bytes }
    }
}

impl From<Vec<u8>> for Key<Vec<u8>> {
    fn from(b: Vec<u8>) -> Self {
        Key::new(b)
    }
}

impl<T: Clone> AsRef<KeyBytes> for Key<T> {
    fn as_ref(&self) -> &KeyBytes {
        &self.bytes
    }
}

impl<T: Clone, U: Clone> PartialEq<Key<U>> for Key<T> {
    fn eq(&self, other: &Key<U>) -> bool {
        self.bytes == other.bytes
    }
}

impl<T: Clone> Eq for Key<T> {}

impl<T: Clone> Hash for Key<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.bytes.0.hash(state);
    }
}

/// The raw bytes of a key in the DHT keyspace.
#[derive(PartialEq, Eq, Clone, Debug)]
pub struct KeyBytes(Array<u8, U32>);

impl KeyBytes {
    /// Creates a new key in the DHT keyspace by running the given
    /// value through a random oracle.
    pub fn new<T>(value: T) -> Self
    where
        T: Borrow<[u8]>,
    {
        KeyBytes(Sha256::digest(value.borrow()))
    }

    /// Computes the distance of the keys according to the XOR metric.
    pub fn distance<U>(&self, other: &U) -> Distance
    where
        U: AsRef<KeyBytes>,
    {
        let a = U256::from_big_endian(self.0.as_slice());
        let b = U256::from_big_endian(other.as_ref().0.as_slice());
        Distance(a ^ b)
    }

    /// Returns the uniquely determined key with the given distance to `self`.
    ///
    /// This implements the following equivalence:
    ///
    /// `self xor other = distance <==> other = self xor distance`
    #[cfg(test)]
    pub fn for_distance(&self, d: Distance) -> KeyBytes {
        let key_int = U256::from_big_endian(self.0.as_slice()) ^ d.0;
        KeyBytes(Array::from(key_int.to_big_endian()))
    }
}

impl AsRef<KeyBytes> for KeyBytes {
    fn as_ref(&self) -> &KeyBytes {
        self
    }
}

/// A distance between two keys in the DHT keyspace.
#[derive(Copy, Clone, PartialEq, Eq, Default, PartialOrd, Ord, Debug)]
pub struct Distance(pub(super) U256);

impl Distance {
    /// Returns the integer part of the base 2 logarithm of the [`Distance`].
    ///
    /// Returns `None` if the distance is zero.
    pub fn ilog2(&self) -> Option<u32> {
        (256 - self.0.leading_zeros()).checked_sub(1)
    }
}

/// Connection type to peer.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ConnectionType {
    /// Sender does not have a connection to peer.
    NotConnected,

    /// Sender is connected to the peer.
    Connected,

    /// Sender has recently been connected to the peer.
    CanConnect,

    /// Sender is unable to connect to the peer.
    CannotConnect,
}

impl TryFrom<i32> for ConnectionType {
    type Error = ();

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(ConnectionType::NotConnected),
            1 => Ok(ConnectionType::Connected),
            2 => Ok(ConnectionType::CanConnect),
            3 => Ok(ConnectionType::CannotConnect),
            _ => Err(()),
        }
    }
}

impl From<ConnectionType> for i32 {
    fn from(connection: ConnectionType) -> Self {
        match connection {
            ConnectionType::NotConnected => 0,
            ConnectionType::Connected => 1,
            ConnectionType::CanConnect => 2,
            ConnectionType::CannotConnect => 3,
        }
    }
}

/// Kademlia peer.
#[derive(Debug, Clone)]
pub struct KademliaPeer {
    /// Peer key.
    pub(super) key: Key<PeerId>,

    /// Peer ID.
    pub(super) peer: PeerId,

    /// Known addresses of peer, best first.
    pub(super) addresses: Vec<Multiaddr>,

    /// Connection type.
    pub(super) connection: ConnectionType,
}

impl KademliaPeer {
    /// Create new [`KademliaPeer`].
    pub fn new(peer: PeerId, addresses: Vec<Multiaddr>, connection: ConnectionType) -> Self {
        Self {
            peer,
            addresses,
            connection,
            key: Key::from(peer),
        }
    }

    /// Returns the best addresses of the peer, bounded in number and in total size.
    pub fn addresses(&self) -> Vec<Multiaddr> {
        let mut addresses: Vec<_> = self.addresses.iter().take(MAX_ADDRESSES).cloned().collect();
        let mut size: usize = addresses.iter().map(Multiaddr::len).sum();

        // Drop the longest first, so oversized addresses can't crowd out the others.
        while size > MAX_ADDRESSES_SIZE {
            let longest = (0..addresses.len())
                .max_by_key(|&index| addresses[index].len())
                .expect("size is non-zero; qed");
            size -= addresses.remove(longest).len();
        }

        addresses
    }

    /// Remove non-global addresses of the peer.
    pub(super) fn retain_global_addresses(&mut self) {
        self.addresses.retain(is_global_multiaddr);
    }
}

impl TryFrom<&schema::kademlia::Peer> for KademliaPeer {
    type Error = ();

    fn try_from(record: &schema::kademlia::Peer) -> Result<Self, Self::Error> {
        let peer = PeerId::from_bytes(&record.id).map_err(|_| ())?;

        let mut seen = HashSet::new();
        let mut addresses: Vec<_> = record
            .addrs
            .iter()
            .filter_map(|address| Multiaddr::try_from(address.clone()).ok())
            .filter(|address| seen.insert(address.clone()))
            .collect();
        addresses.sort_by_key(|address| !is_global_multiaddr(address));
        addresses.truncate(MAX_ADDRESSES);

        Ok(KademliaPeer {
            key: Key::from(peer),
            peer,
            addresses,
            connection: ConnectionType::try_from(record.connection)?,
        })
    }
}

impl From<&KademliaPeer> for schema::kademlia::Peer {
    fn from(peer: &KademliaPeer) -> Self {
        schema::kademlia::Peer {
            id: peer.peer.to_bytes(),
            addrs: peer.addresses().iter().map(|address| address.to_vec()).collect(),
            connection: peer.connection.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multiaddr::Protocol;

    fn dns_address(len: usize) -> Multiaddr {
        Multiaddr::empty().with(Protocol::Dns("a".repeat(len).into()))
    }

    #[test]
    fn addresses_bounded_in_size() {
        let small = "/ip4/1.1.1.1/tcp/30333".parse::<Multiaddr>().unwrap();
        let medium = dns_address(MAX_ADDRESSES_SIZE / 2);
        let peer = KademliaPeer::new(
            PeerId::random(),
            vec![
                dns_address(MAX_ADDRESSES_SIZE - 16),
                medium.clone(),
                small.clone(),
            ],
            ConnectionType::NotConnected,
        );

        let mut addresses = peer.addresses();
        addresses.sort_by_key(Multiaddr::len);
        assert_eq!(addresses, vec![small, medium]);
        assert_eq!(schema::kademlia::Peer::from(&peer).addrs.len(), 2);
    }

    #[test]
    fn addresses_keep_their_order() {
        let private = "/ip4/10.0.0.1/tcp/30333".parse::<Multiaddr>().unwrap();
        let public = "/ip4/1.1.1.1/tcp/30333".parse::<Multiaddr>().unwrap();
        let peer = KademliaPeer::new(
            PeerId::random(),
            vec![private.clone(), public.clone()],
            ConnectionType::NotConnected,
        );
        assert_eq!(peer.addresses(), vec![private.clone(), public.clone()]);

        let record = schema::kademlia::Peer {
            addrs: [&private, &public, &private].iter().map(|address| address.to_vec()).collect(),
            ..(&peer).into()
        };
        let received = KademliaPeer::try_from(&record).unwrap();
        assert_eq!(received.addresses(), vec![public, private]);
    }

    #[test]
    fn addresses_bounded_in_number() {
        let peer = KademliaPeer::new(
            PeerId::random(),
            (0..2 * MAX_ADDRESSES)
                .map(|port| format!("/ip4/1.1.1.1/tcp/{port}").parse().unwrap())
                .collect(),
            ConnectionType::NotConnected,
        );

        assert_eq!(peer.addresses().len(), MAX_ADDRESSES);
    }
}
