// Copyright 2023-2024 litep2p developers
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

//! WebRTC handshaking code for an opening connection.

use crate::{
    config::Role,
    crypto::{ed25519::Keypair, noise::NoiseContext},
    transport::{
        common::InboundOpening,
        webrtc::{
            rtc::Rtc,
            socket::WebRtcSocket,
            util::{extract_framed_message, WebRtcMessage},
            AddressPair,
        },
        Endpoint,
    },
    types::ConnectionId,
    Error, PeerId,
};

use bytes::BytesMut;
use multiaddr::{Multiaddr, Protocol};
use multihash_codetable::Code;
use str0m::{
    channel::ChannelId,
    config::Fingerprint,
    net::{DatagramRecv, DatagramSend, Protocol as Str0mProtocol, Receive},
    Event, IceConnectionState, Input, Output,
};

use std::{net::SocketAddr, sync::Arc, time::Instant};

/// Logging target for the file.
const LOG_TARGET: &str = "litep2p::webrtc::connection";

/// Create Noise prologue.
fn noise_prologue(local_fingerprint: Vec<u8>, remote_fingerprint: Vec<u8>) -> Vec<u8> {
    const PREFIX: &[u8] = b"libp2p-webrtc-noise:";
    let mut prologue =
        Vec::with_capacity(PREFIX.len() + local_fingerprint.len() + remote_fingerprint.len());
    prologue.extend_from_slice(PREFIX);
    prologue.extend_from_slice(&remote_fingerprint);
    prologue.extend_from_slice(&local_fingerprint);

    prologue
}

/// WebRTC connection event.
#[derive(Debug)]
pub enum WebRtcEvent {
    /// Register timeout for the connection.
    Timeout {
        /// Timeout.
        timeout: Instant,
    },

    /// Transmit data to remote peer.
    Transmit {
        /// Destination.
        destination: SocketAddr,

        /// Datagram to transmit.
        datagram: DatagramSend,
    },

    /// Connection closed.
    ConnectionClosed,

    /// Connection established.
    ConnectionOpened {
        /// Remote peer ID.
        peer: PeerId,

        /// Endpoint.
        endpoint: Endpoint,
    },
}

/// Opening WebRTC connection.
///
/// This object is used to track an opening connection which starts with a Noise handshake.
/// After the handshake is done, this object is destroyed and a new WebRTC connection object
/// is created which implements a normal connection event loop dealing with substreams.
pub struct OpeningWebRtcConnection {
    /// Inbound opening capacity and absolute deadline.
    opening: InboundOpening<Instant>,

    /// WebRTC object
    rtc: Rtc,

    /// Connection state.
    state: State,

    /// Connection ID.
    connection_id: ConnectionId,

    /// Noise channel ID.
    noise_channel_id: ChannelId,

    /// Local keypair.
    id_keypair: Keypair,

    /// Addresses of the session.
    addrs: AddressPair,

    /// Socket the session's datagrams are received on and sent from.
    socket: Arc<WebRtcSocket>,

    /// Inbound noise-channel byte buffer for reassembling protobuf frames.
    ///
    /// The libp2p-go msgio implementation issues two separate `Write` calls:
    ///  - variant length
    ///  - protobuf body
    ///
    /// These will become two distinct SCTP messages on the data channel.
    ///
    /// Accumulate raw bytes here and only attempt protobuf decode once a
    /// full `varint length ++ body` frame is available.
    noise_recv_buffer: BytesMut,
}

/// Connection state.
#[derive(Debug)]
enum State {
    /// Connection is poisoned.
    Poisoned,

    /// Connection is closed.
    Closed,

    /// Connection has been opened.
    Opened {
        /// Noise context.
        context: NoiseContext,
    },

    /// Local Noise handshake has been sent to peer and the connection
    /// is waiting for an answer.
    HandshakeSent {
        /// Noise context.
        context: NoiseContext,
    },

    /// Response to local Noise handshake has been received and the connection
    /// is being validated by `TransportManager`.
    Validating {
        /// Noise context.
        context: NoiseContext,
    },
}

