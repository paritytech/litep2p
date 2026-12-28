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

//! [`/ipfs/kad/1.0.0`](https://github.com/libp2p/specs/blob/master/kad-dht/README.md) implementation.

use crate::{
    error::{Error, ImmediateDialError, SubstreamError},
    protocol::{
        libp2p::kademlia::{
            executor::{QueryContext, QueryExecutor, QueryResult},
            message::KademliaMessage,
            query::{QueryAction, QueryEngine},
            routing_table::RoutingTable,
            store::{MemoryStore, MemoryStoreAction},
            types::{ConnectionType, KademliaPeer, Key, MAX_ADDRESSES},
        },
        Direction, TransportEvent, TransportService,
    },
    substream::Substream,
    transport::manager::address::is_global_multiaddr,
    types::SubstreamId,
    PeerId,
};

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use multiaddr::Multiaddr;
use tokio::sync::mpsc::{error::TrySendError, Receiver, Sender};

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub use config::{Config, ConfigBuilder, KademliaMode};
pub use handle::{
    IncomingRecordValidationMode, KademliaCommand, KademliaEvent, KademliaHandle, Quorum,
    RemoteAddressMode, RoutingTableUpdateMode,
};
pub use query::QueryId;
pub use record::{ContentProvider, Key as RecordKey, PeerRecord, Record};

/// Logging target for the file.
const LOG_TARGET: &str = "litep2p::ipfs::kademlia";

/// Parallelism factor, `α`.
const PARALLELISM_FACTOR: usize = 3;

mod bucket;
mod config;
mod executor;
mod handle;
mod message;
mod query;
mod record;
mod routing_table;
mod store;
mod types;

mod schema {
    pub(super) mod kademlia {
        include!(concat!(env!("OUT_DIR"), "/kademlia.rs"));
    }
}

/// Peer action.
#[derive(Debug, Clone)]
#[allow(clippy::enum_variant_names)]
enum PeerAction {
    /// Find nodes (and values/providers) as part of `FIND_NODE`/`GET_VALUE`/`GET_PROVIDERS` query.
    // TODO: may be a better naming would be `SendFindRequest`?
    SendFindNode(QueryId),

    /// Send `PUT_VALUE` message to peer.
    SendPutValue(QueryId, Bytes),

    /// Send `ADD_PROVIDER` message to peer.
    SendAddProvider(QueryId, Bytes),
}

impl PeerAction {
    fn query_id(&self) -> QueryId {
        match self {
            PeerAction::SendFindNode(query_id) => *query_id,
            PeerAction::SendPutValue(query_id, _) => *query_id,
            PeerAction::SendAddProvider(query_id, _) => *query_id,
        }
    }
}

/// Peer context.
#[derive(Default)]
struct PeerContext {
    /// Pending action, if any.
    pending_actions: HashMap<SubstreamId, PeerAction>,
}

impl PeerContext {
    /// Add pending action for peer.
    pub fn add_pending_action(&mut self, substream_id: SubstreamId, action: PeerAction) {
        self.pending_actions.insert(substream_id, action);
    }
}

/// Main Kademlia object.
pub(crate) struct Kademlia {
    /// Transport service.
    // Must precede `event_tx`: names are unregistered before `KademliaHandle::shutdown` returns.
    service: TransportService,

    /// Local Kademlia key.
    local_key: Key<PeerId>,

    /// Connected peers,
    peers: HashMap<PeerId, PeerContext>,

    /// TX channel for sending events to `KademliaHandle`.
    event_tx: Sender<KademliaEvent>,

    /// RX channel for receiving commands from `KademliaHandle`.
    cmd_rx: Receiver<KademliaCommand>,

    /// Next query ID.
    next_query_id: Arc<AtomicUsize>,

    /// Routing table.
    routing_table: RoutingTable,

    /// Replication factor.
    replication_factor: usize,

    /// Maximum size of a message.
    max_message_size: usize,

    /// Record store.
    store: MemoryStore,

    /// Pending outbound substreams.
    pending_substreams: HashMap<SubstreamId, PeerId>,

    /// Pending dials.
    pending_dials: HashMap<PeerId, Vec<PeerAction>>,

    /// Routing table update mode.
    update_mode: RoutingTableUpdateMode,

    /// Operating mode.
    mode: KademliaMode,

    /// Incoming records validation mode.
    validation_mode: IncomingRecordValidationMode,

    /// Default record TTL.
    record_ttl: Duration,

    /// Remote address mode.
    remote_address_mode: RemoteAddressMode,

    /// Query engine.
    engine: QueryEngine,

    /// Query executor.
    executor: QueryExecutor,
}

impl Kademlia {
    /// Create new [`Kademlia`].
    pub(crate) fn new(service: TransportService, config: Config) -> Self {
        let local_peer_id = service.local_peer_id();
        let local_key = Key::from(service.local_peer_id());
        let routing_table = RoutingTable::new(local_key.clone());
        let store = MemoryStore::with_config(local_peer_id, config.memory_store_config);

        let mut kademlia = Self {
            service,
            routing_table,
            peers: HashMap::new(),
            cmd_rx: config.cmd_rx,
            next_query_id: config.next_query_id,
            store,
            event_tx: config.event_tx,
            local_key,
            pending_dials: HashMap::new(),
            executor: QueryExecutor::new(),
            pending_substreams: HashMap::new(),
            update_mode: config.update_mode,
            mode: config.mode,
            validation_mode: config.validation_mode,
            record_ttl: config.record_ttl,
            remote_address_mode: config.remote_address_mode,
            replication_factor: config.replication_factor,
            max_message_size: config.max_message_size,
            engine: QueryEngine::new(local_peer_id, config.replication_factor, PARALLELISM_FACTOR),
        };

        for (peer, addresses) in config.known_peers {
            tracing::trace!(target: LOG_TARGET, ?peer, ?addresses, "add bootstrap peer");

            if kademlia.service.add_preferred_address(&peer, addresses.into_iter()) > 0 {
                kademlia.add_known_peer(peer);
            }
        }

        kademlia
    }

    /// Allocate next query ID.
    fn next_query_id(&mut self) -> QueryId {
        let query_id = self.next_query_id.fetch_add(1, Ordering::Relaxed);

        QueryId(query_id)
    }

    /// Get the closest routing table peers to `target` that have known addresses.
    fn closest<K: Clone>(&self, target: &Key<K>) -> Vec<KademliaPeer> {
        self.closest_with(target, |_| true)
    }

    /// Get the closest routing table peers to `target` that have addresses we may share.
    fn closest_for_remote<K: Clone>(&self, target: &Key<K>) -> Vec<KademliaPeer> {
        let global_only = self.remote_address_mode != RemoteAddressMode::All;

        self.closest_with(target, |address| {
            !global_only || is_global_multiaddr(address)
        })
    }

    fn closest_with<K: Clone>(
        &self,
        target: &Key<K>,
        filter: impl Fn(&Multiaddr) -> bool,
    ) -> Vec<KademliaPeer> {
        self.routing_table
            .closest(target)
            .filter_map(|entry| {
                let addresses: Vec<_> = self
                    .service
                    .addresses(&entry.peer, usize::MAX)
                    .into_iter()
                    .filter(&filter)
                    .take(MAX_ADDRESSES)
                    .collect();

                (!addresses.is_empty())
                    .then(|| KademliaPeer::new(entry.peer, addresses, entry.connection))
            })
            .take(self.replication_factor)
            .collect()
    }

    /// Add `peer` to the routing table if its addresses are known.
    fn add_known_peer(&mut self, peer: PeerId) {
        if self.service.addresses(&peer, 1).is_empty() {
            tracing::debug!(target: LOG_TARGET, ?peer, "no known addresses for routing table peer");
            return;
        }

        self.routing_table.add_known_peer(peer, self.connection_type(&peer));
    }

    fn connection_type(&self, peer: &PeerId) -> ConnectionType {
        self.peers
            .get(peer)
            .map_or(ConnectionType::NotConnected, |_| ConnectionType::Connected)
    }

    /// Connection established to remote peer.
    fn on_connection_established(&mut self, peer: PeerId) {
        tracing::trace!(target: LOG_TARGET, ?peer, "connection established");

        self.routing_table.on_connection_established(Key::from(peer));

        // Peers without pending actions are not added to `self.peers`, as they may not support
        // our Kademlia protocol.
        let Some(actions) = self.pending_dials.remove(&peer) else {
            return;
        };

        // A runtime instance learns about existing connections before the queued event arrives and
        // may have already opened substreams to the peer.
        let mut context = self.peers.remove(&peer).unwrap_or_default();

        for action in actions {
            match self.service.open_substream(peer) {
                Ok(substream_id) => {
                    self.pending_substreams.insert(substream_id, peer);
                    context.add_pending_action(substream_id, action);
                }
                Err(error) => {
                    tracing::debug!(
                        target: LOG_TARGET,
                        ?peer,
                        ?action,
                        ?error,
                        "connection established to peer but failed to open substream",
                    );

                    self.engine.register_peer_failure(action.query_id(), peer);
                }
            }
        }

        self.peers.insert(peer, context);
    }

    /// Disconnect peer from `Kademlia`.
    ///
    /// Peer is disconnected either because the substream was detected closed
    /// or because the connection was closed.
    ///
    /// The peer is kept in the routing table but its connection state is set
    /// as `NotConnected`, meaning it can be evicted from a k-bucket if another
    /// peer that shares the bucket connects.
    async fn disconnect_peer(&mut self, peer: PeerId, query: Option<QueryId>) {
        tracing::trace!(target: LOG_TARGET, ?peer, ?query, "disconnect peer");

        if let Some(query) = query {
            self.engine.register_peer_failure(query, peer);
        }

        // Apart from the failing query, we need to fail all other pending queries for the peer
        // being disconnected.
        if let Some(PeerContext { pending_actions }) = self.peers.remove(&peer) {
            pending_actions.into_iter().for_each(|(substream_id, action)| {
                self.pending_substreams.remove(&substream_id);

                // Don't report failure twice for the same `query_id` if it was already reported
                // above. (We can still have other pending queries for the peer that
                // need to be reported.)
                let query_id = action.query_id();
                if Some(query_id) != query {
                    self.engine.register_peer_failure(query_id, peer);
                }
            });
        }

        if let Some(node) = self.routing_table.get_mut(&Key::from(peer)) {
            node.connection = ConnectionType::NotConnected;
        }
    }

