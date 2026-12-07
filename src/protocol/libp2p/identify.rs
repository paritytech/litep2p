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

//! [`/ipfs/identify/1.0.0`](https://github.com/libp2p/specs/blob/master/identify/README.md) implementation.

use crate::{
    codec::ProtocolCodec,
    crypto::PublicKey,
    error::{Error, SubstreamError},
    protocol::{Direction, TransportEvent, TransportService},
    substream::Substream,
    transport::{manager::address::is_global_multiaddr, Endpoint},
    types::{protocol::ProtocolName, SubstreamId},
    utils::futures_stream::FuturesStream,
    PeerId, DEFAULT_CHANNEL_SIZE,
};

use futures::{future::BoxFuture, Stream, StreamExt};
use multiaddr::{Multiaddr, Protocol};
use prost::Message;
use tokio::sync::mpsc::{channel, Sender};
use tokio_stream::wrappers::ReceiverStream;

use std::{
    collections::{hash_map::Entry, HashMap, HashSet},
    net::{IpAddr, Ipv4Addr},
    time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

/// Log target for the file.
const LOG_TARGET: &str = "litep2p::ipfs::identify";

/// IPFS Identify protocol name
const PROTOCOL_NAME: &str = "/ipfs/id/1.0.0";

/// IPFS Identify push protocol name.
const _PUSH_PROTOCOL_NAME: &str = "/ipfs/id/push/1.0.0";

/// Default agent version.
const DEFAULT_AGENT: &str = "litep2p/1.0.0";

/// Size for `/ipfs/ping/1.0.0` payloads.
// TODO: https://github.com/paritytech/litep2p/issues/334 what is the max size?
const IDENTIFY_PAYLOAD_SIZE: usize = 4096;

/// Maximum number of listen addresses accepted from a peer.
const MAX_LISTEN_ADDRESSES: usize = 30;

/// Bounds how many of our dials a peer can direct at a single host.
const MAX_ADDRESSES_PER_HOST: usize = 4;

/// Wildcard DNS maps any name to any IP, so DNS names also share one budget.
const MAX_DNS_ADDRESSES: usize = 2 * MAX_ADDRESSES_PER_HOST;

/// litep2p identifies once per connected peer, rust-libp2p once per connection: at most two
/// connections, plus one replacing a closed primary without a `ConnectionClosed`.
const MAX_INBOUND_PER_PEER: usize = 3;

/// Peers identify once per connection and rust-libp2p re-identifies every 5 minutes, so a peer
/// sending more than `MAX_INBOUND_PER_PEER` requests within this window is looping.
const INBOUND_WINDOW: Duration = Duration::from_secs(10);

mod identify_schema {
    include!(concat!(env!("OUT_DIR"), "/identify.rs"));
}

/// Identify configuration.
pub struct Config {
    /// Protocol name.
    pub(crate) protocol: ProtocolName,

    /// Codec used by the protocol.
    pub(crate) codec: ProtocolCodec,

    /// TX channel for sending events to the user protocol.
    tx_event: Sender<IdentifyEvent>,

    // Public key of the local node, filled by `Litep2p`.
    pub(crate) public: Option<PublicKey>,

    /// Protocol version.
    pub(crate) protocol_version: String,

    /// User agent.
    pub(crate) user_agent: Option<String>,
}

impl Config {
    /// Create new [`Config`].
    ///
    /// Returns a config that is given to `Litep2pConfig` and an event stream for
    /// [`IdentifyEvent`]s.
    pub fn new(
        protocol_version: String,
        user_agent: Option<String>,
    ) -> (Self, Box<dyn Stream<Item = IdentifyEvent> + Send + Unpin>) {
        let (tx_event, rx_event) = channel(DEFAULT_CHANNEL_SIZE);

        (
            Self {
                tx_event,
                public: None,
                protocol_version,
                user_agent,
                codec: ProtocolCodec::UnsignedVarint(Some(IDENTIFY_PAYLOAD_SIZE)),
                protocol: ProtocolName::from(PROTOCOL_NAME),
            },
            Box::new(ReceiverStream::new(rx_event)),
        )
    }
}

/// Events emitted by Identify protocol.
#[derive(Debug)]
pub enum IdentifyEvent {
    /// Peer identified.
    PeerIdentified {
        /// Peer ID.
        peer: PeerId,

        /// Protocol version.
        protocol_version: Option<String>,

        /// User agent.
        user_agent: Option<String>,

        /// Supported protocols.
        supported_protocols: HashSet<ProtocolName>,

        /// Observed address.
        observed_address: Multiaddr,

        /// Listen addresses.
        listen_addresses: Vec<Multiaddr>,
    },
}

/// Identify response received from remote.
struct IdentifyResponse {
    /// Remote peer ID.
    peer: PeerId,

    /// Protocol version.
    protocol_version: Option<String>,

    /// User agent.
    user_agent: Option<String>,

    /// Protocols supported by remote.
    supported_protocols: HashSet<String>,

    /// Remote's listen addresses.
    listen_addresses: Vec<Multiaddr>,

    /// Observed address.
    observed_address: Option<Multiaddr>,
}

/// Inbound requests of a peer, kept while it's connected or a response is pending.
#[derive(Default)]
struct InboundRequests {
    /// Responses being sent.
    pending: usize,

    /// When the requests of the last `INBOUND_WINDOW` were accepted.
    accepted: Vec<Instant>,
}

pub(crate) struct Identify {
    // Connection service.
    service: TransportService,

    /// TX channel for sending events to the user protocol.
    tx: Sender<IdentifyEvent>,

    /// Connected peers and their observed addresses.
    peers: HashMap<PeerId, Endpoint>,

    // Public key of the local node, filled by `Litep2p`.
    public: PublicKey,

    /// Local peer ID.
    local_peer_id: PeerId,

    /// Protocol version.
    protocol_version: String,

    /// User agent.
    user_agent: String,

    /// Pending outbound substreams.
    pending_outbound: FuturesStream<BoxFuture<'static, crate::Result<IdentifyResponse>>>,

    /// Pending inbound substreams.
    pending_inbound: FuturesStream<BoxFuture<'static, PeerId>>,

    /// Inbound requests per peer.
    inbound_per_peer: HashMap<PeerId, InboundRequests>,
}

impl Identify {
    /// Create new [`Identify`] protocol.
    pub(crate) fn new(service: TransportService, config: Config) -> Self {
        // The public key is always supplied by litep2p and is the one
        // used to identify the local peer.
        let public = config.public.expect("public key to always be supplied by litep2p; qed");
        let local_peer_id = public.to_peer_id();

        Self {
            service,
            tx: config.tx_event,
            peers: HashMap::new(),
            public,
            local_peer_id,
            protocol_version: config.protocol_version,
            user_agent: config.user_agent.unwrap_or(DEFAULT_AGENT.to_string()),
            pending_inbound: FuturesStream::new(),
            inbound_per_peer: HashMap::new(),
            pending_outbound: FuturesStream::new(),
        }
    }

    /// Connection established to remote peer.
    fn on_connection_established(&mut self, peer: PeerId, endpoint: Endpoint) -> crate::Result<()> {
        tracing::trace!(target: LOG_TARGET, ?peer, ?endpoint, "connection established");

        self.peers.insert(peer, endpoint);
        self.service.open_substream(peer)?;

        Ok(())
    }

    /// Connection closed to remote peer.
    fn on_connection_closed(&mut self, peer: PeerId) {
        tracing::trace!(target: LOG_TARGET, ?peer, "connection closed");

        self.peers.remove(&peer);

        // A reconnecting peer identifies again and must be answered.
        if let Entry::Occupied(mut inbound) = self.inbound_per_peer.entry(peer) {
            inbound.get_mut().accepted.clear();
            if inbound.get().pending == 0 {
                inbound.remove();
            }
        }
    }

    /// Accept an inbound request unless the peer has too many pending or recent ones.
    fn accept_inbound(&mut self, peer: PeerId, now: Instant) -> bool {
        let inbound = self.inbound_per_peer.entry(peer).or_default();
        inbound.accepted.retain(|at| now.duration_since(*at) < INBOUND_WINDOW);

        if inbound.pending.max(inbound.accepted.len()) >= MAX_INBOUND_PER_PEER {
            return false;
        }

        inbound.pending += 1;
        inbound.accepted.push(now);
        true
    }

    /// Inbound substream opened.
    fn on_inbound_substream(
        &mut self,
        peer: PeerId,
        protocol: ProtocolName,
        mut substream: Substream,
    ) {
        tracing::trace!(
            target: LOG_TARGET,
            ?peer,
            ?protocol,
            "inbound substream opened"
        );

        if !self.accept_inbound(peer, Instant::now()) {
            tracing::debug!(
                target: LOG_TARGET,
                ?peer,
                "too many inbound identify requests, dropping substream",
            );
            return;
        }

        let observed_addr = match self.peers.get(&peer) {
            Some(endpoint) => Some(endpoint.address().to_vec()),
            None => {
                tracing::warn!(
                    target: LOG_TARGET,
                    ?peer,
                    %protocol,
                    "inbound identify substream opened for peer who doesn't exist",
                );
                None
            }
        };

        let listen_addrs = local_addresses(
            self.service.public_addresses().get_addresses(),
            self.service.listen_addresses(),
        );

        let mut identify = identify_schema::Identify {
            protocol_version: Some(self.protocol_version.clone()),
            agent_version: Some(self.user_agent.clone()),
            public_key: Some(self.public.to_protobuf_encoding()),
            listen_addrs: listen_addrs
                .iter()
                .take(MAX_LISTEN_ADDRESSES)
                .map(Multiaddr::to_vec)
                .collect(),
            observed_addr,
            protocols: self
                .service
                .advertised_protocols()
                .into_iter()
                .map(|protocol| protocol.to_string())
                .collect(),
        };

        while identify.encoded_len() > IDENTIFY_PAYLOAD_SIZE
            && identify.listen_addrs.pop().is_some()
        {}

        if identify.encoded_len() > IDENTIFY_PAYLOAD_SIZE {
            tracing::warn!(
                target: LOG_TARGET,
                ?peer,
                size = identify.encoded_len(),
                "identify response exceeds the payload size without listen addresses",
            );
        }

        tracing::trace!(
            target: LOG_TARGET,
            ?peer,
            ?identify,
            "sending identify response",
        );

        let mut msg = Vec::with_capacity(identify.encoded_len());
        identify.encode(&mut msg).expect("`msg` to have enough capacity");

        self.pending_inbound.push(Box::pin(async move {
            let response = async move {
                substream.send_framed(msg.into()).await?;
                substream.close().await;
                Ok::<_, SubstreamError>(())
            };

            match tokio::time::timeout(Duration::from_secs(10), response).await {
                Err(error) => {
                    tracing::debug!(
                        target: LOG_TARGET,
                        ?peer,
                        ?error,
                        "timed out while sending ipfs identify response",
                    );
                }
                Ok(Err(error)) => {
                    tracing::debug!(
                        target: LOG_TARGET,
                        ?peer,
                        ?error,
                        "failed to send ipfs identify response",
                    );
                }
                Ok(Ok(())) => {}
            }

            peer
        }))
    }

    /// Inbound substream finished.
    fn on_inbound_finished(&mut self, peer: PeerId) {
        if let Entry::Occupied(mut inbound) = self.inbound_per_peer.entry(peer) {
            inbound.get_mut().pending -= 1;
            if inbound.get().pending == 0 && !self.peers.contains_key(&peer) {
                inbound.remove();
            }
        }
    }

    /// Outbound substream opened.
    fn on_outbound_substream(
        &mut self,
        peer: PeerId,
        protocol: ProtocolName,
        substream_id: SubstreamId,
        mut substream: Substream,
    ) {
        tracing::trace!(
            target: LOG_TARGET,
            ?peer,
            ?protocol,
            ?substream_id,
            "outbound substream opened"
        );

        let local_peer_id = self.local_peer_id;

        self.pending_outbound.push(Box::pin(async move {
            let payload =
                match tokio::time::timeout(Duration::from_secs(10), substream.next()).await {
                    Err(_) => return Err(Error::Timeout),
                    Ok(None) =>
                        return Err(Error::SubstreamError(SubstreamError::ReadFailure(Some(
                            substream_id,
                        )))),
                    Ok(Some(Err(error))) => return Err(error.into()),
                    Ok(Some(Ok(payload))) => payload,
                };

            let info = identify_schema::Identify::decode(payload.to_vec().as_slice()).map_err(
                |err| {
                    tracing::debug!(target: LOG_TARGET, ?peer, ?err, "peer identified provided undecodable identify response");
                    err
                })?;

            tracing::trace!(target: LOG_TARGET, ?peer, ?info, "peer identified");

            let listen_addresses = parse_listen_addresses(peer, info.listen_addrs);

            let observed_address = info
                .observed_addr
                .and_then(|address| parse_observed_address(peer, local_peer_id, address));

            let protocol_version = info.protocol_version;
            let user_agent = info.agent_version;

            Ok(IdentifyResponse {
                peer,
                protocol_version,
                user_agent,
                supported_protocols: HashSet::from_iter(info.protocols),
                observed_address,
                listen_addresses,
            })
        }));
    }

    /// Start [`Identify`] event loop.
    pub async fn run(mut self) {
        tracing::debug!(target: LOG_TARGET, "starting identify event loop");

        loop {
            tokio::select! {
                event = self.service.next() => match event {
                    None => {
                        tracing::warn!(target: LOG_TARGET, "transport service stream ended, terminating identify event loop");
                        return
                    },
                    Some(TransportEvent::ConnectionEstablished { peer, endpoint }) => {
                        let _ = self.on_connection_established(peer, endpoint);
                    }
                    Some(TransportEvent::ConnectionClosed { peer }) => {
                        self.on_connection_closed(peer);
                    }
                    Some(TransportEvent::SubstreamOpened {
                        peer,
                        protocol,
                        direction,
                        substream,
                        ..
                    }) => match direction {
                        Direction::Inbound => self.on_inbound_substream(peer, protocol, substream),
                        Direction::Outbound(substream_id) => self.on_outbound_substream(peer, protocol, substream_id, substream),
                    },
                    _ => {}
                },
                Some(peer) = self.pending_inbound.next(), if !self.pending_inbound.is_empty() => {
                    self.on_inbound_finished(peer);
                }
                event = self.pending_outbound.next(), if !self.pending_outbound.is_empty() => match event {
                    Some(Ok(response)) => {
                        let _ = self.tx
                            .send(IdentifyEvent::PeerIdentified {
                                peer: response.peer,
                                protocol_version: response.protocol_version,
                                user_agent: response.user_agent,
                                supported_protocols: response.supported_protocols.into_iter().map(From::from).collect(),
                                observed_address: response.observed_address.unwrap_or(Multiaddr::empty()),
                                listen_addresses: response.listen_addresses,
                            })
                            .await;
                    }
                    Some(Err(error)) => tracing::debug!(target: LOG_TARGET, ?error, "failed to read ipfs identify response"),
                    None => {}
                }
            }
        }
    }
}

/// Public addresses first, then global and other listen addresses, each once, ending with the
/// local peer ID, with at most `MAX_ADDRESSES_PER_HOST` per host and `MAX_DNS_ADDRESSES` DNS names
/// since receivers keep no more.
fn local_addresses(public: Vec<Multiaddr>, listen: HashSet<Multiaddr>) -> Vec<Multiaddr> {
    let mut listen: Vec<_> = listen
        .into_iter()
        .filter(|address| {
            std::matches!(address.iter().last(), Some(Protocol::P2p(_)))
                && !public.contains(address)
        })
        .collect();
    listen.sort_by_key(|address| !is_global_multiaddr(address));

    let mut addresses = public;
    addresses.extend(listen);

    let mut hosts = Vec::new();
    let mut dns = 0;
    addresses.retain(|address| {
        let host = Host::from(address);
        let mut keep =
            hosts.iter().filter(|known| **known == host).count() < MAX_ADDRESSES_PER_HOST;
        if keep && std::matches!(host, Host::Dns(_)) {
            dns += 1;
            keep = dns <= MAX_DNS_ADDRESSES;
        }
        hosts.push(host);
        keep
    });
    addresses
}

fn parse_listen_addresses(peer: PeerId, addresses: Vec<Vec<u8>>) -> Vec<Multiaddr> {
    let mut seen = HashSet::new();
    let mut per_host = HashMap::<Host, usize>::new();
    let mut dns = 0;

    addresses
        .into_iter()
        .filter_map(|address| parse_listen_address(peer, address))
        .filter(|address| seen.insert(address.clone()))
        .filter(|address| {
            let count = per_host.entry(Host::from(address)).or_default();
            *count += 1;
            if *count > MAX_ADDRESSES_PER_HOST {
                tracing::debug!(
                    target: LOG_TARGET,
                    ?peer,
                    ?address,
                    "peer identified provided too many listen addresses for one host",
                );
                return false;
            }
            true
        })
        .filter(|address| {
            if !std::matches!(Host::from(address), Host::Dns(_)) {
                return true;
            }
            dns += 1;
            if dns > MAX_DNS_ADDRESSES {
                tracing::debug!(
                    target: LOG_TARGET,
                    ?peer,
                    ?address,
                    "peer identified provided too many DNS listen addresses",
                );
                return false;
            }
            true
        })
        .take(MAX_LISTEN_ADDRESSES)
        .collect()
}

fn parse_listen_address(peer: PeerId, address: Vec<u8>) -> Option<Multiaddr> {
    let mut address = Multiaddr::try_from(address).ok()?;

    if let Some(Protocol::P2p(peer_id)) = address.iter().last() {
        if peer_id != peer.into() {
            tracing::debug!(
                target: LOG_TARGET,
                ?peer,
                ?address,
                "peer identified provided listen address with incorrect peer ID",
            );
            return None;
        }
        address.pop();
    }

    let nested_peer_id = address.iter().any(|protocol| std::matches!(protocol, Protocol::P2p(_)));
    if nested_peer_id || !is_dialable(&address) {
        tracing::debug!(
            target: LOG_TARGET,
            ?peer,
            ?address,
            "peer identified provided undialable listen address",
        );
        return None;
    }

    Some(address.with(Protocol::P2p(peer.into())))
}

fn parse_observed_address(
    peer: PeerId,
    local_peer_id: PeerId,
    address: Vec<u8>,
) -> Option<Multiaddr> {
    let address = Multiaddr::try_from(address).ok()?;

    if !is_dialable(&address) {
        tracing::debug!(
            target: LOG_TARGET,
            ?peer,
            ?address,
            "peer identified provided undialable observed address",
        );
        return None;
    }

    if let Some(Protocol::P2p(peer_id)) = address.iter().last() {
        if peer_id != local_peer_id.into() {
            tracing::debug!(
                target: LOG_TARGET,
                ?peer,
                ?address,
                "peer identified provided observed address with peer ID not matching our peer ID",
            );
            return None;
        }
    }

    Some(address)
}

/// Host of a dialable address: one IP, with IPv4-mapped IPv6 as IPv4, or one DNS name.
///
/// Nothing wider, since an honest node can have several IPv6 addresses in one /64 and several DNS
/// names. Names are resolved only when dialed, so the per-host limit binds IP literals; DNS names
/// are bounded by `MAX_DNS_ADDRESSES` and whole-/64 hosts by `MAX_LISTEN_ADDRESSES`.
#[derive(PartialEq, Eq, Hash)]
enum Host {
    Ip(IpAddr),
    Dns(String),
    Other,
}

impl From<&Multiaddr> for Host {
    fn from(address: &Multiaddr) -> Self {
        match address.iter().next() {
            Some(Protocol::Ip4(ip)) => Host::Ip(ip.into()),
            Some(Protocol::Ip6(ip)) => Host::Ip(ip.to_canonical()),
            Some(Protocol::Dns(name) | Protocol::Dns4(name) | Protocol::Dns6(name)) =>
                Host::Dns(name.trim_end_matches('.').to_ascii_lowercase()),
            _ => Host::Other,
        }
    }
}

fn is_dialable(address: &Multiaddr) -> bool {
    let mut iter = address.iter();
    let valid_host = match iter.next() {
        Some(Protocol::Ip4(ip)) => is_dialable_ip(ip.into()),
        Some(Protocol::Ip6(ip)) => is_dialable_ip(ip.to_canonical()),
        // The resolver returns an IP literal as is, bypassing the IP checks and the per-host limit.
        Some(Protocol::Dns(name) | Protocol::Dns4(name) | Protocol::Dns6(name)) =>
            name.trim_end_matches('.').parse::<IpAddr>().is_err(),
        _ => false,
    };

    valid_host
        && std::matches!(iter.next(), Some(Protocol::Tcp(port) | Protocol::Udp(port)) if port != 0)
}

fn is_dialable_ip(ip: IpAddr) -> bool {
    !ip.is_unspecified() && !ip.is_multicast() && ip != Ipv4Addr::BROADCAST
}