impl OpeningWebRtcConnection {
    /// Create new [`OpeningWebRtcConnection`].
    pub fn new(
        rtc: Rtc,
        connection_id: ConnectionId,
        noise_channel_id: ChannelId,
        id_keypair: Keypair,
        addrs: AddressPair,
        socket: Arc<WebRtcSocket>,
        opening: InboundOpening<Instant>,
    ) -> OpeningWebRtcConnection {
        tracing::trace!(
            target: LOG_TARGET,
            ?connection_id,
            ?addrs,
            "new connection opened",
        );

        Self {
            opening,
            rtc,
            state: State::Closed,
            connection_id,
            noise_channel_id,
            id_keypair,
            addrs,
            socket,
            noise_recv_buffer: BytesMut::new(),
        }
    }

    /// Returns the [`ConnectionId`] assigned to this opening connection.
    pub fn connection_id(&self) -> &ConnectionId {
        &self.connection_id
    }

    /// Absolute opening deadline.
    pub fn deadline(&self) -> Instant {
        self.opening.deadline
    }

    /// Whether the DTLS handshake has completed.
    ///
    /// Until then nothing shows that the remote address is real: the peer picks the ICE
    /// credentials itself, so a sender that never sees a reply can still start an opening.
    /// It cannot complete DTLS, as that depends on values chosen by the local node.
    pub fn dtls_connected(&self) -> bool {
        matches!(
            self.state,
            State::Opened { .. } | State::HandshakeSent { .. } | State::Validating { .. }
        )
    }

    /// Access the `Rtc` object.
    #[cfg(test)]
    pub fn rtc_mut(&mut self) -> &mut Rtc {
        &mut self.rtc
    }