    /// Local node opened a substream to remote node.
    async fn on_outbound_substream(
        &mut self,
        peer: PeerId,
        substream_id: SubstreamId,
        substream: Substream,
    ) -> crate::Result<()> {
        tracing::trace!(
            target: LOG_TARGET,
            ?peer,
            ?substream_id,
            "outbound substream opened",
        );
        let _ = self.pending_substreams.remove(&substream_id);

        let pending_action = &mut self
            .peers
            .get_mut(&peer)
            // If we opened an outbound substream, we must have pending actions for the peer.
            .ok_or(Error::PeerDoesntExist(peer))?
            .pending_actions
            .remove(&substream_id);

        match pending_action.take() {
            None => {
                tracing::trace!(
                    target: LOG_TARGET,
                    ?peer,
                    ?substream_id,
                    "pending action doesn't exist for peer, closing substream",
                );

                let _ = substream.close().await;
                return Ok(());
            }
            Some(PeerAction::SendFindNode(query)) => {
                match self.engine.next_peer_action(&query, &peer) {
                    Some(QueryAction::SendMessage {
                        query,
                        peer,
                        message,
                    }) => {
                        tracing::trace!(target: LOG_TARGET, ?peer, ?query, "start sending message to peer");

                        self.executor.send_request_read_response(
                            peer,
                            Some(query),
                            message,
                            substream,
                        );
                    }
                    // query finished while the substream was being opened
                    None => {
                        let _ = substream.close().await;
                    }
                    action => {
                        tracing::warn!(target: LOG_TARGET, ?query, ?peer, ?action, "unexpected action for `FIND_NODE`");
                        let _ = substream.close().await;
                        debug_assert!(false);
                    }
                }
            }
            Some(PeerAction::SendPutValue(query, message)) => {
                tracing::trace!(target: LOG_TARGET, ?peer, "send `PUT_VALUE` message");

                self.executor.send_request_eat_response_failure(
                    peer,
                    Some(query),
                    message,
                    substream,
                );
                // TODO: replace this with `send_request_read_response` as part of
                // https://github.com/paritytech/litep2p/issues/429.
            }
            Some(PeerAction::SendAddProvider(query, message)) => {
                tracing::trace!(target: LOG_TARGET, ?peer, "send `ADD_PROVIDER` message");

                self.executor.send_message(peer, Some(query), message, substream);
            }
        }

        Ok(())
    }

    /// Remote opened a substream to local node.
    async fn on_inbound_substream(&mut self, peer: PeerId, substream: Substream) {
        tracing::trace!(target: LOG_TARGET, ?peer, "inbound substream opened");

        if let KademliaMode::Client = self.mode {
            tracing::trace!(target: LOG_TARGET, ?peer, "ignoring inbound substream in client mode");
            let _ = substream.close().await;
            return;
        }

        // Ensure peer entry exists to treat peer as [`ConnectionType::Connected`].
        // when inserting into the routing table.
        self.peers.entry(peer).or_default();

        self.executor.read_message(peer, None, substream);
    }

    /// Register the addresses of the peers discovered in a query response and inform the user.
    ///
    /// Discovered peers are not inserted into the routing table as they haven't proven
    /// they operate in server mode; they remain usable as query candidates.
    fn register_discovered_peers(&mut self, peers: &[KademliaPeer]) {
        let local_peer_id = self.service.local_peer_id();
        let mut discovered = Vec::with_capacity(peers.len());

        for info in peers.iter().filter(|peer| peer.peer != local_peer_id) {
            self.service.add_known_address(&info.peer, info.addresses().into_iter());
            discovered.push(info.peer);
        }

        if !discovered.is_empty() {
            self.report_remote_triggered_event(KademliaEvent::PeersDiscovered {
                peers: discovered,
            });
        }
    }

    /// Insert a peer that answered one of our queries, proving it operates in server mode,
    /// into the routing table if the update mode is automatic.
    fn insert_proven_server(&mut self, proven: &KademliaPeer) {
        // inform user about the routing table update, regardless of what the routing table update
        // mode is
        self.report_remote_triggered_event(KademliaEvent::RoutingTableUpdate {
            peers: vec![proven.peer],
        });

        if std::matches!(self.update_mode, RoutingTableUpdateMode::Automatic) {
            self.add_known_peer(proven.peer);
        }
    }

    // Dropped if the user lags behind, so remote peers can't stall Kademlia (and with it every
    // connection delivering to its `TransportService`) on a slow consumer. Unsolicited events,
    // whose rate remote peers control, may only fill half of the channel so they can't crowd out
    // query results and routing table updates.
    fn report_remote_triggered_event(&self, event: KademliaEvent) {
        let unsolicited = std::matches!(
            event,
            KademliaEvent::IncomingRecord { .. } | KademliaEvent::IncomingProvider { .. }
        );
        if unsolicited && self.event_tx.capacity() <= self.event_tx.max_capacity() / 2 {
            tracing::debug!(target: LOG_TARGET, "event channel half full, dropping unsolicited event");
            return;
        }

        if let Err(TrySendError::Full(_)) = self.event_tx.try_send(event) {
            tracing::debug!(target: LOG_TARGET, "event channel clogged, dropping remote-triggered event");
        }
    }

    /// Send `response` to an inbound request, or drop the substream if it didn't fit into a
    /// message.
    fn send_response(&mut self, peer: PeerId, response: Option<Vec<u8>>, substream: Substream) {
        let Some(response) = response else {
            tracing::warn!(target: LOG_TARGET, ?peer, "response exceeds the maximum message size");
            return;
        };

        self.executor.send_message(peer, None, response.into(), substream);
    }

    /// Handle received message.
    async fn on_message_received(
        &mut self,
        peer: PeerId,
        query_id: Option<QueryId>,
        message: BytesMut,
        substream: Substream,
    ) -> crate::Result<()> {
        tracing::trace!(target: LOG_TARGET, ?peer, query = ?query_id, "handle message from peer");

        let Some(mut message) = KademliaMessage::from_bytes(message, self.replication_factor)
        else {
            if let Some(query_id) = query_id {
                self.engine.register_response_failure(query_id, peer);
            }
            return Err(Error::InvalidData);
        };
        if self.remote_address_mode == RemoteAddressMode::GlobalOnly {
            message.retain_global_addresses();
        }

        match message {
            KademliaMessage::FindNode { target, peers } => {
                match query_id {
                    Some(query_id) => {
                        tracing::trace!(
                            target: LOG_TARGET,
                            ?peer,
                            ?target,
                            query = ?query_id,
                            "handle `FIND_NODE` response",
                        );

                        // register the discovered peers and update routing table with the
                        // proven responder
                        self.register_discovered_peers(&peers);
                        if let Some(proven) = self.engine.register_response(
                            query_id,
                            peer,
                            KademliaMessage::FindNode { target, peers },
                        ) {
                            self.insert_proven_server(&proven);
                        }
                        substream.close().await;
                    }
                    None => {
                        tracing::trace!(
                            target: LOG_TARGET,
                            ?peer,
                            ?target,
                            "handle `FIND_NODE` request",
                        );

                        let response = KademliaMessage::find_node_response(
                            &target,
                            self.closest_for_remote(&Key::new(target.as_ref())),
                            self.max_message_size,
                        );
                        self.send_response(peer, response, substream);
                    }
                }
            }
            KademliaMessage::PutValue { record } => match query_id {
                Some(query_id) => {
                    tracing::trace!(
                        target: LOG_TARGET,
                        ?peer,
                        query = ?query_id,
                        record_key = ?record.key,
                        "handle `PUT_VALUE` response",
                    );

                    // update routing table with the proven responder
                    if let Some(proven) = self.engine.register_response(
                        query_id,
                        peer,
                        KademliaMessage::PutValue { record },
                    ) {
                        self.insert_proven_server(&proven);
                    }
                    substream.close().await;
                }
                None => {
                    tracing::trace!(
                        target: LOG_TARGET,
                        ?peer,
                        record_key = ?record.key,
                        "handle `PUT_VALUE` request",
                    );

                    if let IncomingRecordValidationMode::Automatic = self.validation_mode {
                        self.store.put(record.clone());
                    }

                    // Send ACK even if the record was/will be filtered out to not reveal any
                    // internal state.
                    let message = KademliaMessage::put_value_response(
                        record.key.clone(),
                        record.value.clone(),
                    );
                    self.executor.send_message_eat_failure(peer, None, message, substream);
                    // TODO: replace this with `send_message` as part of
                    // https://github.com/paritytech/litep2p/issues/429.

                    self.report_remote_triggered_event(KademliaEvent::IncomingRecord { record });
                }
            },
            KademliaMessage::GetRecord { key, record, peers } => {
                match (query_id, key) {
                    (Some(query_id), key) => {
                        tracing::trace!(
                            target: LOG_TARGET,
                            ?peer,
                            query = ?query_id,
                            ?peers,
                            ?record,
                            "handle `GET_VALUE` response",
                        );

                        // register the discovered peers and update routing table with the
                        // proven responder
                        self.register_discovered_peers(&peers);
                        if let Some(proven) = self.engine.register_response(
                            query_id,
                            peer,
                            KademliaMessage::GetRecord { key, record, peers },
                        ) {
                            self.insert_proven_server(&proven);
                        }

                        substream.close().await;
                    }
                    (None, Some(key)) => {
                        tracing::trace!(
                            target: LOG_TARGET,
                            ?peer,
                            ?key,
                            "handle `GET_VALUE` request",
                        );

                        let value = self.store.get(&key).cloned();
                        let closest_peers = self.closest_for_remote(&Key::new(key.as_ref()));

                        let response = KademliaMessage::get_value_response(
                            key,
                            closest_peers,
                            value,
                            self.max_message_size,
                        );
                        self.send_response(peer, response, substream);
                    }
                    (None, None) => tracing::debug!(
                        target: LOG_TARGET,
                        ?peer,
                        ?record,
                        ?peers,
                        "unable to handle `GET_RECORD` request with empty key",
                    ),
                }
            }
            KademliaMessage::AddProvider { key, mut providers } => {
                if let Some(query_id) = query_id {
                    tracing::debug!(
                        target: LOG_TARGET,
                        ?peer,
                        query = ?query_id,
                        "`ADD_PROVIDER` received as a query response",
                    );
                    self.engine.register_response_failure(query_id, peer);
                    return Ok(());
                }

                tracing::trace!(
                    target: LOG_TARGET,
                    ?peer,
                    ?key,
                    ?providers,
                    "handle `ADD_PROVIDER` message",
                );

                match (providers.len(), providers.pop()) {
                    (1, Some(provider)) => {
                        let addresses = provider.addresses();

                        if provider.peer == peer {
                            self.store.put_provider(
                                key.clone(),
                                ContentProvider {
                                    peer,
                                    addresses: addresses.clone(),
                                },
                            );

                            self.report_remote_triggered_event(KademliaEvent::IncomingProvider {
                                provided_key: key,
                                provider: ContentProvider {
                                    peer: provider.peer,
                                    addresses,
                                },
                            });
                        } else {
                            tracing::trace!(
                                target: LOG_TARGET,
                                publisher = ?peer,
                                provider = ?provider.peer,
                                "ignoring `ADD_PROVIDER` message with `publisher` != `provider`"
                            )
                        }
                    }
                    (n, _) => {
                        tracing::trace!(
                            target: LOG_TARGET,
                            publisher = ?peer,
                            ?n,
                            "ignoring `ADD_PROVIDER` message with `n` != 1 providers"
                        )
                    }
                }
            }
            KademliaMessage::GetProviders {
                key,
                peers,
                providers,
            } => {
                match (query_id, key) {
                    (Some(query_id), key) => {
                        // Note: key is not required, but can be non-empty. We just ignore it here.
                        tracing::trace!(
                            target: LOG_TARGET,
                            ?peer,
                            query = ?query_id,
                            ?key,
                            ?peers,
                            ?providers,
                            "handle `GET_PROVIDERS` response",
                        );

                        // register the discovered peers and update routing table with the
                        // proven responder
                        self.register_discovered_peers(&peers);
                        if let Some(proven) = self.engine.register_response(
                            query_id,
                            peer,
                            KademliaMessage::GetProviders {
                                key,
                                peers,
                                providers,
                            },
                        ) {
                            self.insert_proven_server(&proven);
                        }

                        substream.close().await;
                    }
                    (None, Some(key)) => {
                        tracing::trace!(
                            target: LOG_TARGET,
                            ?peer,
                            ?key,
                            "handle `GET_PROVIDERS` request",
                        );

                        let mut providers = self.store.get_providers(&key);

                        // Make sure local provider addresses are up to date.
                        let local_peer_id = self.local_key.clone().into_preimage();
                        if let Some(p) =
                            providers.iter_mut().find(|p| p.peer == local_peer_id).as_mut()
                        {
                            p.addresses = self.service.public_addresses().get_addresses();
                        }

                        let closer_peers = self.closest_for_remote(&Key::new(key.as_ref()));

                        let response = KademliaMessage::get_providers_response(
                            providers,
                            &closer_peers,
                            self.max_message_size,
                        );
                        self.send_response(peer, response, substream);
                    }
                    (None, None) => tracing::debug!(
                        target: LOG_TARGET,
                        ?peer,
                        ?peers,
                        ?providers,
                        "unable to handle `GET_PROVIDERS` request with empty key",
                    ),
                }
            }
        }

        Ok(())
    }

