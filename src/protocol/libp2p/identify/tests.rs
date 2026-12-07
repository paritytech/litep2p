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

use super::*;
use crate::{
    config::ConfigBuilder,
    mock::substream::MockSubstream,
    protocol::SubstreamKeepAlive,
    transport::{
        manager::TransportManagerBuilder, tcp::config::Config as TcpConfig, KEEP_ALIVE_TIMEOUT,
    },
    Litep2p,
};
use multiaddr::{Multiaddr, Protocol};
use std::task::Poll;

fn create_litep2p() -> (
    Litep2p,
    Box<dyn Stream<Item = IdentifyEvent> + Send + Unpin>,
    PeerId,
) {
    let (identify_config, identify) =
        Config::new("1.0.0".to_string(), Some("litep2p/1.0.0".to_string()));

    let keypair = crate::crypto::ed25519::Keypair::generate();
    let peer = PeerId::from_public_key(&crate::crypto::PublicKey::Ed25519(keypair.public()));
    let config = ConfigBuilder::new()
        .with_keypair(keypair)
        .with_tcp(TcpConfig {
            listen_addresses: vec!["/ip6/::1/tcp/0".parse().unwrap()],
            ..Default::default()
        })
        .with_libp2p_identify(identify_config)
        .build();

    (Litep2p::new(config).unwrap(), identify, peer)
}

