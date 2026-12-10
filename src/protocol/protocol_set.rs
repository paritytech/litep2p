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

use crate::{
    codec::ProtocolCodec,
    error::SubstreamError,
    protocol::{
        connection::{ConnectionHandle, Permit},
        transport_service::SubstreamKeepAlive,
        Direction, TransportEvent,
    },
    substream::Substream,
    transport::{
        manager::{InboundProtocol, ProtocolRegistry, TransportManagerEvent},
        Endpoint,
    },
    types::{protocol::ProtocolName, ConnectionId, SubstreamId},
    PeerId,
};

use futures::Stream;
use multiaddr::Multiaddr;
use tokio::sync::mpsc::{channel, Receiver, Sender};

#[cfg(any(feature = "quic", feature = "webrtc", feature = "websocket"))]
use std::sync::atomic::Ordering;
use std::{
    collections::HashMap,
    fmt::Debug,
    pin::Pin,
    sync::{atomic::AtomicUsize, Arc},
    task::{Context, Poll},
};

/// Logging target for the file.
const LOG_TARGET: &str = "litep2p::protocol-set";

/// Events emitted by the underlying transport protocols.
#[derive(Debug)]
pub enum InnerTransportEvent {
    /// Connection established to `peer`.
    ConnectionEstablished {
        /// Peer ID.
        peer: PeerId,

        /// Connection ID.
        connection: ConnectionId,

        /// Endpoint.
        endpoint: Endpoint,

        /// Handle for communicating with the connection.
        sender: ConnectionHandle,
    },

    /// Connection closed.
    ConnectionClosed {
        /// Peer ID.
        peer: PeerId,

        /// Connection ID.
        connection: ConnectionId,
    },

    /// Failed to dial peer.
    ///
    /// This is reported to that protocol which initiated the connection.
    DialFailure {
        /// Peer ID.
        peer: PeerId,

        /// Dialed addresses.
        addresses: Vec<Multiaddr>,
    },

    /// Substream opened for `peer`.
    SubstreamOpened {
        /// Peer ID.
        peer: PeerId,

        /// Protocol name.
        ///
        /// One protocol handler may handle multiple sub-protocols (such as `/ipfs/identify/1.0.0`
        /// and `/ipfs/identify/push/1.0.0`) or it may have aliases which should be handled by
        /// the same protocol handler. When the substream is sent from transport to the protocol
        /// handler, the protocol name that was used to negotiate the substream is also sent so
        /// the protocol can handle the substream appropriately.
        protocol: ProtocolName,

        /// Fallback name.
        ///
        /// If the substream was negotiated using a fallback name of the main protocol,
        /// `fallback` is `Some`.
        fallback: Option<ProtocolName>,

        /// Substream direction.
        ///
        /// Informs the protocol whether the substream is inbound (opened by the remote node)
        /// or outbound (opened by the local node). This allows the protocol to distinguish
        /// between the two types of substreams and execute correct code for the substream.
        ///
        /// Outbound substreams also contain the substream ID which allows the protocol to
        /// distinguish between different outbound substreams.
        direction: Direction,

        /// Connection ID.
        connection_id: ConnectionId,

        /// Substream.
        substream: Substream,

        /// Permit that was held while this substream was opening. Must be dropped by
        /// [`TransportService`](crate::protocol::TransportService) once connection is upgraded.
        opening_permit: Permit,
    },

    /// Failed to open substream.
    ///
    /// Substream open failures are reported only for outbound substreams.
    SubstreamOpenFailure {
        /// Substream ID.
        substream: SubstreamId,

        /// Error that occurred when the substream was being opened.
        error: SubstreamError,
    },
}

impl From<InnerTransportEvent> for TransportEvent {
    fn from(event: InnerTransportEvent) -> Self {
        match event {
            InnerTransportEvent::DialFailure { peer, addresses } =>
                TransportEvent::DialFailure { peer, addresses },
            InnerTransportEvent::SubstreamOpened {
                peer,
                protocol,
                fallback,
                direction,
                substream,
                ..
            } => TransportEvent::SubstreamOpened {
                peer,
                protocol,
                fallback,
                direction,
                substream,
            },
            InnerTransportEvent::SubstreamOpenFailure { substream, error } =>
                TransportEvent::SubstreamOpenFailure { substream, error },
            event => panic!("cannot convert {event:?}"),
        }
    }
}