    /// Failed to open substream to remote peer.
    async fn on_substream_open_failure(
        &mut self,
        substream_id: SubstreamId,
        error: SubstreamError,
    ) {
        tracing::trace!(
            target: LOG_TARGET,
            ?substream_id,
            ?error,
            "failed to open substream"
        );

        let Some(peer) = self.pending_substreams.remove(&substream_id) else {
            tracing::debug!(
                target: LOG_TARGET,
                ?substream_id,
                "outbound substream failed for non-existent peer"
            );
            return;
        };

        if let Some(context) = self.peers.get_mut(&peer) {
            let query =
                context.pending_actions.remove(&substream_id).as_ref().map(PeerAction::query_id);

            self.disconnect_peer(peer, query).await;
        }
    }

    /// Handle dial failure.
    fn on_dial_failure(&mut self, peer: PeerId, addresses: Vec<Multiaddr>) {
        tracing::trace!(target: LOG_TARGET, ?peer, ?addresses, "failed to dial peer");

        let Some(actions) = self.pending_dials.remove(&peer) else {
            return;
        };

        for action in actions {
            let query = action.query_id();

            tracing::trace!(
                target: LOG_TARGET,
                ?peer,
                ?query,
                ?addresses,
                "report failure for pending query",
            );

            // Fail both sending and receiving due to dial failure.
            self.engine.register_send_failure(query, peer);
            self.engine.register_response_failure(query, peer);
        }
    }

    /// Open a substream with a peer or dial the peer.
    fn open_substream_or_dial(
        &mut self,
        peer: PeerId,
        action: PeerAction,
        query: Option<QueryId>,
    ) -> Result<(), Error> {
        match self.service.open_substream(peer) {
            Ok(substream_id) => {
                self.pending_substreams.insert(substream_id, peer);
                self.peers.entry(peer).or_default().pending_actions.insert(substream_id, action);

                Ok(())
            }
            Err(err) => {
                tracing::trace!(target: LOG_TARGET, ?query, ?peer, ?err, "Failed to open substream. Dialing peer");

                match self.service.dial(&peer) {
                    Ok(()) => {
                        self.pending_dials.entry(peer).or_default().push(action);
                        Ok(())
                    }

                    // Already connected is a recoverable error.
                    Err(ImmediateDialError::AlreadyConnected) => {
                        // Dial returned `Error::AlreadyConnected`, retry opening the substream.
                        match self.service.open_substream(peer) {
                            Ok(substream_id) => {
                                self.pending_substreams.insert(substream_id, peer);
                                self.peers
                                    .entry(peer)
                                    .or_default()
                                    .pending_actions
                                    .insert(substream_id, action);
                                Ok(())
                            }
                            Err(err) => {
                                tracing::debug!(target: LOG_TARGET, ?query, ?peer, ?err, "Failed to open substream a second time");
                                Err(err.into())
                            }
                        }
                    }

                    Err(error) => {
                        tracing::trace!(target: LOG_TARGET, ?query, ?peer, ?error, "Failed to dial peer");
                        Err(error.into())
                    }
                }
            }
        }
    }

    /// Handle next query action.
    async fn on_query_action(&mut self, action: QueryAction) -> Result<(), (QueryId, PeerId)> {
        match action {
            QueryAction::SendMessage { query, peer, .. } => {
                // This action is used for `FIND_NODE`, `GET_VALUE` and `GET_PROVIDERS` queries.
                if self
                    .open_substream_or_dial(peer, PeerAction::SendFindNode(query), Some(query))
                    .is_err()
                {
                    // Announce the error to the query engine.
                    self.engine.register_send_failure(query, peer);
                    self.engine.register_response_failure(query, peer);
                }
                Ok(())
            }
            QueryAction::FindNodeQuerySucceeded {
                target,
                peers,
                query,
            } => {
                tracing::debug!(
                    target: LOG_TARGET,
                    ?query,
                    peer = ?target,
                    num_peers = ?peers.len(),
                    "`FIND_NODE` succeeded",
                );

                let _ = self
                    .event_tx
                    .send(KademliaEvent::FindNodeSuccess {
                        target,
                        query_id: query,
                        peers: peers
                            .into_iter()
                            .map(|info| (info.peer, info.addresses()))
                            .collect(),
                    })
                    .await;
                Ok(())
            }
            QueryAction::PutRecordToFoundNodes {
                query,
                record,
                peers,
                quorum,
            } => {
                tracing::trace!(
                    target: LOG_TARGET,
                    ?query,
                    record_key = ?record.key,
                    num_peers = ?peers.len(),
                    "store record to found peers",
                );
                let key = record.key.clone();
                let message: Bytes = KademliaMessage::put_value(record);
                let targets: Vec<PeerId> = peers.iter().map(|peer| peer.peer).collect();

                self.engine.start_put_record_to_found_nodes_requests_tracking(
                    query,
                    key.clone(),
                    peers,
                    quorum,
                );

                for peer in targets {
                    if let Err(error) = self.open_substream_or_dial(
                        peer,
                        // `message` is cheaply clonable because of `Bytes` reference counting.
                        PeerAction::SendPutValue(query, message.clone()),
                        None,
                    ) {
                        tracing::debug!(
                            target: LOG_TARGET,
                            ?peer,
                            ?key,
                            ?error,
                            "failed to put record to peer",
                        );
                        self.engine.register_peer_failure(query, peer);
                    }
                }

                Ok(())
            }
            QueryAction::PutRecordQuerySucceeded { query, key } => {
                tracing::debug!(target: LOG_TARGET, ?query, "`PUT_VALUE` query succeeded");

                let _ = self
                    .event_tx
                    .send(KademliaEvent::PutRecordSuccess {
                        query_id: query,
                        key,
                    })
                    .await;
                Ok(())
            }
            QueryAction::AddProviderToFoundNodes {
                query,
                provided_key,
                provider,
                peers,
                quorum,
            } => {
                tracing::trace!(
                    target: LOG_TARGET,
                    ?provided_key,
                    num_peers = ?peers.len(),
                    "add provider record to found peers",
                );

                let message = KademliaMessage::add_provider(provided_key.clone(), provider);
                let targets: Vec<PeerId> = peers.iter().map(|peer| peer.peer).collect();

                self.engine.start_add_provider_to_found_nodes_requests_tracking(
                    query,
                    provided_key.clone(),
                    peers,
                    quorum,
                );

                for peer in targets {
                    if let Err(error) = self.open_substream_or_dial(
                        peer,
                        PeerAction::SendAddProvider(query, message.clone()),
                        None,
                    ) {
                        tracing::debug!(
                            target: LOG_TARGET,
                            ?peer,
                            ?provided_key,
                            ?error,
                            "failed to add provider record to peer",
                        );
                        self.engine.register_peer_failure(query, peer);
                    }
                }

                Ok(())
            }
            QueryAction::AddProviderQuerySucceeded {
                query,
                provided_key,
            } => {
                tracing::debug!(target: LOG_TARGET, ?query, "`ADD_PROVIDER` query succeeded");

                let _ = self
                    .event_tx
                    .send(KademliaEvent::AddProviderSuccess {
                        query_id: query,
                        provided_key,
                    })
                    .await;
                Ok(())
            }
            QueryAction::GetRecordQueryDone { query_id } => {
                let _ = self.event_tx.send(KademliaEvent::GetRecordSuccess { query_id }).await;
                Ok(())
            }
            QueryAction::GetProvidersQueryDone {
                query_id,
                provided_key,
                providers,
            } => {
                let _ = self
                    .event_tx
                    .send(KademliaEvent::GetProvidersSuccess {
                        query_id,
                        provided_key,
                        providers,
                    })
                    .await;
                Ok(())
            }
            QueryAction::QueryFailed { query } => {
                tracing::debug!(target: LOG_TARGET, ?query, "query failed");

                let _ = self.event_tx.send(KademliaEvent::QueryFailed { query_id: query }).await;
                Ok(())
            }
            QueryAction::GetRecordPartialResult { query_id, record } => {
                let _ = self
                    .event_tx
                    .send(KademliaEvent::GetRecordPartialResult { query_id, record })
                    .await;
                Ok(())
            }
            QueryAction::QuerySucceeded { .. } => Ok(()),
        }
    }