#[tokio::test]
async fn update_identify_addresses() {
    // Create two instances of litep2p
    let (mut litep2p1, mut event_stream1, peer1) = create_litep2p();
    let (mut litep2p2, mut event_stream2, _peer2) = create_litep2p();
    let litep2p1_address = litep2p1.listen_addresses().next().unwrap();

    let multiaddr: Multiaddr = "/ip6/::9/tcp/111".parse().unwrap();
    // Litep2p1 is now reporting the new address.
    assert!(litep2p1.public_addresses().add_address(multiaddr.clone()).unwrap());

    // Dial `litep2p1`
    litep2p2.dial_address(litep2p1_address.clone()).await.unwrap();

    let expected_multiaddr = multiaddr.with(Protocol::P2p(peer1.into()));

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = litep2p1.next_event() => {}
                _event = event_stream1.next() => {}
            }
        }
    });

    loop {
        tokio::select! {
            _ = litep2p2.next_event() => {}
            event = event_stream2.next() => match event {
                Some(IdentifyEvent::PeerIdentified {
                    listen_addresses,
                    ..
                }) => {
                    assert!(listen_addresses.iter().any(|address| address == &expected_multiaddr));
                    break;
                }
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn identify_response_fits_payload_size() {
    let (mut litep2p1, mut event_stream1, _peer1) = create_litep2p();
    let (mut litep2p2, _event_stream2, _peer2) = create_litep2p();
    for host in 0..100 {
        let label = "a".repeat(60);
        let address = format!("/dns/{host}.{label}.{label}.example/tcp/30333");
        litep2p2.public_addresses().add_address(address.parse().unwrap()).unwrap();
    }

    let address = litep2p2.listen_addresses().next().unwrap().clone();
    litep2p1.dial_address(address).await.unwrap();
    tokio::spawn(async move { while litep2p2.next_event().await.is_some() {} });

    let identified = async {
        loop {
            tokio::select! {
                _ = litep2p1.next_event() => {}
                event = event_stream1.next() => {
                    let Some(IdentifyEvent::PeerIdentified { listen_addresses, .. }) = event else {
                        panic!("identify stream ended");
                    };
                    break listen_addresses;
                }
            }
        }
    };
    let listen_addresses = tokio::time::timeout(Duration::from_secs(10), identified)
        .await
        .expect("peer to be identified");
    assert!(!listen_addresses.is_empty());
}

#[tokio::test]
async fn listen_addresses_bound_dials_at_third_party() {
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut victim_ports = Vec::new();
    for _ in 0..40 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        victim_ports.push(listener.local_addr().unwrap().port());

        let accepted = accepted.clone();
        tokio::spawn(async move {
            while listener.accept().await.is_ok() {
                accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
    }

    let (mut litep2p1, mut event_stream1, _peer1) = create_litep2p();
    let (mut litep2p2, _event_stream2, peer2) = create_litep2p();
    for port in victim_ports {
        let address: Multiaddr = format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap();
        litep2p2.public_addresses().add_address(address).unwrap();
    }

    let address = litep2p2.listen_addresses().next().unwrap().clone();
    litep2p1.dial_address(address).await.unwrap();

    let attacker = tokio::spawn(async move { while litep2p2.next_event().await.is_some() {} });

    let listen_addresses = loop {
        tokio::select! {
            _ = litep2p1.next_event() => {}
            event = event_stream1.next() => {
                let Some(IdentifyEvent::PeerIdentified { listen_addresses, .. }) = event else {
                    panic!("identify stream ended");
                };
                break listen_addresses;
            }
        }
    };
    litep2p1.add_known_address(peer2, listen_addresses.into_iter());

    attacker.abort();
    while !std::matches!(
        litep2p1.next_event().await,
        Some(crate::Litep2pEvent::ConnectionClosed { .. })
    ) {}

    litep2p1.dial(&peer2).await.unwrap();
    while !std::matches!(
        litep2p1.next_event().await,
        Some(
            crate::Litep2pEvent::DialFailure { .. } | crate::Litep2pEvent::ListDialFailures { .. }
        )
    ) {}

    assert_eq!(
        accepted.load(std::sync::atomic::Ordering::SeqCst),
        MAX_ADDRESSES_PER_HOST
    );
}

fn raw(addresses: &[&str]) -> Vec<Vec<u8>> {
    addresses
        .iter()
        .map(|address| address.parse::<Multiaddr>().unwrap().to_vec())
        .collect()
}

#[test]
fn undialable_listen_addresses_are_dropped() {
    let dialable = [
        "/ip4/1.1.1.1/tcp/30333",
        "/dns/example.com/tcp/443/wss",
        "/ip6/2001:db8::1/udp/30333/quic-v1",
    ];
    let mut addresses = raw(&[
        "/ip4/0.0.0.0/tcp/30333",
        "/ip6/::/tcp/30333",
        "/ip4/224.0.0.1/tcp/30333",
        "/ip4/255.255.255.255/tcp/30333",
        "/ip6/ff02::1/tcp/30333",
        "/ip6/::ffff:0.0.0.0/tcp/30333",
        "/ip6/::ffff:224.0.0.1/tcp/30333",
        "/ip6/::ffff:255.255.255.255/tcp/30333",
        "/ip4/1.1.1.1/tcp/0",
        "/ip4/1.1.1.1",
        "/tcp/30333",
        "/dnsaddr/example.com",
        "/dns/1.1.1.1/tcp/30333",
        "/dns4/0.0.0.0/tcp/30333",
        "/dns6/::1/tcp/30333",
        "/dns/0:0::1./tcp/30333",
    ]);
    let peer = PeerId::random();
    let other = PeerId::random();
    addresses.extend(raw(&[
        &format!("/ip4/1.1.1.1/tcp/30333/p2p/{other}/p2p-circuit"),
        &format!("/ip4/1.1.1.1/tcp/30333/p2p/{other}/ws"),
        &format!("/ip4/1.1.1.1/tcp/30333/p2p/{peer}/ws"),
        &format!("/ip4/1.1.1.1/tcp/30333/p2p/{peer}/p2p/{peer}"),
    ]));
    addresses.extend(raw(&dialable));
    addresses.push(vec![0xff, 0xff]);

    let expected: Vec<Multiaddr> = dialable
        .iter()
        .map(|address| address.parse::<Multiaddr>().unwrap().with(Protocol::P2p(peer.into())))
        .collect();
    assert_eq!(parse_listen_addresses(peer, addresses), expected);
}

#[test]
fn listen_addresses_are_deduplicated() {
    let peer = PeerId::random();
    let address: Multiaddr = "/ip4/1.1.1.1/tcp/30333".parse().unwrap();
    let with_peer = address.clone().with(Protocol::P2p(peer.into()));

    let addresses = vec![address.to_vec(), with_peer.to_vec(), address.to_vec()];
    assert_eq!(parse_listen_addresses(peer, addresses), vec![with_peer]);
}

#[test]
fn listen_addresses_are_limited_per_host() {
    let addresses: Vec<String> = (1..=10)
        .flat_map(|port| {
            [
                format!("/ip4/1.1.1.1/tcp/{port}"),
                format!("/ip6/::ffff:1.1.1.1/tcp/{port}"),
                format!("/ip6/2001:db8::1/tcp/{port}"),
                format!("/dns/example.com/tcp/{port}"),
                format!("/dns4/EXAMPLE.com./tcp/{port}/ws"),
            ]
        })
        .chain(["/ip4/2.2.2.2/tcp/30333".to_string()])
        .collect();
    let addresses: Vec<&str> = addresses.iter().map(String::as_str).collect();

    let parsed = parse_listen_addresses(PeerId::random(), raw(&addresses));
    assert_eq!(parsed.len(), 3 * MAX_ADDRESSES_PER_HOST + 1);
}

#[test]
fn ipv6_listen_addresses_in_one_prefix_are_kept() {
    let addresses: Vec<String> = (1..=8)
        .flat_map(|host| {
            [
                format!("/ip6/2001:db8:0:1::{host:x}/tcp/30333"),
                format!("/ip6/2001:db8:0:1::{host:x}/tcp/30334/ws"),
            ]
        })
        .collect();
    let addresses: Vec<&str> = addresses.iter().map(String::as_str).collect();

    let parsed = parse_listen_addresses(PeerId::random(), raw(&addresses));
    assert_eq!(parsed.len(), addresses.len());
}

#[test]
fn dns_listen_addresses_with_several_names_are_kept() {
    let addresses: Vec<String> = ["a.example.com", "b.example.com", "c.example.org"]
        .into_iter()
        .flat_map(|name| {
            [
                format!("/dns/{name}/tcp/30333"),
                format!("/dns/{name}/tcp/30334/ws"),
            ]
        })
        .chain(["/dns/a.example.com/tcp/443/wss".to_string()])
        .collect();
    let addresses: Vec<&str> = addresses.iter().map(String::as_str).collect();

    let parsed = parse_listen_addresses(PeerId::random(), raw(&addresses));
    assert_eq!(parsed.len(), addresses.len());
}

#[test]
fn dns_listen_addresses_are_limited() {
    let addresses: Vec<String> = (1..=MAX_LISTEN_ADDRESSES)
        .map(|name| format!("/dns/n{name}.1-1-1-1.sslip.io/tcp/30333"))
        .chain(["/ip4/2.2.2.2/tcp/30333".to_string()])
        .collect();
    let addresses: Vec<&str> = addresses.iter().map(String::as_str).collect();

    let parsed = parse_listen_addresses(PeerId::random(), raw(&addresses));
    assert_eq!(parsed.len(), MAX_DNS_ADDRESSES + 1);
    assert!(parsed[..MAX_DNS_ADDRESSES]
        .iter()
        .all(|address| std::matches!(Host::from(address), Host::Dns(_))));
    assert!(Host::from(&parsed[MAX_DNS_ADDRESSES]) == Host::Ip("2.2.2.2".parse().unwrap()));
}

#[test]
fn local_addresses_are_sent_once_public_first() {
    let peer = PeerId::random();
    let public: Multiaddr = "/ip4/1.1.1.1/tcp/30333".parse().unwrap();
    let public = public.with(Protocol::P2p(peer.into()));

    let listen: HashSet<Multiaddr> = (1..=40)
        .map(|host| format!("/ip4/10.0.0.{host}/tcp/30333"))
        .chain(["/ip4/1.1.1.1/tcp/30333".to_string()])
        .flat_map(|address| {
            let address: Multiaddr = address.parse().unwrap();
            [address.clone(), address.with(Protocol::P2p(peer.into()))]
        })
        .collect();

    let addresses = local_addresses(vec![public.clone()], listen);
    assert_eq!(addresses.len(), 41);
    assert_eq!(addresses[0], public);
    assert!(addresses
        .iter()
        .all(|address| std::matches!(address.iter().last(), Some(Protocol::P2p(_)))));

    let addresses = addresses.iter().map(Multiaddr::to_vec).collect();
    assert_eq!(parse_listen_addresses(peer, addresses)[0], public);
}

#[test]
fn local_addresses_are_limited_per_host() {
    let peer = PeerId::random();
    let public = (1..=20)
        .map(|port| format!("/ip4/1.1.1.1/tcp/{port}/p2p/{peer}").parse().unwrap())
        .collect();
    let listen: HashSet<Multiaddr> = (1..=20)
        .map(|host| format!("/ip4/2.2.2.{host}/tcp/30333/p2p/{peer}").parse().unwrap())
        .collect();

    let addresses = local_addresses(public, listen.clone())
        .iter()
        .take(MAX_LISTEN_ADDRESSES)
        .map(Multiaddr::to_vec)
        .collect();
    let parsed = parse_listen_addresses(peer, addresses);

    assert_eq!(parsed.len(), MAX_ADDRESSES_PER_HOST + listen.len());
    assert!(parsed[..MAX_ADDRESSES_PER_HOST]
        .iter()
        .all(|address| Host::from(address) == Host::Ip("1.1.1.1".parse().unwrap())));
    assert!(listen.iter().all(|address| parsed.contains(address)));
}

#[test]
fn local_dns_addresses_are_limited() {
    let peer = PeerId::random();
    let public = (1..=20)
        .map(|name| format!("/dns/n{name}.example.com/tcp/30333/p2p/{peer}").parse().unwrap())
        .collect();
    let listen: HashSet<Multiaddr> = (1..=4)
        .map(|host| format!("/ip4/2.2.2.{host}/tcp/30333/p2p/{peer}").parse().unwrap())
        .collect();

    let addresses = local_addresses(public, listen.clone());
    assert_eq!(addresses.len(), MAX_DNS_ADDRESSES + listen.len());
    assert!(listen.iter().all(|address| addresses.contains(address)));

    let addresses = addresses.iter().map(Multiaddr::to_vec).collect();
    assert_eq!(
        parse_listen_addresses(peer, addresses).len(),
        MAX_DNS_ADDRESSES + listen.len()
    );
}

#[test]
fn local_dns_and_ipv6_addresses_are_all_sent() {
    let peer = PeerId::random();
    let public: Vec<Multiaddr> = ["a.example.com", "b.example.org"]
        .into_iter()
        .flat_map(|name| {
            [
                format!("/dns/{name}/tcp/30333/p2p/{peer}"),
                format!("/dns/{name}/tcp/30334/ws/p2p/{peer}"),
                format!("/dns/{name}/tcp/443/wss/p2p/{peer}"),
            ]
        })
        .map(|address| address.parse().unwrap())
        .collect();
    let listen: HashSet<Multiaddr> = (1..=4)
        .flat_map(|host| {
            [
                format!("/ip6/2001:db8::{host:x}/tcp/30333/p2p/{peer}"),
                format!("/ip6/2001:db8::{host:x}/tcp/30334/ws/p2p/{peer}"),
            ]
        })
        .map(|address| address.parse().unwrap())
        .collect();

    let addresses = local_addresses(public.clone(), listen.clone());
    assert_eq!(addresses.len(), public.len() + listen.len());

    let addresses = addresses.iter().map(Multiaddr::to_vec).collect();
    assert_eq!(
        parse_listen_addresses(peer, addresses).len(),
        public.len() + listen.len()
    );
}

#[test]
fn public_addresses_are_sent_in_insertion_order() {
    let peer = PeerId::random();
    let public = crate::addresses::PublicAddresses::new(peer);
    let addresses: Vec<Multiaddr> = (1..=20)
        .map(|port| format!("/ip4/1.1.1.1/tcp/{port}/p2p/{peer}"))
        .chain((1..=40).map(|host| format!("/ip4/2.2.2.{host}/tcp/30333/p2p/{peer}")))
        .map(|address| address.parse().unwrap())
        .collect();
    for address in &addresses {
        public.add_address(address.clone()).unwrap();
    }

    let sent = local_addresses(public.get_addresses(), HashSet::new())
        .iter()
        .take(MAX_LISTEN_ADDRESSES)
        .map(Multiaddr::to_vec)
        .collect();

    let expected: Vec<_> = addresses[..MAX_ADDRESSES_PER_HOST]
        .iter()
        .chain(&addresses[20..])
        .take(MAX_LISTEN_ADDRESSES)
        .cloned()
        .collect();
    assert_eq!(parse_listen_addresses(peer, sent), expected);
}

#[test]
fn global_listen_addresses_are_sent_first() {
    let peer = PeerId::random();
    let global: Multiaddr = format!("/ip4/1.1.1.1/tcp/30333/p2p/{peer}").parse().unwrap();
    let listen: HashSet<Multiaddr> = (1..=40)
        .map(|host| format!("/ip4/10.0.0.{host}/tcp/30333/p2p/{peer}"))
        .chain([format!("/ip6/::1/tcp/30333/p2p/{peer}"), global.to_string()])
        .map(|address| address.parse().unwrap())
        .collect();

    assert_eq!(local_addresses(Vec::new(), listen)[0], global);
}

#[test]
fn listen_addresses_are_limited() {
    let addresses: Vec<String> =
        (1..=100).map(|host| format!("/ip4/10.0.0.{host}/tcp/30333")).collect();
    let addresses: Vec<&str> = addresses.iter().map(String::as_str).collect();

    let parsed = parse_listen_addresses(PeerId::random(), raw(&addresses));
    assert_eq!(parsed.len(), MAX_LISTEN_ADDRESSES);
}

#[test]
fn undialable_observed_addresses_are_dropped() {
    let peer = PeerId::random();
    let local_peer_id = PeerId::random();
    let parse = |address: &str| {
        let address = address.parse::<Multiaddr>().unwrap().to_vec();
        parse_observed_address(peer, local_peer_id, address)
    };

    for address in [
        "/ip4/0.0.0.0/tcp/30333",
        "/ip4/224.0.0.1/tcp/30333",
        "/ip6/::ffff:0.0.0.0/tcp/30333",
        "/ip6/::ffff:224.0.0.1/tcp/30333",
        "/ip4/1.1.1.1/tcp/0",
        "/ip4/1.1.1.1",
        "/dnsaddr/example.com",
        "/dns/1.1.1.1/tcp/30333",
        "/dns6/::/tcp/30333",
        &format!("/p2p/{local_peer_id}"),
        &format!("/ip4/1.1.1.1/tcp/30333/p2p/{peer}"),
    ] {
        assert_eq!(parse(address), None, "{address}");
    }

    for address in [
        "/ip4/1.1.1.1/tcp/30333",
        &format!("/ip4/1.1.1.1/tcp/30333/ws/p2p/{local_peer_id}"),
        "/dns/example.com/tcp/443/wss",
        "/ip6/2001:db8::1/udp/30333/quic-v1",
        "/ip4/1.1.1.1/udp/30333/webrtc-direct/certhash/uEiDDq4_xNyDorZBH3TlGazyJdOWSwvo4PUo5YHFMrvDE8g",
    ] {
        assert_eq!(parse(address), Some(address.parse().unwrap()), "{address}");
    }

    assert_eq!(
        parse_observed_address(peer, local_peer_id, vec![0xff, 0xff]),
        None
    );
}

fn inbound_identify() -> Identify {
    let manager = TransportManagerBuilder::new().build();
    let keypair = crate::crypto::ed25519::Keypair::generate();
    let (service, _tx) = TransportService::new(
        PeerId::random(),
        ProtocolName::from(PROTOCOL_NAME),
        Vec::new(),
        Default::default(),
        manager.transport_manager_handle(),
        KEEP_ALIVE_TIMEOUT,
        SubstreamKeepAlive::No,
    );
    let (mut config, _events) = Config::new("1.0.0".to_string(), None);
    config.public = Some(PublicKey::Ed25519(keypair.public()));
    Identify::new(service, config)
}

fn open_inbound(identify: &mut Identify, peer: PeerId) {
    let mut substream = MockSubstream::new();
    substream.expect_poll_ready().returning(|_| Poll::Ready(Ok(())));
    substream.expect_start_send().returning(|_| Ok(()));
    substream.expect_poll_flush().returning(|_| Poll::Ready(Ok(())));
    substream.expect_poll_close().returning(|_| Poll::Ready(Ok(())));
    let substream = Substream::new_mock(peer, SubstreamId::from(0usize), Box::new(substream));
    identify.on_inbound_substream(peer, ProtocolName::from(PROTOCOL_NAME), substream);
}

#[tokio::test]
async fn pending_inbound_requests_are_limited_per_peer() {
    let mut identify = inbound_identify();

    let peer = PeerId::random();
    for _ in 0..=MAX_INBOUND_PER_PEER {
        open_inbound(&mut identify, peer);
    }
    assert_eq!(identify.pending_inbound.len(), MAX_INBOUND_PER_PEER);

    open_inbound(&mut identify, PeerId::random());
    assert_eq!(identify.pending_inbound.len(), MAX_INBOUND_PER_PEER + 1);

    for _ in 0..=MAX_INBOUND_PER_PEER {
        let peer = identify.pending_inbound.next().await.unwrap();
        identify.on_inbound_finished(peer);
    }
    assert!(identify.inbound_per_peer.is_empty());

    open_inbound(&mut identify, peer);
    assert_eq!(identify.pending_inbound.len(), 1);
}

#[tokio::test]
async fn inbound_requests_are_rate_limited_per_peer() {
    let mut identify = inbound_identify();
    let peer = PeerId::random();
    let endpoint = Endpoint::listener(
        "/ip4/1.1.1.1/tcp/1".parse().unwrap(),
        crate::types::ConnectionId::from(0usize),
    );
    identify.peers.insert(peer, endpoint.clone());

    // A peer that reads each response and opens the next substream is cut off.
    for _ in 0..MAX_INBOUND_PER_PEER {
        open_inbound(&mut identify, peer);
        let peer = identify.pending_inbound.next().await.unwrap();
        identify.on_inbound_finished(peer);
    }
    open_inbound(&mut identify, peer);
    assert!(identify.pending_inbound.is_empty());

    let later = Instant::now() + INBOUND_WINDOW;
    for _ in 0..MAX_INBOUND_PER_PEER {
        assert!(identify.accept_inbound(peer, later));
        identify.on_inbound_finished(peer);
    }
    assert!(!identify.accept_inbound(peer, later));

    // A reconnecting peer is answered again.
    identify.on_connection_closed(peer);
    assert!(identify.inbound_per_peer.is_empty());

    identify.peers.insert(peer, endpoint);
    for _ in 0..MAX_INBOUND_PER_PEER {
        open_inbound(&mut identify, peer);
    }
    assert_eq!(identify.pending_inbound.len(), MAX_INBOUND_PER_PEER);
}

#[tokio::test]
async fn replacement_connection_is_answered() {
    let mut identify = inbound_identify();
    let peer = PeerId::random();
    let endpoint = Endpoint::listener(
        "/ip4/1.1.1.1/tcp/1".parse().unwrap(),
        crate::types::ConnectionId::from(0usize),
    );
    identify.peers.insert(peer, endpoint);

    // Connections A and B identify, A closes and B is promoted without a `ConnectionClosed`,
    // then connection C identifies.
    for _ in 0..3 {
        open_inbound(&mut identify, peer);
        assert_eq!(identify.pending_inbound.len(), 1);
        let peer = identify.pending_inbound.next().await.unwrap();
        identify.on_inbound_finished(peer);
    }
}