/// Events emitted by the installed protocols to transport.
#[derive(Debug, Clone)]
pub enum ProtocolCommand {
    /// Open substream.
    OpenSubstream {
        /// Protocol name.
        protocol: ProtocolName,

        /// Fallback names.
        ///
        /// If the protocol has changed its name but wishes to support the old name(s), it must
        /// provide the old protocol names in `fallback_names`. These are fed into
        /// `multistream-select` which them attempts to negotiate a protocol for the substream
        /// using one of the provided names and if the substream is negotiated successfully, will
        /// report back the actual protocol name that was negotiated, in case the protocol
        /// needs to deal with the old version of the protocol in different way compared to
        /// the new version.
        fallback_names: Vec<ProtocolName>,

        /// Substream ID.
        ///
        /// Protocol allocates an ephemeral ID for outbound substreams which allows it to track
        /// the state of its pending substream. The ID is given back to protocol in
        /// [`TransportEvent::SubstreamOpened`]/[`TransportEvent::SubstreamOpenFailure`].
        ///
        /// This allows the protocol to distinguish inbound substreams from outbound substreams
        /// and associate incoming substreams with whatever logic it has.
        substream_id: SubstreamId,

        /// Connection ID.
        connection_id: ConnectionId,

        /// Connection permit.
        ///
        /// `Permit` allows the connection to be kept open while the permit is held and it is given
        /// to the substream to hold once it has been opened. When the substream is dropped, the
        /// permit is dropped and the connection may be closed if no other permit is being
        /// held.
        permit: Permit,

        /// Whether this susbtream should keep the connection alive until it exists. I.e., whether
        /// it should store the permit above, or drop it once the substream is opened.
        keep_alive: SubstreamKeepAlive,
    },

    /// Forcibly close the connection, even if other protocols have substreams open over it.
    ForceClose,
}

/// Supported protocol information.
///
/// Each connection gets a copy of [`ProtocolSet`] which allows it to interact
/// directly with installed protocols.
pub struct ProtocolSet {
    /// Installed protocols, shared with the transport manager and other connections.
    protocols: ProtocolRegistry,

    /// TX channel for reporting the closed connection to the transport manager.
    mgr_tx: Sender<TransportManagerEvent>,

    /// Handle given to protocols for opening substreams over this connection.
    connection: ConnectionHandle,

    /// RX channel for commands sent by protocols over `connection`.
    rx: Receiver<ProtocolCommand>,

    /// Counter shared by all connections for allocating substream IDs.
    #[allow(unused)]
    next_substream_id: Arc<AtomicUsize>,

    /// Whether the connection was reported as established and not yet as closed.
    ///
    /// If set on drop, the connection is removed from `protocols`.
    established: bool,
}

impl ProtocolSet {
    pub fn new(
        connection_id: ConnectionId,
        mgr_tx: Sender<TransportManagerEvent>,
        next_substream_id: Arc<AtomicUsize>,
        protocols: ProtocolRegistry,
    ) -> Self {
        let (tx, rx) = channel(256);

        ProtocolSet {
            rx,
            mgr_tx,
            protocols,
            next_substream_id,
            connection: ConnectionHandle::new(connection_id, tx),
            established: false,
        }
    }

    /// Try to acquire permit to keep the connection open.
    pub fn try_get_permit(&mut self) -> Option<Permit> {
        self.connection.try_get_permit()
    }

    /// Get next substream ID.
    #[cfg(any(feature = "quic", feature = "webrtc", feature = "websocket"))]
    pub fn next_substream_id(&self) -> SubstreamId {
        SubstreamId::from(self.next_substream_id.fetch_add(1usize, Ordering::Relaxed))
    }

    /// Get the list of all supported protocols with corresponding keep-alive settings.
    pub fn protocols_with_keep_alives(&self) -> Arc<HashMap<ProtocolName, SubstreamKeepAlive>> {
        self.protocols.keep_alives()
    }