    /// [`Kademlia`] event loop.
    pub async fn run(mut self) -> crate::Result<()> {
        let result = self.event_loop().await;

        // `KademliaHandle::shutdown` returns once `event_tx` is dropped, so unregister first
        drop(self.service);
        drop(self.event_tx);
        result
    }

    async fn event_loop(&mut self) -> crate::Result<()> {
        tracing::debug!(target: LOG_TARGET, "starting kademlia event loop");

        loop {
            // poll `QueryEngine` for next actions.
            while let Some(action) = self.engine.next_action() {
                if let Err((query, peer)) = self.on_query_action(action).await {
                    self.disconnect_peer(peer, Some(query)).await;
                }
            }

            tokio::select! {
                event = self.service.next() => match event {
                    Some(TransportEvent::ConnectionEstablished { peer, .. }) =>
                        self.on_connection_established(peer),
                    Some(TransportEvent::ConnectionClosed { peer }) => {
                        self.disconnect_peer(peer, None).await;
                    }
                    Some(TransportEvent::SubstreamOpened { peer, direction, substream, .. }) => {
                        match direction {
                            Direction::Inbound => self.on_inbound_substream(peer, substream).await,
                            Direction::Outbound(substream_id) => {
                                if let Err(error) = self
                                    .on_outbound_substream(peer, substream_id, substream)
                                    .await
                                {
                                    tracing::debug!(
                                        target: LOG_TARGET,
                                        ?peer,
                                        ?substream_id,
                                        ?error,
                                        "failed to handle outbound substream",
                                    );
                                }
                            }
                        }
                    },
                    Some(TransportEvent::SubstreamOpenFailure { substream, error }) => {
                        self.on_substream_open_failure(substream, error).await;
                    }
                    Some(TransportEvent::DialFailure { peer, addresses }) =>
                        self.on_dial_failure(peer, addresses),
                    None => return Err(Error::EssentialTaskClosed),
                },
                context = self.executor.next() => {
                    let QueryContext { peer, query_id, result } = context.unwrap();

                    match result {
                        QueryResult::SendSuccess { substream } => {
                            tracing::trace!(
                                target: LOG_TARGET,
                                ?peer,
                                query = ?query_id,
                                "message sent to peer",
                            );
                            let _ = substream.close().await;

                            if let Some(query_id) = query_id {
                                self.engine.register_send_success(query_id, peer);
                            }
                        }
                        // This is a workaround to gracefully handle older litep2p nodes not
                        // sending/receiving `PUT_VALUE` ACKs. This should eventually be removed.
                        // TODO: remove this as part of
                        // https://github.com/paritytech/litep2p/issues/429.
                        QueryResult::AssumeSendSuccess => {
                            tracing::trace!(
                                target: LOG_TARGET,
                                ?peer,
                                query = ?query_id,
                                "treating message as sent to peer",
                            );

                            if let Some(query_id) = query_id {
                                self.engine.register_send_success(query_id, peer);
                            }
                        }
                        QueryResult::SendFailure { reason } => {
                            tracing::debug!(
                                target: LOG_TARGET,
                                ?peer,
                                query = ?query_id,
                                ?reason,
                                "failed to send message to peer",
                            );

                            self.disconnect_peer(peer, query_id).await;
                        }
                        QueryResult::ReadSuccess { substream, message } => {
                            tracing::trace!(
                                target: LOG_TARGET,
                                ?peer,
                                query = ?query_id,
                                "message read from peer",
                            );

                            if let Some(query_id) = query_id {
                                // Read success for locally originating requests implies send
                                // success.
                                self.engine.register_send_success(query_id, peer);
                            }

                            if let Err(error) = self.on_message_received(
                                peer,
                                query_id,
                                message,
                                substream
                            ).await {
                                tracing::debug!(
                                    target: LOG_TARGET,
                                    ?peer,
                                    ?error,
                                    "failed to process message",
                                );
                            }
                        }
                        QueryResult::ReadFailure { reason } => {
                            tracing::debug!(
                                target: LOG_TARGET,
                                ?peer,
                                query = ?query_id,
                                ?reason,
                                "failed to read message from substream",
                            );

                            self.disconnect_peer(peer, query_id).await;
                        }
                    }
                },
                command = self.cmd_rx.recv() => {
                    match command {
                        Some(KademliaCommand::FindNode { peer, query_id }) => {
                            tracing::debug!(
                                target: LOG_TARGET,
                                ?peer,
                                query = ?query_id,
                                "starting `FIND_NODE` query",
                            );

                            self.engine.start_find_node(
                                query_id,
                                peer,
                                self.closest(&Key::from(peer))
                                    .into()
                            );
                        }
                        Some(KademliaCommand::PutRecord { mut record, quorum, query_id }) => {
                            tracing::debug!(
                                target: LOG_TARGET,
                                query = ?query_id,
                                key = ?record.key,
                                "store record to DHT",
                            );

                            // For `PUT_VALUE` requests originating locally we are always the
                            // publisher.
                            record.publisher = Some(self.local_key.clone().into_preimage());

                            // Make sure TTL is set.
                            record.expires = record
                                .expires
                                .or_else(|| Some(Instant::now() + self.record_ttl));

                            let key = Key::new(record.key.clone());

                            self.store.put(record.clone());

                            self.engine.start_put_record(
                                query_id,
                                record,
                                self.closest(&key).into(),
                                quorum,
                            );
                        }
                        Some(KademliaCommand::PutRecordToPeers {
                            mut record,
                            query_id,
                            peers,
                            update_local_store,
                            quorum,
                        }) => {
                            tracing::debug!(
                                target: LOG_TARGET,
                                query = ?query_id,
                                key = ?record.key,
                                "store record to DHT to specified peers",
                            );

                            // Make sure TTL is set.
                            record.expires = record
                                .expires
                                .or_else(|| Some(Instant::now() + self.record_ttl));

                            if update_local_store {
                                self.store.put(record.clone());
                            }

                            // Put the record to the specified peers.
                            let local_peer_id = self.service.local_peer_id();
                            let peers = peers
                                .into_iter()
                                .filter(|peer| *peer != local_peer_id)
                                .map(|peer| KademliaPeer::new(
                                    peer,
                                    self.service.addresses(&peer, MAX_ADDRESSES),
                                    self.connection_type(&peer),
                                ))
                                .collect();

                            self.engine.start_put_record_to_peers(
                                query_id,
                                record,
                                peers,
                                quorum,
                            );
                        }
                        Some(KademliaCommand::StartProviding {
                            key,
                            quorum,
                            query_id
                        }) => {
                            tracing::debug!(
                                target: LOG_TARGET,
                                query = ?query_id,
                                ?key,
                                "register as a content provider",
                            );

                            let addresses = self.service.public_addresses().get_addresses();
                            let provider = ContentProvider {
                                peer: self.service.local_peer_id(),
                                addresses,
                            };

                            if self.store.put_local_provider(key.clone(), quorum) {
                                self.engine.start_add_provider(
                                    query_id,
                                    key.clone(),
                                    provider,
                                    self.closest(&Key::new(key))
                                        .into(),
                                    quorum,
                                );
                            } else {
                                let _ = self
                                    .event_tx
                                    .send(KademliaEvent::QueryFailed { query_id })
                                    .await;
                            }
                        }
                        Some(KademliaCommand::StopProviding {
                            key,
                        }) => {
                            tracing::debug!(
                                target: LOG_TARGET,
                                ?key,
                                "stop providing",
                            );

                            self.store.remove_local_provider(key);
                        }
                        Some(KademliaCommand::GetRecord { key, quorum, query_id }) => {
                            tracing::debug!(target: LOG_TARGET, ?key, "get record from DHT");

                            match (self.store.get(&key), quorum) {
                                (Some(record), Quorum::One) => {
                                    let _ = self
                                        .event_tx
                                        .send(KademliaEvent::GetRecordPartialResult { query_id, record: PeerRecord {
                                            peer: self.service.local_peer_id(),
                                            record: record.clone(),
                                        } })
                                        .await;

                                    let _ = self
                                        .event_tx
                                        .send(KademliaEvent::GetRecordSuccess {
                                            query_id,
                                        })
                                        .await;
                                }
                                (record, _) => {
                                    let local_record = record.is_some();
                                    if let Some(record) = record {
                                        let _ = self
                                            .event_tx
                                            .send(KademliaEvent::GetRecordPartialResult { query_id, record: PeerRecord {
                                                peer: self.service.local_peer_id(),
                                                record: record.clone(),
                                            } })
                                            .await;
                                    }

                                    self.engine.start_get_record(
                                        query_id,
                                        key.clone(),
                                        self.closest(&Key::new(key))
                                            .into(),
                                        quorum,
                                        local_record,
                                    );
                                }
                            }

                        }
                        Some(KademliaCommand::GetProviders { key, query_id }) => {
                            tracing::debug!(target: LOG_TARGET, ?key, "get providers from DHT");

                            let known_providers = self.store.get_providers(&key);

                            self.engine.start_get_providers(
                                query_id,
                                key.clone(),
                                self.closest(&Key::new(key))
                                    .into(),
                                known_providers,
                            );
                        }
                        Some(KademliaCommand::AddKnownPeer { peer, addresses }) => {
                            tracing::trace!(
                                target: LOG_TARGET,
                                ?peer,
                                ?addresses,
                                "add known peer",
                            );

                            // The addresses already known to the manager may come from third
                            // parties, so they alone don't admit the peer.
                            if self.service.add_preferred_address(&peer, addresses.into_iter()) > 0
                            {
                                self.add_known_peer(peer);
                            }
                        }
                        Some(KademliaCommand::StoreRecord { mut record }) => {
                            tracing::debug!(
                                target: LOG_TARGET,
                                key = ?record.key,
                                "store record in local store",
                            );

                            // Make sure TTL is set.
                            record.expires =
                                record.expires.or_else(|| Some(Instant::now() + self.record_ttl));

                            self.store.put(record);
                        }
                        None => return Err(Error::EssentialTaskClosed),
                    }
                },
                action = self.store.next_action() => match action {
                    Some(MemoryStoreAction::RefreshProvider { provided_key, provider, quorum }) => {
                        tracing::trace!(
                            target: LOG_TARGET,
                            ?provided_key,
                            "republishing local provider",
                        );

                        self.store.put_local_provider(provided_key.clone(), quorum);

                        // We never update local provider addresses in the store during refresh,
                        // as this is done anyway when replying to `GET_PROVIDERS` request.

                        let query_id = self.next_query_id();
                        self.engine.start_add_provider(
                            query_id,
                            provided_key.clone(),
                            provider,
                            self.closest(&Key::new(provided_key))
                                .into(),
                            quorum,
                        );
                    }
                    None => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        codec::ProtocolCodec,
        error::NegotiationError,
        mock::substream::MockSubstream,
        multistream_select::NegotiationError as MultistreamNegotiationError,
        protocol::{connection::ConnectionHandle, InnerTransportEvent, ProtocolCommand},
        transport::{
            dummy::DummyTransport,
            manager::{
                SubstreamKeepAlive, SupportedTransport, TransportManager, TransportManagerBuilder,
            },
            Endpoint, KEEP_ALIVE_TIMEOUT,
        },
        types::protocol::ProtocolName,
        ConnectionId,
    };
    use multiaddr::Protocol;
    use std::{
        collections::{HashSet, VecDeque},
        str::FromStr,
        task::Poll,
    };
    use tokio::sync::mpsc::channel;

    #[allow(unused)]
    struct Context {
        _cmd_tx: Sender<KademliaCommand>,
        event_rx: Receiver<KademliaEvent>,
        transport_tx: Sender<InnerTransportEvent>,
    }

    fn make_kademlia() -> (Kademlia, Context, TransportManager) {
        make_kademlia_with(KademliaMode::Server, RemoteAddressMode::All)
    }

    fn make_kademlia_with(
        mode: KademliaMode,
        remote_address_mode: RemoteAddressMode,
    ) -> (Kademlia, Context, TransportManager) {
        let mut manager = TransportManagerBuilder::new().build();
        manager.register_transport(SupportedTransport::Tcp, Box::new(DummyTransport::new()));

        let peer = PeerId::random();
        let (transport_service, transport_tx) = TransportService::new(
            peer,
            ProtocolName::from("/kad/1"),
            Vec::new(),
            Default::default(),
            manager.transport_manager_handle(),
            KEEP_ALIVE_TIMEOUT,
            SubstreamKeepAlive::Yes,
        );
        let (event_tx, event_rx) = channel(64);
        let (_cmd_tx, cmd_rx) = channel(64);
        let next_query_id = Arc::new(AtomicUsize::new(0usize));

        let config = Config {
            protocol_names: vec![ProtocolName::from("/kad/1")],
            known_peers: HashMap::new(),
            codec: ProtocolCodec::UnsignedVarint(Some(70 * 1024)),
            replication_factor: 20usize,
            max_message_size: 70 * 1024,
            update_mode: RoutingTableUpdateMode::Automatic,
            mode,
            validation_mode: IncomingRecordValidationMode::Automatic,
            record_ttl: Duration::from_secs(36 * 60 * 60),
            remote_address_mode,
            memory_store_config: Default::default(),
            event_tx,
            cmd_rx,
            next_query_id,
        };

        (
            Kademlia::new(transport_service, config),
            Context {
                _cmd_tx,
                event_rx,
                transport_tx,
            },
            manager,
        )
    }

    #[tokio::test]
    async fn check_get_records_update() {
        let (mut kademlia, _context, _manager) = make_kademlia();

        let key = RecordKey::from(vec![1, 2, 3]);
        let records = vec![
            // 2 peers backing the same record.
            PeerRecord {
                peer: PeerId::random(),
                record: Record::new(key.clone(), vec![0x1]),
            },
            PeerRecord {
                peer: PeerId::random(),
                record: Record::new(key.clone(), vec![0x1]),
            },
            // only 1 peer backing the record.
            PeerRecord {
                peer: PeerId::random(),
                record: Record::new(key.clone(), vec![0x2]),
            },
        ];

        for record in records {
            let action = QueryAction::GetRecordPartialResult {
                query_id: QueryId(1),
                record,
            };
            assert!(kademlia.on_query_action(action).await.is_ok());
        }

        let query_id = QueryId(1);
        let action = QueryAction::GetRecordQueryDone { query_id };
        assert!(kademlia.on_query_action(action).await.is_ok());

        // Check the local storage should not get updated.
        assert!(kademlia.store.get(&key).is_none());
    }

    #[tokio::test]
    async fn check_get_records_update_with_expired_records() {
        let (mut kademlia, _context, _manager) = make_kademlia();

        let key = RecordKey::from(vec![1, 2, 3]);
        let expired = std::time::Instant::now() - std::time::Duration::from_secs(10);
        let records = vec![
            // 2 peers backing the same record, one record is expired.
            PeerRecord {
                peer: PeerId::random(),
                record: Record {
                    key: key.clone(),
                    value: vec![0x1],
                    publisher: None,
                    expires: Some(expired),
                },
            },
            PeerRecord {
                peer: PeerId::random(),
                record: Record::new(key.clone(), vec![0x1]),
            },
            // 2 peer backing the record.
            PeerRecord {
                peer: PeerId::random(),
                record: Record::new(key.clone(), vec![0x2]),
            },
            PeerRecord {
                peer: PeerId::random(),
                record: Record::new(key.clone(), vec![0x2]),
            },
        ];

        for record in records {
            let action = QueryAction::GetRecordPartialResult {
                query_id: QueryId(1),
                record,
            };
            assert!(kademlia.on_query_action(action).await.is_ok());
        }

        kademlia
            .on_query_action(QueryAction::GetRecordQueryDone {
                query_id: QueryId(1),
            })
            .await
            .unwrap();

        // Check the local storage should not get updated.
        assert!(kademlia.store.get(&key).is_none());
    }

    #[tokio::test]
    async fn add_known_peer_command_without_accepted_addresses_ignored() {
        let (mut kademlia, context, _manager) = make_kademlia();
        let referred = PeerId::random();
        let misreported = PeerId::random();
        let reported = PeerId::random();
        let address = Multiaddr::from_str("/ip4/1.1.1.1/tcp/30333").unwrap();
        let foreign = address.clone().with(Protocol::P2p(PeerId::random().into()));

        for peer in [referred, misreported] {
            kademlia.service.add_known_address(&peer, std::iter::once(address.clone()));
        }
        for (peer, addresses) in [
            (referred, vec![]),
            (misreported, vec![foreign]),
            (reported, vec![address]),
        ] {
            context
                ._cmd_tx
                .send(KademliaCommand::AddKnownPeer { peer, addresses })
                .await
                .unwrap();
        }
        assert!(futures::poll!(std::pin::pin!(kademlia.event_loop())).is_pending());

        assert!(kademlia.routing_table.get_mut(&Key::from(referred)).is_none());
        assert!(kademlia.routing_table.get_mut(&Key::from(misreported)).is_none());
        assert!(kademlia.routing_table.get_mut(&Key::from(reported)).is_some());
    }

    #[tokio::test]
    async fn referred_addresses_dont_crowd_out_known_ones() {
        let (mut kademlia, context, _manager) = make_kademlia();
        let honest = PeerId::random();
        let junk = |ports: std::ops::Range<u16>| {
            ports
                .map(|port| Multiaddr::from_str(&format!("/ip4/9.9.9.9/tcp/{port}")).unwrap())
                .collect::<Vec<_>>()
        };
        let real = Multiaddr::from_str("/ip4/1.1.1.1/tcp/30333").unwrap();

        kademlia.register_discovered_peers(&[
            KademliaPeer::new(honest, junk(0..32), ConnectionType::NotConnected),
            KademliaPeer::new(honest, junk(32..64), ConnectionType::NotConnected),
        ]);
        context
            ._cmd_tx
            .send(KademliaCommand::AddKnownPeer {
                peer: honest,
                addresses: vec![real.clone()],
            })
            .await
            .unwrap();
        assert!(futures::poll!(std::pin::pin!(kademlia.event_loop())).is_pending());

        let closest = kademlia.closest_for_remote(&Key::from(honest));
        assert_eq!(closest[0].peer, honest);
        assert_eq!(
            closest[0].addresses()[0],
            real.with(Protocol::P2p(honest.into()))
        );
    }

    #[tokio::test]
    async fn peers_without_known_addresses_not_added_to_routing_table() {
        let (mut kademlia, _context, _manager) = make_kademlia();
        let peer = PeerId::random();

        kademlia.add_known_peer(peer);
        assert!(kademlia.routing_table.get_mut(&Key::from(peer)).is_none());

        let address = Multiaddr::from_str("/ip4/1.1.1.1/tcp/30333").unwrap();
        kademlia.service.add_known_address(&peer, std::iter::once(address));
        kademlia.add_known_peer(peer);
        assert!(kademlia.routing_table.get_mut(&Key::from(peer)).is_some());
    }

    #[tokio::test]
    async fn client_mode_ignores_inbound_substreams() {
        let (mut kademlia, _context, _manager) =
            make_kademlia_with(KademliaMode::Client, RemoteAddressMode::All);

        let peer = PeerId::random();
        let mut substream = MockSubstream::new();
        substream.expect_poll_close().times(1).return_once(|_| Poll::Ready(Ok(())));
        let substream = Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(substream));

        kademlia.on_inbound_substream(peer, substream).await;

        // the substream was closed without being scheduled for reading and the peer
        // was not registered
        assert!(kademlia.peers.is_empty());
        assert!(kademlia.executor.is_empty());
    }

    #[tokio::test]
    async fn server_mode_accepts_inbound_substreams() {
        let (mut kademlia, _context, _manager) = make_kademlia();

        let peer = PeerId::random();
        let substream = Substream::new_mock(
            peer,
            SubstreamId::from(0usize),
            Box::new(MockSubstream::new()),
        );

        kademlia.on_inbound_substream(peer, substream).await;

        assert!(kademlia.peers.contains_key(&peer));
        assert!(!kademlia.executor.is_empty());
    }

    #[tokio::test]
    async fn responder_inserted_into_routing_table_discovered_peers_not() {
        let (mut kademlia, mut context, _manager) = make_kademlia();

        let responder_peer = PeerId::random();
        let responder = KademliaPeer::new(
            responder_peer,
            vec![Multiaddr::from_str("/dns/responder.com/tcp/30333")
                .unwrap()
                .with(Protocol::P2p(responder_peer.into()))],
            ConnectionType::NotConnected,
        );

        let discovered_peer = PeerId::random();
        let discovered = KademliaPeer::new(
            discovered_peer,
            vec![Multiaddr::from_str("/dns/discovered.com/tcp/30333")
                .unwrap()
                .with(Protocol::P2p(discovered_peer.into()))],
            ConnectionType::NotConnected,
        );

        kademlia
            .service
            .add_known_address(&responder_peer, responder.addresses().into_iter());

        let query_id = QueryId(0);
        kademlia.engine.start_find_node(
            query_id,
            PeerId::random(),
            VecDeque::from([responder.clone()]),
        );

        // move the responder to the engine's pending set
        match kademlia.engine.next_action() {
            Some(QueryAction::SendMessage { peer, .. }) => assert_eq!(peer, responder_peer),
            action => panic!("unexpected action: {action:?}"),
        }

        // simulate handling a `FIND_NODE` response from the responder listing `discovered`
        let peers = vec![discovered.clone()];
        kademlia.register_discovered_peers(&peers);
        let proven = kademlia
            .engine
            .register_response(
                query_id,
                responder_peer,
                KademliaMessage::FindNode {
                    target: Vec::new(),
                    peers,
                },
            )
            .expect("responder to be returned as proven server");
        kademlia.insert_proven_server(&proven);

        // only the responder was inserted into the routing table
        assert!(kademlia.routing_table.get_mut(&Key::from(responder_peer)).is_some());
        assert!(kademlia.routing_table.get_mut(&Key::from(discovered_peer)).is_none());

        // the discovered peer is reported to the user, followed by the routing table update
        // of the proven responder
        match context.event_rx.try_recv() {
            Ok(KademliaEvent::PeersDiscovered { peers }) => {
                assert_eq!(peers, vec![discovered_peer]);
            }
            event => panic!("unexpected event: {event:?}"),
        }
        match context.event_rx.try_recv() {
            Ok(KademliaEvent::RoutingTableUpdate { peers }) => {
                assert_eq!(peers, vec![responder_peer]);
            }
            event => panic!("unexpected event: {event:?}"),
        }
        assert!(context.event_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn put_value_responder_inserted_into_routing_table() {
        let (mut kademlia, mut context, _manager) = make_kademlia();

        let responder_peer = PeerId::random();
        let responder = KademliaPeer::new(
            responder_peer,
            vec![Multiaddr::from_str("/dns/responder.com/tcp/30333")
                .unwrap()
                .with(Protocol::P2p(responder_peer.into()))],
            ConnectionType::NotConnected,
        );

        kademlia
            .service
            .add_known_address(&responder_peer, responder.addresses().into_iter());

        let query_id = QueryId(0);
        let record = Record::new(RecordKey::from(vec![1, 2, 3]), vec![4, 5, 6]);
        kademlia.engine.start_put_record_to_found_nodes_requests_tracking(
            query_id,
            record.key.clone(),
            vec![responder],
            Quorum::One,
        );

        // simulate handling the `PUT_VALUE` response of the responder
        let mut substream = MockSubstream::new();
        substream.expect_poll_close().times(1).return_once(|_| Poll::Ready(Ok(())));
        let message = KademliaMessage::put_value_response(record.key.clone(), record.value.clone());
        kademlia
            .on_message_received(
                responder_peer,
                Some(query_id),
                BytesMut::from(&message[..]),
                Substream::new_mock(
                    responder_peer,
                    SubstreamId::from(0usize),
                    Box::new(substream),
                ),
            )
            .await
            .unwrap();

        // answering the `PUT_VALUE` proves the responder operates in server mode
        assert!(kademlia.routing_table.get_mut(&Key::from(responder_peer)).is_some());
        match context.event_rx.try_recv() {
            Ok(KademliaEvent::RoutingTableUpdate { peers }) => {
                assert_eq!(peers, vec![responder_peer]);
            }
            event => panic!("unexpected event: {event:?}"),
        }
    }

    #[tokio::test]
    async fn unexpected_responder_not_inserted_into_routing_table() {
        let (mut kademlia, _context, _manager) = make_kademlia();

        let responder_peer = PeerId::random();
        kademlia.engine.start_find_node(QueryId(0), PeerId::random(), VecDeque::new());

        // the responder was never queried, so it must not be proven
        assert!(kademlia
            .engine
            .register_response(
                QueryId(0),
                responder_peer,
                KademliaMessage::FindNode {
                    target: Vec::new(),
                    peers: Vec::new(),
                },
            )
            .is_none());
    }

    #[tokio::test]
    async fn non_global_addresses_dropped_from_responses() {
        let (mut kademlia, mut context, _manager) =
            make_kademlia_with(KademliaMode::Server, RemoteAddressMode::GlobalOnly);

        let private_peer = PeerId::random();
        let private = KademliaPeer::new(
            private_peer,
            vec![Multiaddr::from_str("/ip4/10.0.0.1/tcp/30333").unwrap()],
            ConnectionType::NotConnected,
        );
        let public_peer = PeerId::random();
        let public = KademliaPeer::new(
            public_peer,
            vec![
                Multiaddr::from_str("/ip4/10.0.0.2/tcp/30333").unwrap(),
                Multiaddr::from_str("/ip4/8.8.8.8/tcp/30333").unwrap(),
            ],
            ConnectionType::NotConnected,
        );

        let responder = PeerId::random();
        let mut substream = MockSubstream::new();
        substream.expect_poll_close().times(1).return_once(|_| Poll::Ready(Ok(())));
        let message = KademliaMessage::find_node_response(
            PeerId::random().to_bytes(),
            vec![private, public],
            usize::MAX,
        )
        .unwrap();
        kademlia
            .on_message_received(
                responder,
                Some(QueryId(0)),
                BytesMut::from(&message[..]),
                Substream::new_mock(responder, SubstreamId::from(0usize), Box::new(substream)),
            )
            .await
            .unwrap();

        // The peer left without addresses is not discovered.
        match context.event_rx.try_recv() {
            Ok(KademliaEvent::PeersDiscovered { peers }) => assert_eq!(peers, vec![public_peer]),
            event => panic!("unexpected event: {event:?}"),
        }
    }

    #[tokio::test]
    async fn non_global_addresses_dropped_from_incoming_provider() {
        let (mut kademlia, mut context, _manager) =
            make_kademlia_with(KademliaMode::Server, RemoteAddressMode::GlobalOnly);

        let key = RecordKey::from(vec![1, 2, 3]);
        let provider = PeerId::random();
        let message = KademliaMessage::add_provider(
            key.clone(),
            ContentProvider {
                peer: provider,
                addresses: vec![
                    Multiaddr::from_str("/ip4/10.0.0.1/tcp/30333").unwrap(),
                    Multiaddr::from_str("/ip4/8.8.8.8/tcp/30333").unwrap(),
                ],
            },
        );
        kademlia
            .on_message_received(
                provider,
                None,
                BytesMut::from(&message[..]),
                Substream::new_mock(
                    provider,
                    SubstreamId::from(0usize),
                    Box::new(MockSubstream::new()),
                ),
            )
            .await
            .unwrap();

        let global = vec![Multiaddr::from_str("/ip4/8.8.8.8/tcp/30333").unwrap()];
        let providers = kademlia.store.get_providers(&key);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].addresses, global);
        match context.event_rx.try_recv() {
            Ok(KademliaEvent::IncomingProvider { provider: p, .. }) => {
                assert_eq!(p.peer, provider);
                assert_eq!(p.addresses, global);
            }
            event => panic!("unexpected event: {event:?}"),
        }
    }

    #[tokio::test]
    async fn put_record_to_peers_outside_routing_table() {
        let (mut kademlia, context, _manager) = make_kademlia();
        let peer = PeerId::random();
        let address = Multiaddr::from_str("/ip4/1.1.1.1/tcp/30333").unwrap();
        kademlia.service.add_known_address(&peer, std::iter::once(address));

        context
            ._cmd_tx
            .send(KademliaCommand::PutRecordToPeers {
                record: Record::new(RecordKey::from(vec![1, 2, 3]), vec![4, 5, 6]),
                query_id: QueryId(0),
                peers: vec![peer],
                update_local_store: false,
                quorum: Quorum::All,
            })
            .await
            .unwrap();
        assert!(futures::poll!(std::pin::pin!(kademlia.event_loop())).is_pending());

        assert!(kademlia.pending_dials.contains_key(&peer));
    }

    #[tokio::test]
    async fn put_record_to_unreachable_peer_fails_query() {
        let (mut kademlia, _context, _manager) = make_kademlia();
        let peer = KademliaPeer::new(PeerId::random(), vec![], ConnectionType::NotConnected);

        kademlia
            .on_query_action(QueryAction::PutRecordToFoundNodes {
                query: QueryId(0),
                record: Record::new(RecordKey::from(vec![1, 2, 3]), vec![4, 5, 6]),
                peers: vec![peer],
                quorum: Quorum::One,
            })
            .await
            .unwrap();

        assert!(std::matches!(
            kademlia.engine.next_action(),
            Some(QueryAction::QueryFailed { query: QueryId(0) })
        ));
    }

    #[tokio::test]
    async fn add_provider_to_unreachable_peer_fails_query() {
        let (mut kademlia, _context, _manager) = make_kademlia();
        let peer = KademliaPeer::new(PeerId::random(), vec![], ConnectionType::NotConnected);

        kademlia
            .on_query_action(QueryAction::AddProviderToFoundNodes {
                query: QueryId(0),
                provided_key: RecordKey::from(vec![1, 2, 3]),
                provider: ContentProvider {
                    peer: PeerId::random(),
                    addresses: vec![],
                },
                peers: vec![peer],
                quorum: Quorum::One,
            })
            .await
            .unwrap();

        assert!(std::matches!(
            kademlia.engine.next_action(),
            Some(QueryAction::QueryFailed { query: QueryId(0) })
        ));
    }

    #[tokio::test]
    async fn put_value_substream_open_failure_on_connection_established_fails_query() {
        let (mut kademlia, _context, _manager) = make_kademlia();
        let peer = PeerId::random();
        let record = Record::new(RecordKey::from(vec![1, 2, 3]), vec![4, 5, 6]);

        kademlia.engine.start_put_record_to_found_nodes_requests_tracking(
            QueryId(0),
            record.key.clone(),
            vec![KademliaPeer::new(
                peer,
                vec![],
                ConnectionType::NotConnected,
            )],
            Quorum::One,
        );
        kademlia.pending_dials.insert(
            peer,
            vec![PeerAction::SendPutValue(
                QueryId(0),
                KademliaMessage::put_value(record),
            )],
        );

        kademlia.on_connection_established(peer);

        assert!(std::matches!(
            kademlia.engine.next_action(),
            Some(QueryAction::QueryFailed { query: QueryId(0) })
        ));
    }

    #[tokio::test]
    async fn substream_open_failure_after_dial_fails_query() {
        let (mut kademlia, context, _manager) = make_kademlia();
        let peer = PeerId::random();
        let address = Multiaddr::from_str("/ip4/1.1.1.1/tcp/30333").unwrap();
        kademlia.service.add_known_address(&peer, std::iter::once(address.clone()));

        // Not connected yet, so the `PUT_VALUE` waits in `pending_dials`.
        let query = QueryId(0);
        kademlia
            .on_query_action(QueryAction::PutRecordToFoundNodes {
                query,
                record: Record::new(RecordKey::from(vec![1, 2, 3]), vec![4, 5, 6]),
                peers: vec![KademliaPeer::new(
                    peer,
                    vec![address.clone()],
                    ConnectionType::NotConnected,
                )],
                quorum: Quorum::All,
            })
            .await
            .unwrap();
        assert!(kademlia.pending_dials.contains_key(&peer));

        let (connection_tx, mut connection_rx) = channel(64);
        let connection_id = ConnectionId::from(0usize);
        context
            .transport_tx
            .send(InnerTransportEvent::ConnectionEstablished {
                peer,
                connection: connection_id,
                endpoint: Endpoint::dialer(address, connection_id),
                sender: ConnectionHandle::new(connection_id, connection_tx),
            })
            .await
            .unwrap();
        let Some(TransportEvent::ConnectionEstablished { peer, .. }) =
            kademlia.service.next().await
        else {
            panic!("expected `ConnectionEstablished`");
        };
        kademlia.on_connection_established(peer);

        let Ok(ProtocolCommand::OpenSubstream { substream_id, .. }) = connection_rx.try_recv()
        else {
            panic!("expected `OpenSubstream`");
        };
        assert!(kademlia.pending_dials.is_empty());
        assert_eq!(kademlia.pending_substreams.get(&substream_id), Some(&peer));

        // The remote doesn't speak the protocol.
        context
            .transport_tx
            .send(InnerTransportEvent::SubstreamOpenFailure {
                substream: substream_id,
                error: SubstreamError::NegotiationError(NegotiationError::MultistreamSelectError(
                    MultistreamNegotiationError::Failed,
                )),
            })
            .await
            .unwrap();
        let Some(TransportEvent::SubstreamOpenFailure { substream, error }) =
            kademlia.service.next().await
        else {
            panic!("expected `SubstreamOpenFailure`");
        };
        kademlia.on_substream_open_failure(substream, error).await;

        assert!(kademlia.pending_substreams.is_empty());
        assert!(!kademlia.peers.contains_key(&peer));
        match kademlia.engine.next_action() {
            Some(QueryAction::QueryFailed { query: failed }) => assert_eq!(failed, query),
            action => panic!("unexpected action: {action:?}"),
        }
    }

    #[tokio::test]
    async fn remote_triggered_events_dont_block_on_clogged_event_channel() {
        let (mut kademlia, _context, _manager) = make_kademlia();
        while kademlia
            .event_tx
            .try_send(KademliaEvent::QueryFailed {
                query_id: QueryId(0),
            })
            .is_ok()
        {}

        let peer = PeerId::random();
        let address = Multiaddr::from_str("/ip4/8.8.8.8/tcp/30333").unwrap();
        let record = Record::new(RecordKey::from(vec![1, 2, 3]), vec![4, 5, 6]);
        let messages = [
            (None, KademliaMessage::put_value(record).to_vec()),
            (
                None,
                KademliaMessage::add_provider(
                    RecordKey::from(vec![1]),
                    ContentProvider {
                        peer,
                        addresses: vec![address.clone()],
                    },
                )
                .to_vec(),
            ),
            (
                Some(QueryId(0)),
                KademliaMessage::find_node_response(
                    PeerId::random().to_bytes(),
                    vec![KademliaPeer::new(
                        PeerId::random(),
                        vec![address],
                        ConnectionType::NotConnected,
                    )],
                    usize::MAX,
                )
                .unwrap(),
            ),
        ];

        for (query_id, message) in messages {
            let mut substream = MockSubstream::new();
            substream.expect_poll_close().returning(|_| Poll::Ready(Ok(())));
            let received = kademlia.on_message_received(
                peer,
                query_id,
                BytesMut::from(&message[..]),
                Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(substream)),
            );

            tokio::time::timeout(Duration::from_secs(5), received)
                .await
                .expect("remote-triggered event must not block kademlia")
                .unwrap();
        }
    }

    #[tokio::test]
    async fn incoming_record_flood_does_not_crowd_out_routing_table_updates() {
        let (mut kademlia, mut context, _manager) = make_kademlia();

        let responder_peer = PeerId::random();
        let responder = KademliaPeer::new(
            responder_peer,
            vec![Multiaddr::from_str("/ip4/8.8.8.8/tcp/30333").unwrap()],
            ConnectionType::NotConnected,
        );
        kademlia.engine.start_find_node(
            QueryId(0),
            PeerId::random(),
            VecDeque::from([responder.clone()]),
        );
        assert!(std::matches!(
            kademlia.engine.next_action(),
            Some(QueryAction::SendMessage { .. })
        ));

        let attacker = PeerId::random();
        let record = Record::new(RecordKey::from(vec![1, 2, 3]), vec![4, 5, 6]);
        let flood = KademliaMessage::put_value(record).to_vec();
        let response =
            KademliaMessage::find_node_response(PeerId::random().to_bytes(), vec![], usize::MAX)
                .unwrap();
        let messages =
            std::iter::repeat_n((attacker, None, flood), kademlia.event_tx.max_capacity()).chain(
                std::iter::once((responder_peer, Some(QueryId(0)), response.to_vec())),
            );

        for (peer, query_id, message) in messages {
            let mut substream = MockSubstream::new();
            substream.expect_poll_close().returning(|_| Poll::Ready(Ok(())));
            kademlia
                .on_message_received(
                    peer,
                    query_id,
                    BytesMut::from(&message[..]),
                    Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(substream)),
                )
                .await
                .unwrap();
        }

        let mut routing_table_updates = Vec::new();
        while let Ok(event) = context.event_rx.try_recv() {
            if let KademliaEvent::RoutingTableUpdate { peers } = event {
                routing_table_updates.push(peers);
            }
        }
        assert_eq!(routing_table_updates, vec![vec![responder_peer]]);
    }