    /// Whether the opening deadline has elapsed.
    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.opening.deadline
    }

    /// Socket the session's datagrams are received on and sent from.
    pub fn socket(&self) -> &Arc<WebRtcSocket> {
        &self.socket
    }

    /// Get remote fingerprint to bytes.
    fn remote_fingerprint(&mut self) -> crate::Result<Vec<u8>> {
        let fingerprint = self
            .rtc
            .direct_api()
            .remote_dtls_fingerprint()
            .ok_or(Error::Other("fingerprint expected to exist".to_string()))?;
        Self::fingerprint_to_bytes(&fingerprint)
    }

    /// Get local fingerprint as bytes.
    fn local_fingerprint(&mut self) -> crate::Result<Vec<u8>> {
        let fingerprint = self
            .rtc
            .direct_api()
            .local_dtls_fingerprint()
            .ok_or(Error::Other("fingerprint expected to exist".to_string()))?;
        Self::fingerprint_to_bytes(&fingerprint)
    }

    /// Convert `Fingerprint` to bytes.
    fn fingerprint_to_bytes(fingerprint: &Fingerprint) -> crate::Result<Vec<u8>> {
        multihash::Multihash::<64>::wrap(Code::Sha2_256.into(), &fingerprint.bytes)
            .map_err(|_| Error::Other("fingerprint's len expected to be 32 bytes".to_string()))
            .map(|fingerprint| fingerprint.to_bytes())
    }

    /// Once a Noise data channel has been opened, even though the light client was the dialer,
    /// the WebRTC server will act as the dialer as per the specification.
    ///
    /// Create the first Noise handshake message and send it to remote peer.
    fn on_noise_channel_open(&mut self) -> crate::Result<()> {
        tracing::trace!(
            target: LOG_TARGET,
            connection_id = ?self.connection_id,
            peer = ?self.addrs.remote,
            "send initial noise handshake",
        );

        let State::Opened { mut context } = std::mem::replace(&mut self.state, State::Poisoned)
        else {
            return Err(Error::InvalidState);
        };

        // create first noise handshake and send it to remote peer
        let payload = WebRtcMessage::encode(context.first_message(Role::Dialer)?, None);

        let succeeded = self
            .rtc
            .channel(self.noise_channel_id)
            .ok_or(Error::ChannelDoesntExist)?
            .write(true, payload.as_slice())
            .map_err(Error::WebRtc)?;

        if !succeeded {
            tracing::error!(
                target: LOG_TARGET,
                connection_id = ?self.connection_id,
                "sending first noise handshake message failed: channel full"
            );
            return Err(Error::ChannelClogged);
        }

        self.state = State::HandshakeSent { context };
        Ok(())
    }

    /// Handle timeout.
    pub fn on_timeout(&mut self) -> crate::Result<()> {
        if self.is_expired() {
            return Err(Error::Timeout);
        }

        if let Err(error) = self.rtc.handle_input(Input::Timeout(Instant::now())) {
            tracing::error!(
                target: LOG_TARGET,
                connection_id = ?self.connection_id,
                peer = ?self.addrs.remote,
                ?error,
                "failed to handle timeout for `Rtc`"
            );

            self.rtc.disconnect();
            return Err(Error::Disconnected);
        }

        Ok(())
    }

    /// Handle Noise handshake response.
    ///
    /// The message contains remote's peer ID which is used by the `TransportManager` to validate
    /// the connection. Note the Noise handshake requires one more messages to be sent by the dialer
    /// (us) but the inbound connection must first be verified by the `TransportManager` which will
    /// either accept or reject the connection.
    ///
    /// If the peer is accepted, [`OpeningWebRtcConnection::on_accept()`] is called which creates
    /// the final Noise message and sends it to the remote peer, concluding the handshake.
    fn on_noise_channel_data(&mut self, data: Vec<u8>) -> crate::Result<Option<WebRtcEvent>> {
        tracing::trace!(
            target: LOG_TARGET,
            connection_id = ?self.connection_id,
            peer = ?self.addrs.remote,
            len = data.len(),
            buffered = self.noise_recv_buffer.len(),
            "noise channel data received",
        );

        self.noise_recv_buffer.extend_from_slice(&data);

        let body = match extract_framed_message(&mut self.noise_recv_buffer)? {
            Some(body) => body,
            None => {
                tracing::trace!(
                    target: LOG_TARGET,
                    connection_id = ?self.connection_id,
                    peer = ?self.addrs.remote,
                    buffered = self.noise_recv_buffer.len(),
                    "incomplete noise frame, waiting for more bytes",
                );
                return Ok(None);
            }
        };

        tracing::trace!(
            target: LOG_TARGET,
            connection_id = ?self.connection_id,
            peer = ?self.addrs.remote,
            "handle noise handshake reply",
        );

        let State::HandshakeSent { mut context } =
            std::mem::replace(&mut self.state, State::Poisoned)
        else {
            return Err(Error::InvalidState);
        };

        // Decode errors are not recoverable.
        let WebRtcMessage {
            payload: Some(message),
            flag: None,
        } = WebRtcMessage::decode(&body)?
        else {
            tracing::debug!(
                target: LOG_TARGET,
                connection_id = ?self.connection_id,
                peer = ?self.addrs.remote,
                "non-payload frame during noise handshake, closing channel"
            );
            return Err(Error::ConnectionClosed);
        };
        let remote_peer_id = context.get_remote_peer_id(&message)?;

        tracing::trace!(
            target: LOG_TARGET,
            connection_id = ?self.connection_id,
            peer = ?self.addrs.remote,
            ?remote_peer_id,
            "remote reply parsed successfully",
        );

        self.state = State::Validating { context };

        let remote_fingerprint = self
            .rtc
            .direct_api()
            .remote_dtls_fingerprint()
            .ok_or(Error::InvalidState)?
            .bytes;

        let certificate =
            multihash::Multihash::<64>::wrap(Code::Sha2_256.into(), &remote_fingerprint)
                .map_err(|_| Error::InvalidCertificate)?;

        let address = Multiaddr::empty()
            .with(Protocol::from(self.addrs.remote.ip()))
            .with(Protocol::Udp(self.addrs.remote.port()))
            .with(Protocol::WebRTCDirect)
            .with(Protocol::Certhash(certificate))
            .with(Protocol::P2p(remote_peer_id.into()));

        Ok(Some(WebRtcEvent::ConnectionOpened {
            peer: remote_peer_id,
            endpoint: Endpoint::listener(address, self.connection_id),
        }))
    }

    /// Accept connection by sending the final Noise handshake message
    /// and return the `Rtc` object for further use.
    pub fn on_accept(mut self) -> crate::Result<Rtc> {
        if self.is_expired() {
            return Err(Error::Timeout);
        }

        tracing::trace!(
            target: LOG_TARGET,
            connection_id = ?self.connection_id,
            peer = ?self.addrs.remote,
            "accept webrtc connection",
        );

        let State::Validating { mut context } = std::mem::replace(&mut self.state, State::Poisoned)
        else {
            return Err(Error::InvalidState);
        };

        // create second noise handshake message and send it to remote
        let payload = WebRtcMessage::encode(context.second_message()?, None);

        let mut channel =
            self.rtc.channel(self.noise_channel_id).ok_or(Error::ChannelDoesntExist)?;

        let succeeded = channel.write(true, payload.as_slice()).map_err(Error::WebRtc)?;

        if !succeeded {
            tracing::error!(
                target: LOG_TARGET,
                connection_id = ?self.connection_id,
                "sending second noise handshake message failed: channel full"
            );
            return Err(Error::ChannelClogged);
        }

        self.rtc.direct_api().close_data_channel(self.noise_channel_id);

        // Closing the channel may have discarded the `Rtc`.
        if !self.rtc.is_alive() {
            return Err(Error::Disconnected);
        }

        Ok(self.rtc)
    }

    /// Handle input from peer.
    pub fn on_input(&mut self, buffer: DatagramRecv) -> crate::Result<()> {
        if self.is_expired() {
            return Err(Error::Timeout);
        }

        tracing::trace!(
            target: LOG_TARGET,
            peer = ?self.addrs.remote,
            "handle input from peer",
        );

        let message = Input::Receive(
            Instant::now(),
            Receive {
                source: self.addrs.remote,
                proto: Str0mProtocol::Udp,
                destination: self.addrs.local,
                contents: buffer,
            },
        );

        // Let str0m handle input validation internally, similar to how the initial STUN packet is
        // handled
        self.rtc.handle_input(message).map_err(|error| {
            tracing::debug!(
                target: LOG_TARGET,
                source = ?self.addrs.remote,
                ?error,
                "failed to handle data"
            );
            Error::InputRejected
        })
    }

    /// Progress the state of [`OpeningWebRtcConnection`].
    pub fn poll_process(&mut self) -> WebRtcEvent {
        if !self.rtc.is_alive() {
            tracing::debug!(
                target: LOG_TARGET,
                connection_id = ?self.connection_id,
                peer = ?self.addrs.remote,
                "`Rtc` is not alive, closing `WebRtcConnection`"
            );

            return WebRtcEvent::ConnectionClosed;
        }

        loop {
            if self.is_expired() {
                return WebRtcEvent::ConnectionClosed;
            }

            let output = match self.rtc.poll_output() {
                Ok(output) => output,
                Err(error) => {
                    tracing::debug!(
                        target: LOG_TARGET,
                        connection_id = ?self.connection_id,
                        peer = ?self.addrs.remote,
                        ?error,
                        "`WebRtcConnection::poll_process()` failed",
                    );

                    return WebRtcEvent::ConnectionClosed;
                }
            };

            match output {
                Output::Transmit(transmit) => {
                    tracing::trace!(
                        target: LOG_TARGET,
                        connection_id = ?self.connection_id,
                        peer = ?self.addrs.remote,
                        "transmit data",
                    );

                    return WebRtcEvent::Transmit {
                        destination: transmit.destination,
                        datagram: transmit.contents,
                    };
                }
                Output::Timeout(timeout) => {
                    return WebRtcEvent::Timeout {
                        timeout: timeout.min(self.opening.deadline),
                    };
                }
                Output::Event(e) => match e {
                    Event::IceConnectionStateChange(v) =>
                        if v == IceConnectionState::Disconnected {
                            tracing::trace!(
                                target: LOG_TARGET,
                                connection_id = ?self.connection_id,
                                peer = ?self.addrs.remote,
                                "ice connection closed",
                            );
                            return WebRtcEvent::ConnectionClosed;
                        },
                    Event::ChannelOpen(channel_id, name) => {
                        tracing::trace!(
                            target: LOG_TARGET,
                            connection_id = ?self.connection_id,
                            peer = ?self.addrs.remote,
                            ?channel_id,
                            ?name,
                            "channel opened",
                        );

                        if channel_id != self.noise_channel_id {
                            tracing::warn!(
                                target: LOG_TARGET,
                                connection_id = ?self.connection_id,
                                peer = ?self.addrs.remote,
                                ?channel_id,
                                "ignoring opened channel",
                            );
                            // Do not silently ignore channels opened during the noise handshake.
                            // Close them instead.
                            //
                            // As stated in the spec under the Connection-Security section:
                            // Implementations MAY open streams before completion of the Noise
                            // handshake. Applications MUST take special
                            // care what application data they send,
                            // since at this point the peer is not yet authenticated.
                            self.rtc.direct_api().close_data_channel(channel_id);
                            continue;
                        }

                        if let Err(error) = self.on_noise_channel_open() {
                            tracing::debug!(
                                target: LOG_TARGET,
                                connection_id = ?self.connection_id,
                                peer = ?self.addrs.remote,
                                ?error,
                                "noise channel open failed",
                            );
                            return WebRtcEvent::ConnectionClosed;
                        }
                    }
                    Event::ChannelData(data) => {
                        tracing::trace!(
                            target: LOG_TARGET,
                            connection_id = ?self.connection_id,
                            peer = ?self.addrs.remote,
                            "data received over channel",
                        );

                        if data.id != self.noise_channel_id {
                            tracing::warn!(
                                target: LOG_TARGET,
                                channel_id = ?data.id,
                                connection_id = ?self.connection_id,
                                peer = ?self.addrs.remote,
                                "ignoring data from channel",
                            );
                            continue;
                        }

                        match self.on_noise_channel_data(data.data) {
                            Ok(Some(event)) => return event,
                            Ok(None) => continue,
                            Err(error) => {
                                tracing::debug!(
                                    target: LOG_TARGET,
                                    connection_id = ?self.connection_id,
                                    peer = ?self.addrs.remote,
                                    ?error,
                                    "noise channel data handling failed",
                                );
                                return WebRtcEvent::ConnectionClosed;
                            }
                        }
                    }
                    Event::ChannelClose(channel_id) => {
                        tracing::debug!(
                            target: LOG_TARGET,
                            connection_id = ?self.connection_id,
                            peer = ?self.addrs.remote,
                            ?channel_id,
                            "channel closed",
                        );
                    }
                    Event::Connected => match std::mem::replace(&mut self.state, State::Poisoned) {
                        State::Closed => {
                            let remote_fingerprint = match self.remote_fingerprint() {
                                Ok(fingerprint) => fingerprint,
                                Err(err) => {
                                    tracing::debug!(
                                        target: LOG_TARGET,
                                        connection_id = ?self.connection_id,
                                        peer = ?self.addrs.remote,
                                        ?err,
                                        "Failed creating remote peer fingerprint"
                                    );
                                    return WebRtcEvent::ConnectionClosed;
                                }
                            };

                            let local_fingerprint = match self.local_fingerprint() {
                                Ok(fingerprint) => fingerprint,
                                Err(err) => {
                                    tracing::debug!(
                                        target: LOG_TARGET,
                                        connection_id = ?self.connection_id,
                                        peer = ?self.addrs.remote,
                                        ?err,
                                        "Failed creating local peer fingerprint"
                                    );
                                    return WebRtcEvent::ConnectionClosed;
                                }
                            };

                            let context = match NoiseContext::with_prologue(
                                &self.id_keypair,
                                noise_prologue(local_fingerprint, remote_fingerprint),
                            ) {
                                Ok(context) => context,
                                Err(err) => {
                                    tracing::error!(
                                        target: LOG_TARGET,
                                        connection_id = ?self.connection_id,
                                        peer = ?self.addrs.remote,
                                        "NoiseContext failed with error {err}",
                                    );

                                    return WebRtcEvent::ConnectionClosed;
                                }
                            };

                            tracing::debug!(
                                target: LOG_TARGET,
                                connection_id = ?self.connection_id,
                                peer = ?self.addrs.remote,
                                "connection opened",
                            );

                            self.state = State::Opened { context };
                        }
                        state => {
                            tracing::debug!(
                                target: LOG_TARGET,
                                connection_id = ?self.connection_id,
                                peer = ?self.addrs.remote,
                                ?state,
                                "invalid state for connection"
                            );
                            return WebRtcEvent::ConnectionClosed;
                        }
                    },
                    event => {
                        tracing::warn!(target: LOG_TARGET, ?event, "unhandled event");
                    }
                },
            }
        }
    }
}