    /// Report to `protocol` that substream was opened for `peer`.
    ///
    /// `substream` builds the substream with the codec of the protocol it's reported to and, if
    /// that protocol keeps connections alive, the permit to hold for the substream's lifetime.
    pub async fn report_substream_open(
        &mut self,
        peer: PeerId,
        protocol: ProtocolName,
        direction: Direction,
        substream: impl FnOnce(ProtocolCodec, Option<Permit>) -> Substream,
        opening_permit: Permit,
    ) -> Result<(), SubstreamError> {
        tracing::debug!(target: LOG_TARGET, %protocol, ?peer, ?direction, "substream opened");

        let Some((main_protocol, protocol_context)) = self.protocols.get(&protocol) else {
            tracing::debug!(target: LOG_TARGET, %protocol, ?peer, "protocol unregistered, dropping substream");
            return Ok(());
        };

        // The holder of the name may have changed to a client-mode protocol during negotiation.
        if direction == Direction::Inbound && protocol_context.inbound == InboundProtocol::Deny {
            tracing::debug!(target: LOG_TARGET, %protocol, ?peer, "inbound denied, dropping substream");
            return Ok(());
        }

        let lifetime_permit = protocol_context.keep_alive.then(|| opening_permit.clone());
        let event = InnerTransportEvent::SubstreamOpened {
            peer,
            fallback: (main_protocol != protocol).then_some(protocol),
            protocol: main_protocol,
            direction,
            substream: substream(protocol_context.codec, lifetime_permit),
            connection_id: *self.connection.connection_id(),
            opening_permit,
        };

        let _ = protocol_context.tx.send(event).await;

        Ok(())
    }

    /// Get codec used by the protocol, if it's registered.
    #[cfg(any(test, feature = "fuzz"))]
    pub fn protocol_codec(&self, protocol: &ProtocolName) -> Option<ProtocolCodec> {
        self.protocols.get(protocol).map(|(_, context)| context.codec)
    }

    /// Report to `protocol` that connection failed to open substream for `peer`.
    pub async fn report_substream_open_failure(
        &mut self,
        protocol: ProtocolName,
        substream: SubstreamId,
        error: SubstreamError,
    ) -> crate::Result<()> {
        tracing::debug!(
            target: LOG_TARGET,
            %protocol,
            ?substream,
            ?error,
            "failed to open substream",
        );

        if let Some((_, context)) = self.protocols.get(&protocol) {
            let _ = context
                .tx
                .send(InnerTransportEvent::SubstreamOpenFailure { substream, error })
                .await;
        }

        Ok(())
    }

    async fn report_to(
        protocols: Vec<(ProtocolName, Sender<InnerTransportEvent>)>,
        event: impl Fn() -> InnerTransportEvent,
    ) {
        let futures = protocols.into_iter().map(|(_, tx)| {
            let event = event();
            async move {
                let _ = tx.send(event).await;
            }
        });

        futures::future::join_all(futures).await;
    }

    /// Report to protocols that a connection was established.
    pub(crate) async fn report_connection_established(&mut self, peer: PeerId, endpoint: Endpoint) {
        let connection_handle = self.connection.downgrade();
        // protocols registered later get the downgraded handle, so it doesn't keep the connection
        // open
        let protocols =
            self.protocols.add_connection(peer, endpoint.clone(), self.connection.clone());
        self.established = true;

        Self::report_to(protocols, || InnerTransportEvent::ConnectionEstablished {
            peer,
            connection: endpoint.connection_id(),
            endpoint: endpoint.clone(),
            sender: connection_handle.clone(),
        })
        .await;
    }

    /// Report to protocols that a connection was closed.
    pub(crate) async fn report_connection_closed(
        &mut self,
        peer: PeerId,
        connection_id: ConnectionId,
    ) -> crate::Result<()> {
        self.established = false;
        Self::report_to(self.protocols.remove_connection(connection_id), || {
            InnerTransportEvent::ConnectionClosed {
                peer,
                connection: connection_id,
            }
        })
        .await;

        // Ensure the manager receives the connection closed event. Otherwise, the
        // manager will think the connection is still open, while the underlying
        // protocols and raw connection are closed.
        self.mgr_tx
            .send(TransportManagerEvent::ConnectionClosed {
                peer,
                connection: connection_id,
            })
            .await
            .map_err(From::from)
    }
}

impl Drop for ProtocolSet {
    fn drop(&mut self) {
        // the connection ended without reporting the close, e.g. its task panicked
        if self.established {
            self.protocols.remove_connection(*self.connection.connection_id());
        }
    }
}

impl Stream for ProtocolSet {
    type Item = ProtocolCommand;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{mock::substream::MockSubstream, transport::manager::ProtocolContext};
    use std::collections::HashSet;