    #[tokio::test]
    async fn connection_reported_after_substream_opened_drains_pending_dials() {
        let (mut kademlia, _context, _manager) = make_kademlia();
        let peer = PeerId::random();
        let (connection_tx, _connection_rx) = channel(64);
        let connection_id = ConnectionId::from(0usize);

        kademlia.service.on_existing_connection(
            peer,
            Endpoint::listener(Multiaddr::empty(), connection_id),
            ConnectionHandle::new(connection_id, connection_tx),
        );
        kademlia
            .open_substream_or_dial(peer, PeerAction::SendFindNode(QueryId(0)), None)
            .unwrap();
        kademlia.pending_dials.insert(peer, vec![PeerAction::SendFindNode(QueryId(1))]);

        let Some(TransportEvent::ConnectionEstablished {
            peer: connected, ..
        }) = kademlia.service.next().await
        else {
            panic!("expected queued `ConnectionEstablished`");
        };
        kademlia.on_connection_established(connected);

        assert!(kademlia.pending_dials.is_empty());
        let queries: HashSet<_> = kademlia.peers[&peer]
            .pending_actions
            .values()
            .map(PeerAction::query_id)
            .collect();
        assert_eq!(queries, HashSet::from([QueryId(0), QueryId(1)]));
        assert_eq!(kademlia.pending_substreams.len(), 2);
    }

    #[tokio::test]
    async fn add_provider_response_fails_query() {
        let (mut kademlia, mut context, _manager) =
            make_kademlia_with(KademliaMode::Client, RemoteAddressMode::All);

        let peer = PeerId::random();
        let query = QueryId(0);
        kademlia.engine.start_find_node(
            query,
            PeerId::random(),
            VecDeque::from([KademliaPeer::new(
                peer,
                vec![],
                ConnectionType::NotConnected,
            )]),
        );
        match kademlia.engine.next_action() {
            Some(QueryAction::SendMessage { peer: queried, .. }) => assert_eq!(queried, peer),
            action => panic!("unexpected action: {action:?}"),
        }

        let key = RecordKey::from(vec![1, 2, 3]);
        let message = KademliaMessage::add_provider(
            key.clone(),
            ContentProvider {
                peer,
                addresses: vec![Multiaddr::from_str("/ip4/8.8.8.8/tcp/30333").unwrap()],
            },
        );
        kademlia
            .on_message_received(
                peer,
                Some(query),
                BytesMut::from(&message[..]),
                Substream::new_mock(
                    peer,
                    SubstreamId::from(0usize),
                    Box::new(MockSubstream::new()),
                ),
            )
            .await
            .unwrap();

        assert!(kademlia.store.get_providers(&key).is_empty());
        assert!(context.event_rx.try_recv().is_err());
        match kademlia.engine.next_action() {
            Some(QueryAction::QueryFailed { query: failed }) => assert_eq!(failed, query),
            action => panic!("unexpected action: {action:?}"),
        }
    }