    #[tokio::test]
    async fn fallback_is_provided() {
        let (tx, _rx) = channel(64);
        let (tx1, _rx1) = channel(64);

        let mut protocol_set = ProtocolSet::new(
            ConnectionId::from(0usize),
            tx,
            Default::default(),
            HashMap::from_iter([(
                ProtocolName::from("/notif/1"),
                ProtocolContext {
                    tx: tx1,
                    codec: ProtocolCodec::Identity(32),
                    fallback_names: vec![
                        ProtocolName::from("/notif/1/fallback/1"),
                        ProtocolName::from("/notif/1/fallback/2"),
                    ],
                    keep_alive: SubstreamKeepAlive::Yes,
                    inbound: InboundProtocol::Accept,
                },
            )])
            .into(),
        );

        assert_eq!(
            protocol_set
                .protocols_with_keep_alives()
                .keys()
                .cloned()
                .collect::<HashSet<_>>(),
            HashSet::from([
                ProtocolName::from("/notif/1"),
                ProtocolName::from("/notif/1/fallback/1"),
                ProtocolName::from("/notif/1/fallback/2"),
            ]),
        );

        let permit = protocol_set.try_get_permit().unwrap();
        protocol_set
            .report_substream_open(
                PeerId::random(),
                ProtocolName::from("/notif/1/fallback/2"),
                Direction::Inbound,
                |_, _| {
                    Substream::new_mock(
                        PeerId::random(),
                        SubstreamId::from(0usize),
                        Box::new(MockSubstream::new()),
                    )
                },
                permit,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn inbound_negotiation_denied() {
        let (tx, _rx) = channel(64);
        let (tx1, _rx1) = channel(64);
        let (tx2, _rx2) = channel(64);

        let protocol_set = ProtocolSet::new(
            ConnectionId::from(0usize),
            tx,
            Default::default(),
            HashMap::from_iter([
                (
                    ProtocolName::from("/kad/1"),
                    ProtocolContext {
                        tx: tx1,
                        codec: ProtocolCodec::UnsignedVarint(None),
                        fallback_names: vec![ProtocolName::from("/kad/1/fallback")],
                        keep_alive: SubstreamKeepAlive::Yes,
                        inbound: InboundProtocol::Deny,
                    },
                ),
                (
                    ProtocolName::from("/notif/1"),
                    ProtocolContext {
                        tx: tx2,
                        codec: ProtocolCodec::Identity(32),
                        fallback_names: vec![ProtocolName::from("/notif/1/fallback")],
                        keep_alive: SubstreamKeepAlive::Yes,
                        inbound: InboundProtocol::Accept,
                    },
                ),
            ])
            .into(),
        );

        // the denied protocol and its fallback are not offered to remote peers, which makes
        // `multistream-select` reject them on inbound substreams
        assert_eq!(
            protocol_set
                .protocols_with_keep_alives()
                .keys()
                .cloned()
                .collect::<HashSet<_>>(),
            HashSet::from([
                ProtocolName::from("/notif/1"),
                ProtocolName::from("/notif/1/fallback"),
            ]),
        );

        // the protocol is still installed so that it can open outbound substreams
        assert!(std::matches!(
            protocol_set.protocol_codec(&ProtocolName::from("/kad/1/fallback")),
            Some(ProtocolCodec::UnsignedVarint(None))
        ));
    }

    #[tokio::test]
    async fn main_protocol_reported_if_main_protocol_negotiated() {
        let (tx, _rx) = channel(64);
        let (tx1, mut rx1) = channel(64);

        let mut protocol_set = ProtocolSet::new(
            ConnectionId::from(0usize),
            tx,
            Default::default(),
            HashMap::from_iter([(
                ProtocolName::from("/notif/1"),
                ProtocolContext {
                    tx: tx1,
                    codec: ProtocolCodec::Identity(32),
                    fallback_names: vec![
                        ProtocolName::from("/notif/1/fallback/1"),
                        ProtocolName::from("/notif/1/fallback/2"),
                    ],
                    keep_alive: SubstreamKeepAlive::Yes,
                    inbound: InboundProtocol::Accept,
                },
            )])
            .into(),
        );

        let permit = protocol_set.try_get_permit().unwrap();
        protocol_set
            .report_substream_open(
                PeerId::random(),
                ProtocolName::from("/notif/1"),
                Direction::Inbound,
                |_, _| {
                    Substream::new_mock(
                        PeerId::random(),
                        SubstreamId::from(0usize),
                        Box::new(MockSubstream::new()),
                    )
                },
                permit,
            )
            .await
            .unwrap();

        match rx1.recv().await.unwrap() {
            InnerTransportEvent::SubstreamOpened {
                protocol, fallback, ..
            } => {
                assert!(fallback.is_none());
                assert_eq!(protocol, ProtocolName::from("/notif/1"));
            }
            _ => panic!("invalid event received"),
        }
    }

    #[tokio::test]
    async fn fallback_is_reported_to_protocol() {
        let (tx, _rx) = channel(64);
        let (tx1, mut rx1) = channel(64);

        let mut protocol_set = ProtocolSet::new(
            ConnectionId::from(0usize),
            tx,
            Default::default(),
            HashMap::from_iter([(
                ProtocolName::from("/notif/1"),
                ProtocolContext {
                    tx: tx1,
                    codec: ProtocolCodec::Identity(32),
                    fallback_names: vec![
                        ProtocolName::from("/notif/1/fallback/1"),
                        ProtocolName::from("/notif/1/fallback/2"),
                    ],
                    keep_alive: SubstreamKeepAlive::Yes,
                    inbound: InboundProtocol::Accept,
                },
            )])
            .into(),
        );

        let permit = protocol_set.try_get_permit().unwrap();
        protocol_set
            .report_substream_open(
                PeerId::random(),
                ProtocolName::from("/notif/1/fallback/2"),
                Direction::Inbound,
                |_, _| {
                    Substream::new_mock(
                        PeerId::random(),
                        SubstreamId::from(0usize),
                        Box::new(MockSubstream::new()),
                    )
                },
                permit,
            )
            .await
            .unwrap();

        match rx1.recv().await.unwrap() {
            InnerTransportEvent::SubstreamOpened {
                protocol, fallback, ..
            } => {
                assert_eq!(fallback, Some(ProtocolName::from("/notif/1/fallback/2")));
                assert_eq!(protocol, ProtocolName::from("/notif/1"));
            }
            _ => panic!("invalid event received"),
        }
    }

    #[tokio::test]
    async fn connection_established_with_closed_protocol() {
        let (tx, _rx) = channel(64);
        let (tx1, rx1) = channel(64);
        let (tx2, mut rx2) = channel(64);

        let mut protocol_set = ProtocolSet::new(
            ConnectionId::from(0usize),
            tx,
            Default::default(),
            HashMap::from_iter([
                (
                    ProtocolName::from("/notif/1"),
                    ProtocolContext {
                        tx: tx1,
                        codec: ProtocolCodec::Identity(32),
                        fallback_names: Vec::new(),
                        keep_alive: SubstreamKeepAlive::Yes,
                        inbound: InboundProtocol::Accept,
                    },
                ),
                (
                    ProtocolName::from("/notif/2"),
                    ProtocolContext {
                        tx: tx2,
                        codec: ProtocolCodec::Identity(32),
                        fallback_names: Vec::new(),
                        keep_alive: SubstreamKeepAlive::Yes,
                        inbound: InboundProtocol::Accept,
                    },
                ),
            ])
            .into(),
        );
        drop(rx1);

        protocol_set
            .report_connection_established(
                PeerId::random(),
                Endpoint::dialer(Multiaddr::empty(), ConnectionId::from(0usize)),
            )
            .await;

        let handle = match rx2.recv().await.unwrap() {
            InnerTransportEvent::ConnectionEstablished { sender, .. } => sender,
            event => panic!("invalid event received: {event:?}"),
        };
        assert!(protocol_set.try_get_permit().is_some());

        drop(handle);
        assert!(protocol_set.try_get_permit().is_none());
    }

    #[tokio::test]
    async fn substream_open_with_closed_protocol() {
        let (tx, _rx) = channel(64);
        let (tx1, rx1) = channel(64);

        let mut protocol_set = ProtocolSet::new(
            ConnectionId::from(0usize),
            tx,
            Default::default(),
            HashMap::from_iter([(
                ProtocolName::from("/notif/1"),
                ProtocolContext {
                    tx: tx1,
                    codec: ProtocolCodec::Identity(32),
                    fallback_names: vec![ProtocolName::from("/notif/1/fallback")],
                    keep_alive: SubstreamKeepAlive::Yes,
                    inbound: InboundProtocol::Accept,
                },
            )])
            .into(),
        );
        drop(rx1);

        let handle = protocol_set.connection.downgrade();
        let permit = protocol_set.try_get_permit().unwrap();
        drop(handle);

        protocol_set
            .report_substream_open(
                PeerId::random(),
                ProtocolName::from("/notif/1"),
                Direction::Inbound,
                |_, _| {
                    Substream::new_mock(
                        PeerId::random(),
                        SubstreamId::from(0usize),
                        Box::new(MockSubstream::new()),
                    )
                },
                permit,
            )
            .await
            .unwrap();

        assert!(protocol_set.try_get_permit().is_none());
    }

    #[tokio::test]
    async fn substream_open_failure_with_closed_protocol() {
        let (tx, _rx) = channel(64);
        let (tx1, rx1) = channel(64);

        let mut protocol_set = ProtocolSet::new(
            ConnectionId::from(0usize),
            tx,
            Default::default(),
            HashMap::from_iter([(
                ProtocolName::from("/notif/1"),
                ProtocolContext {
                    tx: tx1,
                    codec: ProtocolCodec::Identity(32),
                    fallback_names: Vec::new(),
                    keep_alive: SubstreamKeepAlive::Yes,
                    inbound: InboundProtocol::Accept,
                },
            )])
            .into(),
        );
        drop(rx1);

        protocol_set
            .report_substream_open_failure(
                ProtocolName::from("/notif/1"),
                SubstreamId::from(0usize),
                SubstreamError::ConnectionClosed,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn connection_closed_with_closed_protocol() {
        let (tx, mut rx) = channel(64);
        let (tx1, rx1) = channel(64);

        let mut protocol_set = ProtocolSet::new(
            ConnectionId::from(0usize),
            tx,
            Default::default(),
            HashMap::from_iter([(
                ProtocolName::from("/notif/1"),
                ProtocolContext {
                    tx: tx1,
                    codec: ProtocolCodec::Identity(32),
                    fallback_names: Vec::new(),
                    keep_alive: SubstreamKeepAlive::Yes,
                    inbound: InboundProtocol::Accept,
                },
            )])
            .into(),
        );
        drop(rx1);

        protocol_set
            .report_connection_closed(PeerId::random(), ConnectionId::from(0usize))
            .await
            .unwrap();

        assert!(std::matches!(
            rx.try_recv(),
            Ok(TransportManagerEvent::ConnectionClosed { .. })
        ));
    }

    #[tokio::test]
    async fn unregistered_protocol_is_dropped() {
        let (tx, _rx) = channel(64);
        let (tx1, mut rx1) = channel(64);
        let protocol = ProtocolName::from("/notif/1");
        let registry = ProtocolRegistry::from(HashMap::from_iter([(
            protocol.clone(),
            ProtocolContext {
                tx: tx1.clone(),
                codec: ProtocolCodec::Identity(32),
                fallback_names: Vec::new(),
                keep_alive: SubstreamKeepAlive::Yes,
                inbound: InboundProtocol::Accept,
            },
        )]));

        let mut protocol_set = ProtocolSet::new(
            ConnectionId::from(0usize),
            tx,
            Default::default(),
            registry.clone(),
        );
        assert!(registry.remove(&protocol, &tx1));

        assert!(protocol_set.protocols_with_keep_alives().is_empty());
        assert!(protocol_set.protocol_codec(&protocol).is_none());

        let permit = protocol_set.try_get_permit().unwrap();
        protocol_set
            .report_substream_open(
                PeerId::random(),
                protocol,
                Direction::Inbound,
                |_, _| {
                    Substream::new_mock(
                        PeerId::random(),
                        SubstreamId::from(0usize),
                        Box::new(MockSubstream::new()),
                    )
                },
                permit,
            )
            .await
            .unwrap();
        assert!(rx1.try_recv().is_err());
    }

    #[tokio::test]
    async fn open_failure_of_unregistered_protocol_is_dropped() {
        let (tx, _rx) = channel(64);
        let (tx1, mut rx1) = channel(64);
        let protocol = ProtocolName::from("/notif/1");
        let registry = ProtocolRegistry::from(HashMap::from_iter([(
            protocol.clone(),
            ProtocolContext {
                tx: tx1.clone(),
                codec: ProtocolCodec::Identity(32),
                fallback_names: Vec::new(),
                keep_alive: SubstreamKeepAlive::Yes,
                inbound: InboundProtocol::Accept,
            },
        )]));

        let mut protocol_set = ProtocolSet::new(
            ConnectionId::from(0usize),
            tx,
            Default::default(),
            registry.clone(),
        );
        assert!(registry.remove(&protocol, &tx1));

        protocol_set
            .report_substream_open_failure(
                protocol,
                SubstreamId::from(0usize),
                SubstreamError::ConnectionClosed,
            )
            .await
            .unwrap();
        assert!(rx1.try_recv().is_err());
    }

    async fn yamux_pair() -> (crate::yamux::Stream, crate::yamux::Stream) {
        use futures::future::poll_fn;

        let (client_io, server_io) = futures_ringbuf::Endpoint::pair(1 << 16, 1 << 16);
        let mut client = crate::yamux::Connection::new(
            client_io,
            crate::yamux::Config::default(),
            crate::yamux::Mode::Client,
        );
        let mut server = crate::yamux::Connection::new(
            server_io,
            crate::yamux::Config::default(),
            crate::yamux::Mode::Server,
        );
        let outbound = poll_fn(|cx| client.poll_new_outbound(cx)).await.unwrap();
        tokio::spawn(
            async move { while poll_fn(|cx| client.poll_next_inbound(cx)).await.is_some() {} },
        );
        let (inbound_tx, inbound_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = inbound_tx.send(poll_fn(|cx| server.poll_next_inbound(cx)).await);
            while poll_fn(|cx| server.poll_next_inbound(cx)).await.is_some() {}
        });

        let mut outbound = outbound;
        futures::AsyncWriteExt::write_all(&mut outbound, b"x").await.unwrap();
        let mut inbound = inbound_rx.await.unwrap().unwrap().unwrap();
        let mut byte = [0u8; 1];
        futures::AsyncReadExt::read_exact(&mut inbound, &mut byte).await.unwrap();

        (outbound, inbound)
    }

    fn tcp_substream(stream: crate::yamux::Stream, codec: ProtocolCodec) -> Substream {
        Substream::new_tcp(
            PeerId::random(),
            SubstreamId::from(0usize),
            crate::transport::tcp::Substream::new(
                tokio_util::compat::FuturesAsyncReadCompatExt::compat(stream),
                crate::BandwidthSink::new(),
                None,
            ),
            codec,
        )
    }

    fn protocol_context(tx: Sender<InnerTransportEvent>, codec: ProtocolCodec) -> ProtocolContext {
        ProtocolContext {
            tx,
            codec,
            fallback_names: Vec::new(),
            keep_alive: SubstreamKeepAlive::Yes,
            inbound: InboundProtocol::Accept,
        }
    }

    // Service A is dropped and service B registers the same name while the connection reports a
    // substream negotiated for A.
    #[tokio::test]
    async fn reregistered_protocol_gets_substream_with_its_codec() {
        use futures::StreamExt;

        let (tx, _rx) = channel(64);
        let (tx_a, _rx_a) = channel(64);
        let (tx_b, mut rx_b) = channel(64);
        let protocol = ProtocolName::from("/notif/1");
        let registry = ProtocolRegistry::from(HashMap::from_iter([(
            protocol.clone(),
            protocol_context(tx_a.clone(), ProtocolCodec::Identity(32)),
        )]));
        let mut protocol_set = ProtocolSet::new(
            ConnectionId::from(0usize),
            tx,
            Default::default(),
            registry.clone(),
        );
        let (outbound, inbound) = yamux_pair().await;

        assert!(registry.remove(&protocol, &tx_a));
        registry.insert(
            protocol.clone(),
            protocol_context(tx_b, ProtocolCodec::UnsignedVarint(Some(64))),
        );

        let permit = protocol_set.try_get_permit().unwrap();
        protocol_set
            .report_substream_open(
                PeerId::random(),
                protocol,
                Direction::Inbound,
                |codec, _| tcp_substream(outbound, codec),
                permit,
            )
            .await
            .unwrap();

        let Ok(InnerTransportEvent::SubstreamOpened { mut substream, .. }) = rx_b.try_recv() else {
            panic!("service B didn't receive the substream");
        };
        futures::SinkExt::send(&mut substream, bytes::Bytes::from_static(b"hello"))
            .await
            .unwrap();

        let mut remote = tcp_substream(inbound, ProtocolCodec::UnsignedVarint(Some(64)));
        assert_eq!(remote.next().await.unwrap().unwrap(), &b"hello"[..]);
    }

    #[tokio::test]
    async fn inbound_substream_not_delivered_to_reregistered_deny_protocol() {
        let (tx, _rx) = channel(64);
        let (tx_a, _rx_a) = channel(64);
        let (tx_b, mut rx_b) = channel(64);
        let protocol = ProtocolName::from("/kad/1");
        let registry = ProtocolRegistry::from(HashMap::from_iter([(
            protocol.clone(),
            protocol_context(tx_a.clone(), ProtocolCodec::UnsignedVarint(None)),
        )]));
        let mut protocol_set = ProtocolSet::new(
            ConnectionId::from(0usize),
            tx,
            Default::default(),
            registry.clone(),
        );

        assert!(registry.remove(&protocol, &tx_a));
        registry.insert(
            protocol.clone(),
            ProtocolContext {
                inbound: InboundProtocol::Deny,
                ..protocol_context(tx_b, ProtocolCodec::UnsignedVarint(None))
            },
        );

        for direction in [
            Direction::Inbound,
            Direction::Outbound(SubstreamId::from(1usize)),
        ] {
            let permit = protocol_set.try_get_permit().unwrap();
            protocol_set
                .report_substream_open(
                    PeerId::random(),
                    protocol.clone(),
                    direction,
                    |_, _| {
                        Substream::new_mock(
                            PeerId::random(),
                            SubstreamId::from(0usize),
                            Box::new(MockSubstream::new()),
                        )
                    },
                    permit,
                )
                .await
                .unwrap();
        }

        assert!(std::matches!(
            rx_b.try_recv(),
            Ok(InnerTransportEvent::SubstreamOpened {
                direction: Direction::Outbound(_),
                ..
            })
        ));
        assert!(rx_b.try_recv().is_err());
    }

    #[tokio::test]
    async fn connection_dropped_without_close_is_not_reported_to_later_protocols() {
        let registry = ProtocolRegistry::default();
        let connection_id = ConnectionId::from(0usize);
        let mut protocol_set = ProtocolSet::new(
            connection_id,
            channel(64).0,
            Default::default(),
            registry.clone(),
        );
        protocol_set
            .report_connection_established(
                PeerId::random(),
                Endpoint::listener(Multiaddr::empty(), connection_id),
            )
            .await;

        let (tx1, _rx1) = channel(64);
        let context = protocol_context(tx1, ProtocolCodec::UnsignedVarint(None));
        assert_eq!(
            registry.insert(ProtocolName::from("/notif/1"), context).len(),
            1
        );

        drop(protocol_set);
        let (tx2, _rx2) = channel(64);
        let context = protocol_context(tx2, ProtocolCodec::UnsignedVarint(None));
        assert!(registry.insert(ProtocolName::from("/notif/2"), context).is_empty());
    }

    #[tokio::test]
    async fn later_protocols_get_connections_in_the_order_they_were_established() {
        let registry = ProtocolRegistry::default();
        let mut protocol_sets = Vec::new();
        for id in [5usize, 3, 7, 1, 6, 2, 4, 0].map(ConnectionId::from) {
            let mut protocol_set =
                ProtocolSet::new(id, channel(64).0, Default::default(), registry.clone());
            protocol_set
                .report_connection_established(
                    PeerId::random(),
                    Endpoint::listener(Multiaddr::empty(), id),
                )
                .await;
            protocol_sets.push(protocol_set);
        }
        protocol_sets.remove(2);

        let (tx, _rx) = channel(64);
        let context = protocol_context(tx, ProtocolCodec::UnsignedVarint(None));
        let connections: Vec<_> = registry
            .insert(ProtocolName::from("/notif/1"), context)
            .into_iter()
            .map(|(_, endpoint, _)| endpoint.connection_id())
            .collect();
        assert_eq!(
            connections,
            [5usize, 3, 1, 6, 2, 4, 0].map(ConnectionId::from)
        );
    }
}