    #[tokio::test]
    async fn stale_substream_open_failure_after_disconnect_ignored() {
        let (mut kademlia, context, _manager) = make_kademlia();
        let peer = PeerId::random();
        let address = Multiaddr::from_str("/ip4/1.1.1.1/tcp/30333").unwrap();

        let (connection_tx, mut connection_rx) = channel(64);
        let connection_id = ConnectionId::from(0usize);
        context
            .transport_tx
            .send(InnerTransportEvent::ConnectionEstablished {
                peer,
                connection: connection_id,
                endpoint: Endpoint::dialer(address.clone(), connection_id),
                sender: ConnectionHandle::new(connection_id, connection_tx),
            })
            .await
            .unwrap();
        let Some(TransportEvent::ConnectionEstablished { peer, .. }) =
            kademlia.service.next().await
        else {
            panic!("expected `ConnectionEstablished`");
        };
        kademlia.on_connection_established(peer);

        let put_record = |query| QueryAction::PutRecordToFoundNodes {
            query,
            record: Record::new(RecordKey::from(vec![1, 2, 3]), vec![4, 5, 6]),
            peers: vec![KademliaPeer::new(
                peer,
                vec![address.clone()],
                ConnectionType::Connected,
            )],
            quorum: Quorum::All,
        };

        kademlia.on_query_action(put_record(QueryId(0))).await.unwrap();
        let Ok(ProtocolCommand::OpenSubstream {
            substream_id: stale,
            ..
        }) = connection_rx.try_recv()
        else {
            panic!("expected `OpenSubstream`");
        };

        // E.g. the remote reset an inbound substream while ours is still opening.
        kademlia.disconnect_peer(peer, None).await;
        match kademlia.engine.next_action() {
            Some(QueryAction::QueryFailed { query }) => assert_eq!(query, QueryId(0)),
            action => panic!("unexpected action: {action:?}"),
        }

        kademlia.on_query_action(put_record(QueryId(1))).await.unwrap();
        let Ok(ProtocolCommand::OpenSubstream { substream_id, .. }) = connection_rx.try_recv()
        else {
            panic!("expected `OpenSubstream`");
        };

        context
            .transport_tx
            .send(InnerTransportEvent::SubstreamOpenFailure {
                substream: stale,
                error: SubstreamError::ConnectionClosed,
            })
            .await
            .unwrap();
        let Some(TransportEvent::SubstreamOpenFailure { substream, error }) =
            kademlia.service.next().await
        else {
            panic!("expected `SubstreamOpenFailure`");
        };
        kademlia.on_substream_open_failure(substream, error).await;

        if let Some(action) = kademlia.engine.next_action() {
            panic!("unexpected action: {action:?}");
        }
        assert!(kademlia.peers[&peer].pending_actions.contains_key(&substream_id));
        assert_eq!(
            kademlia.pending_substreams,
            HashMap::from([(substream_id, peer)])
        );
    }

    #[tokio::test]
    async fn undecodable_response_fails_query() {
        let (mut kademlia, _context, _manager) =
            make_kademlia_with(KademliaMode::Client, RemoteAddressMode::All);

        let peer = PeerId::random();
        let query = QueryId(0);
        kademlia.engine.start_find_node(
            query,
            PeerId::random(),
            VecDeque::from([KademliaPeer::new(
                peer,
                vec![],
                ConnectionType::NotConnected,
            )]),
        );
        match kademlia.engine.next_action() {
            Some(QueryAction::SendMessage { peer: queried, .. }) => assert_eq!(queried, peer),
            action => panic!("unexpected action: {action:?}"),
        }

        let ping = schema::kademlia::Message {
            r#type: 5,
            ..Default::default()
        };
        assert!(kademlia
            .on_message_received(
                peer,
                Some(query),
                BytesMut::from(&prost::Message::encode_to_vec(&ping)[..]),
                Substream::new_mock(
                    peer,
                    SubstreamId::from(0usize),
                    Box::new(MockSubstream::new()),
                ),
            )
            .await
            .is_err());

        match kademlia.engine.next_action() {
            Some(QueryAction::QueryFailed { query: failed }) => assert_eq!(failed, query),
            action => panic!("unexpected action: {action:?}"),
        }
    }

    #[tokio::test]
    async fn closest_peers_have_the_addresses_of_the_manager() {
        let (mut kademlia, _context, _manager) = make_kademlia();
        let known = PeerId::random();
        let unknown = PeerId::random();
        let address = Multiaddr::from_str("/ip4/1.1.1.1/tcp/30333").unwrap();

        for peer in [known, unknown] {
            kademlia.routing_table.add_known_peer(peer, ConnectionType::NotConnected);
        }
        kademlia.service.add_known_address(&known, std::iter::once(address.clone()));

        let closest = kademlia.closest(&Key::from(PeerId::random()));
        assert_eq!(closest.len(), 1);
        assert_eq!(closest[0].peer, known);
        assert_eq!(
            closest[0].addresses(),
            vec![address.with(Protocol::P2p(known.into()))]
        );
    }

    #[tokio::test]
    async fn only_global_addresses_served_in_global_only_mode() {
        only_global_addresses_served(RemoteAddressMode::GlobalOnly).await;
    }

    #[tokio::test]
    async fn only_global_addresses_served_in_serve_global_only_mode() {
        only_global_addresses_served(RemoteAddressMode::ServeGlobalOnly).await;
    }

    async fn only_global_addresses_served(mode: RemoteAddressMode) {
        let (mut kademlia, _context, _manager) = make_kademlia_with(KademliaMode::Server, mode);
        let public = Multiaddr::from_str("/ip4/1.1.1.1/tcp/30333").unwrap();
        let private = Multiaddr::from_str("/ip4/10.0.0.1/tcp/30333").unwrap();

        let mixed = PeerId::random();
        kademlia
            .service
            .add_known_address(&mixed, [private.clone(), public.clone()].into_iter());
        kademlia.add_known_peer(mixed);
        let private_only = PeerId::random();
        kademlia
            .service
            .add_known_address(&private_only, std::iter::once(private.clone()));
        kademlia.add_known_peer(private_only);

        let (tx, rx) = std::sync::mpsc::channel();
        let mut substream = MockSubstream::new();
        substream.expect_poll_ready().times(1).return_once(|_| Poll::Ready(Ok(())));
        substream.expect_start_send().times(1).return_once(move |response| {
            tx.send(response).unwrap();
            Ok(())
        });
        substream.expect_poll_flush().times(1).return_once(|_| Poll::Ready(Ok(())));

        let requester = PeerId::random();
        kademlia
            .on_message_received(
                requester,
                None,
                BytesMut::from(&KademliaMessage::find_node(PeerId::random().to_bytes())[..]),
                Substream::new_mock(requester, SubstreamId::from(0usize), Box::new(substream)),
            )
            .await
            .unwrap();
        kademlia.executor.next().await.unwrap();

        let response = rx.try_recv().unwrap();
        match KademliaMessage::from_bytes(BytesMut::from(&response[..]), 20) {
            Some(KademliaMessage::FindNode { peers, .. }) => {
                assert_eq!(peers.len(), 1);
                assert_eq!(peers[0].peer, mixed);
                assert_eq!(
                    peers[0].addresses(),
                    vec![public.with(Protocol::P2p(mixed.into()))]
                );
            }
            message => panic!("unexpected message: {message:?}"),
        }

        assert_eq!(kademlia.closest(&Key::from(PeerId::random())).len(), 2);
    }

    #[tokio::test]
    async fn referred_addresses_dont_overflow_find_node_response() {
        let (mut kademlia, _context, _manager) = make_kademlia();

        let honest = PeerId::random();
        let fat = |ports: std::ops::Range<u16>| {
            let host = "a".repeat(2300);
            ports
                .map(|port| Multiaddr::from_str(&format!("/dns/{host}/tcp/{port}")).unwrap())
                .collect::<Vec<_>>()
        };
        let real = Multiaddr::from_str("/ip4/1.1.1.1/tcp/30333").unwrap();

        for addresses in [[vec![real.clone()], fat(0..32)].concat(), fat(32..64)] {
            kademlia.service.add_known_address(&honest, addresses.clone().into_iter());
            kademlia.insert_proven_server(&KademliaPeer::new(
                honest,
                addresses,
                ConnectionType::NotConnected,
            ));
        }
        for _ in 0..19 {
            let peer = PeerId::random();
            kademlia.service.add_known_address(&peer, std::iter::once(real.clone()));
            kademlia.routing_table.add_known_peer(peer, ConnectionType::NotConnected);
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let mut substream = MockSubstream::new();
        substream.expect_poll_ready().times(1).return_once(|_| Poll::Ready(Ok(())));
        substream.expect_start_send().times(1).return_once(move |response| {
            tx.send(response).unwrap();
            Ok(())
        });
        substream.expect_poll_flush().times(1).return_once(|_| Poll::Ready(Ok(())));

        let requester = PeerId::random();
        kademlia
            .on_message_received(
                requester,
                None,
                BytesMut::from(&KademliaMessage::find_node(honest.to_bytes())[..]),
                Substream::new_mock(requester, SubstreamId::from(0usize), Box::new(substream)),
            )
            .await
            .unwrap();
        assert!(std::matches!(
            kademlia.executor.next().await,
            Some(QueryContext {
                result: QueryResult::SendSuccess { .. },
                ..
            })
        ));

        let response = rx.try_recv().unwrap();
        assert!(response.len() <= kademlia.max_message_size);
        match KademliaMessage::from_bytes(BytesMut::from(&response[..]), 20) {
            Some(KademliaMessage::FindNode { peers, .. }) => {
                assert_eq!(peers.len(), 20);
                assert_eq!(peers[0].peer, honest);
            }
            message => panic!("unexpected message: {message:?}"),
        }
    }
}
