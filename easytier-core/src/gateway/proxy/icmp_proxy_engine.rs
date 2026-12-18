use std::{
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};

use dashmap::DashMap;
use quanta::Instant;
use smoltcp::wire::{IPV4_HEADER_LEN, Icmpv4Message, Icmpv4Packet, Ipv4Packet};

use crate::packet::{PacketType, ZCPacket};

use super::{
    cidr_table::ProxyCidrTable,
    ip_reassembler::{ComposeIpv4PacketArgs, IpProtocol, IpReassembler, compose_ipv4_packet},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IcmpProxyContext {
    pub virtual_ipv4: Option<Ipv4Addr>,
    pub enable_exit_node: bool,
    pub no_tun: bool,
}

#[derive(Debug)]
pub enum IcmpProxyAction {
    Pass,
    SendToSocket {
        destination: Ipv4Addr,
        packet: Vec<u8>,
    },
    SendToPeer(Vec<ZCPacket>),
}

/// Lookup key on the wire side: the **rewritten** echo identifier we sent to
/// the Internet (B3 scheme A). Original peer idents may collide across peers;
/// outbound idents are unique while the NAT entry lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct IcmpNatKey {
    outbound_ident: u16,
}

#[derive(Debug)]
struct IcmpNatEntry {
    original_ident: u16,
    sequence: u16,
    real_destination: Ipv4Addr,
    source_peer_id: u32,
    local_peer_id: u32,
    source_ip: Ipv4Addr,
    mapped_destination: Ipv4Addr,
    started_at: Instant,
}

const ICMP_ECHO_HEADER_LEN: usize = 8;

#[derive(Debug)]
pub struct IcmpProxyEngine {
    cidr_table: Arc<ProxyCidrTable>,
    nat_table: DashMap<IcmpNatKey, IcmpNatEntry>,
    reassembler: IpReassembler,
    /// Monotonic allocator for outbound echo identifiers (wraps freely).
    next_outbound_ident: AtomicU16,
}

impl IcmpProxyEngine {
    pub fn new(cidr_table: Arc<ProxyCidrTable>, fragment_timeout: Duration) -> Self {
        Self {
            cidr_table,
            nat_table: DashMap::new(),
            reassembler: IpReassembler::new(fragment_timeout),
            // Start away from 0: some stacks treat ident 0 as "unset".
            next_outbound_ident: AtomicU16::new(1),
        }
    }

    /// Reserve a free outbound ident and insert `entry`. Returns the ident, or
    /// `None` if the table is saturated (every u16 currently in use).
    fn insert_with_outbound_ident(&self, entry: IcmpNatEntry) -> Option<u16> {
        for _ in 0..=u16::MAX {
            let outbound_ident = self.next_outbound_ident.fetch_add(1, Ordering::Relaxed);
            let key = IcmpNatKey { outbound_ident };
            if let dashmap::mapref::entry::Entry::Vacant(vacant) = self.nat_table.entry(key) {
                vacant.insert(entry);
                return Some(outbound_ident);
            }
        }
        None
    }

    pub fn handle_peer_packet(
        &self,
        packet: &ZCPacket,
        context: IcmpProxyContext,
    ) -> IcmpProxyAction {
        if self.cidr_table.is_empty() && !context.enable_exit_node && !context.no_tun {
            return IcmpProxyAction::Pass;
        }
        let Some(virtual_ipv4) = context.virtual_ipv4 else {
            return IcmpProxyAction::Pass;
        };
        let Some(header) = packet.peer_manager_header() else {
            return IcmpProxyAction::Pass;
        };
        if header.packet_type != PacketType::Data as u8 || header.is_no_proxy() {
            return IcmpProxyAction::Pass;
        }
        let Ok(ipv4) = Ipv4Packet::new_checked(packet.payload()) else {
            return IcmpProxyAction::Pass;
        };
        if ipv4.version() != 4
            || usize::from(ipv4.header_len()) < IPV4_HEADER_LEN
            || ipv4.next_header() != IpProtocol::Icmp
        {
            return IcmpProxyAction::Pass;
        }

        let mapped_destination = ipv4.dst_addr();
        let real_destination = self.cidr_table.lookup_v4(mapped_destination);
        let is_local_no_tun = context.no_tun && mapped_destination == virtual_ipv4;
        // Subnet-proxy hits (cidr lookup) do not need enable_exit_node; exit-flagged
        // internet traffic does. Aligns with traffic-steering.md / B4.
        if real_destination.is_none() {
            if is_local_no_tun {
                // fall through to local_reply below
            } else if !header.is_exit_node() || !context.enable_exit_node {
                return IcmpProxyAction::Pass;
            }
        }

        let reassembled;
        let request_bytes = if IpReassembler::is_packet_fragmented(&ipv4) {
            reassembled = self.reassembler.add_fragment(&ipv4);
            let Some(reassembled) = reassembled.as_ref() else {
                return IcmpProxyAction::Pass;
            };
            reassembled.as_slice()
        } else {
            ipv4.payload()
        };
        if request_bytes.len() < ICMP_ECHO_HEADER_LEN {
            return IcmpProxyAction::Pass;
        }
        let request = Icmpv4Packet::new_unchecked(request_bytes);
        if request.msg_type() != Icmpv4Message::EchoRequest {
            return IcmpProxyAction::Pass;
        }

        if is_local_no_tun {
            return self.local_reply(
                mapped_destination,
                ipv4.src_addr(),
                header.to_peer_id.get(),
                header.from_peer_id.get(),
                &request,
            );
        }

        let real_destination = real_destination.unwrap_or(mapped_destination);
        let original_ident = request.echo_ident();
        let sequence = request.echo_seq_no();
        let source_peer_id = header.from_peer_id.get();
        let local_peer_id = header.to_peer_id.get();
        let source_ip = ipv4.src_addr();

        // B3 scheme A: rewrite echo ident to a node-local unique value so two
        // peers sharing (dest, original_ident, seq) demux on the reply path.
        let mut icmp_buf = request.as_ref().to_vec();
        let Some(outbound_ident) = self.insert_with_outbound_ident(IcmpNatEntry {
            original_ident,
            sequence,
            real_destination,
            source_peer_id,
            local_peer_id,
            source_ip,
            mapped_destination,
            started_at: Instant::now(),
        }) else {
            tracing::warn!(
                %real_destination,
                original_ident,
                sequence,
                source_peer_id,
                "icmp nat table full; dropping echo request"
            );
            return IcmpProxyAction::Pass;
        };
        {
            let mut icmp = Icmpv4Packet::new_unchecked(&mut icmp_buf);
            icmp.set_echo_ident(outbound_ident);
            icmp.fill_checksum();
        }

        IcmpProxyAction::SendToSocket {
            destination: real_destination,
            packet: icmp_buf,
        }
    }

    pub fn handle_socket_response(&self, peer_ip: Ipv4Addr, packet: &mut [u8]) -> Vec<ZCPacket> {
        let (header_len, ip_id, outbound_ident, reply_seq) = {
            let Ok(ipv4) = Ipv4Packet::new_checked(&*packet) else {
                return Vec::new();
            };
            let header_len = usize::from(ipv4.header_len());
            if header_len < IPV4_HEADER_LEN || ipv4.payload().len() < ICMP_ECHO_HEADER_LEN {
                return Vec::new();
            }
            let reply = Icmpv4Packet::new_unchecked(ipv4.payload());
            if reply.msg_type() != Icmpv4Message::EchoReply {
                return Vec::new();
            }
            (
                header_len,
                ipv4.ident(),
                reply.echo_ident(),
                reply.echo_seq_no(),
            )
        };
        let key = IcmpNatKey { outbound_ident };
        let Some((_, entry)) = self.nat_table.remove(&key) else {
            return Vec::new();
        };
        // Sequence / destination guard against a forged reply that only guesses
        // a live outbound ident; put the entry back so the real reply can win.
        if entry.sequence != reply_seq || entry.real_destination != peer_ip {
            self.nat_table.insert(key, entry);
            return Vec::new();
        }

        // Restore the peer-visible identifier before composing fragments.
        {
            let mut icmp = Icmpv4Packet::new_unchecked(&mut packet[header_len..]);
            icmp.set_echo_ident(entry.original_ident);
            icmp.fill_checksum();
        }

        let Some(payload_len) = packet.len().checked_sub(header_len) else {
            return Vec::new();
        };
        let mut responses = Vec::new();
        let _ = compose_ipv4_packet(
            ComposeIpv4PacketArgs {
                buf: packet,
                src_v4: &entry.mapped_destination,
                dst_v4: &entry.source_ip,
                next_protocol: IpProtocol::Icmp,
                payload_len,
                payload_mtu: 1200,
                ip_id,
            },
            |buf| {
                let mut packet = ZCPacket::new_with_payload(buf);
                packet.fill_peer_manager_hdr(
                    entry.local_peer_id,
                    entry.source_peer_id,
                    PacketType::Data as u8,
                );
                packet
                    .mut_peer_manager_header()
                    .expect("peer manager header")
                    .set_no_proxy(true);
                responses.push(packet);
                Ok(())
            },
        );
        responses
    }

    pub fn remove_expired_entries(&self, max_age: Duration) {
        self.nat_table
            .retain(|_, entry| entry.started_at.elapsed() < max_age);
        self.nat_table.shrink_to_fit();
    }

    pub fn remove_expired_fragments(&self) {
        self.reassembler.remove_expired_packets();
    }

    fn local_reply(
        &self,
        source: Ipv4Addr,
        destination: Ipv4Addr,
        source_peer_id: u32,
        destination_peer_id: u32,
        request: &Icmpv4Packet<&[u8]>,
    ) -> IcmpProxyAction {
        let mut buffer = vec![0_u8; request.as_ref().len() + 20];
        let mut reply = Icmpv4Packet::new_unchecked(&mut buffer[20..]);
        reply.set_msg_type(Icmpv4Message::EchoReply);
        reply.set_msg_code(0);
        reply.set_echo_ident(request.echo_ident());
        reply.set_echo_seq_no(request.echo_seq_no());
        reply.data_mut().copy_from_slice(request.data());
        reply.fill_checksum();

        let payload_len = buffer.len() - 20;
        let mut responses = Vec::new();
        let _ = compose_ipv4_packet(
            ComposeIpv4PacketArgs {
                buf: &mut buffer,
                src_v4: &source,
                dst_v4: &destination,
                next_protocol: IpProtocol::Icmp,
                payload_len,
                payload_mtu: 1200,
                ip_id: rand::random(),
            },
            |buf| {
                let mut packet = ZCPacket::new_with_payload(buf);
                packet.fill_peer_manager_hdr(
                    source_peer_id,
                    destination_peer_id,
                    PacketType::Data as u8,
                );
                responses.push(packet);
                Ok(())
            },
        );
        IcmpProxyAction::SendToPeer(responses)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::proxy::cidr_table::{ProxyCidrRule, ProxyCidrSnapshot};

    fn echo_request_with_payload(
        source: Ipv4Addr,
        destination: Ipv4Addr,
        payload: &[u8],
    ) -> ZCPacket {
        let mut bytes = vec![0_u8; 20 + 8 + payload.len()];
        {
            let mut request = Icmpv4Packet::new_unchecked(&mut bytes[20..]);
            request.set_msg_type(Icmpv4Message::EchoRequest);
            request.set_echo_ident(7);
            request.set_echo_seq_no(11);
            request.data_mut().copy_from_slice(payload);
            request.fill_checksum();
        }
        {
            let packet_len = bytes.len() as u16;
            let mut ipv4 = Ipv4Packet::new_unchecked(&mut bytes);
            ipv4.set_version(4);
            ipv4.set_header_len(20);
            ipv4.set_total_len(packet_len);
            ipv4.set_hop_limit(64);
            ipv4.set_next_header(IpProtocol::Icmp);
            ipv4.set_src_addr(source);
            ipv4.set_dst_addr(destination);
            ipv4.fill_checksum();
        }
        let mut packet = ZCPacket::new_with_payload(&bytes);
        packet.fill_peer_manager_hdr(101, 202, PacketType::Data as u8);
        packet
    }

    fn echo_request(source: Ipv4Addr, destination: Ipv4Addr) -> ZCPacket {
        echo_request_with_payload(source, destination, b"ping")
    }

    fn engine(rule: Option<ProxyCidrRule>) -> IcmpProxyEngine {
        let table = ProxyCidrTable::from_snapshot(ProxyCidrSnapshot {
            rules: rule.into_iter().collect(),
        });
        IcmpProxyEngine::new(Arc::new(table), Duration::from_secs(10))
    }

    #[test]
    fn inactive_proxy_passes_echo_request() {
        let engine = engine(None);
        let packet = echo_request("10.0.0.2".parse().unwrap(), "192.0.2.2".parse().unwrap());

        assert!(matches!(
            engine.handle_peer_packet(
                &packet,
                IcmpProxyContext {
                    virtual_ipv4: Some("10.0.0.1".parse().unwrap()),
                    ..Default::default()
                }
            ),
            IcmpProxyAction::Pass
        ));
    }

    #[test]
    fn exit_flagged_internet_requires_enable_exit_node() {
        let engine = engine(Some(ProxyCidrRule {
            cidr: "10.20.0.0/24".parse().unwrap(),
            mapped_cidr: None,
        }));
        let mut packet = echo_request("10.0.0.2".parse().unwrap(), "8.8.8.8".parse().unwrap());
        packet
            .mut_peer_manager_header()
            .unwrap()
            .set_exit_node(true);

        assert!(matches!(
            engine.handle_peer_packet(
                &packet,
                IcmpProxyContext {
                    virtual_ipv4: Some("10.0.0.1".parse().unwrap()),
                    enable_exit_node: false,
                    ..Default::default()
                }
            ),
            IcmpProxyAction::Pass
        ));

        assert!(matches!(
            engine.handle_peer_packet(
                &packet,
                IcmpProxyContext {
                    virtual_ipv4: Some("10.0.0.1".parse().unwrap()),
                    enable_exit_node: true,
                    ..Default::default()
                }
            ),
            IcmpProxyAction::SendToSocket { .. }
        ));
    }

    #[test]
    fn icmp_nat_rewrites_ident_so_two_peers_demux_replies() {
        let engine = engine(Some(ProxyCidrRule {
            cidr: "127.0.0.0/24".parse().unwrap(),
            mapped_cidr: Some("10.10.10.0/24".parse().unwrap()),
        }));
        let ctx = IcmpProxyContext {
            virtual_ipv4: Some("10.0.0.1".parse().unwrap()),
            ..Default::default()
        };
        let first = echo_request("10.0.0.2".parse().unwrap(), "10.10.10.42".parse().unwrap());
        let IcmpProxyAction::SendToSocket {
            destination,
            packet: first_req,
        } = engine.handle_peer_packet(&first, ctx)
        else {
            panic!("expected first socket request");
        };
        assert_eq!(destination, "127.0.0.42".parse::<Ipv4Addr>().unwrap());

        let mut second = echo_request("10.0.0.3".parse().unwrap(), "10.10.10.42".parse().unwrap());
        second
            .mut_peer_manager_header()
            .unwrap()
            .from_peer_id
            .set(303);
        let IcmpProxyAction::SendToSocket {
            packet: second_req, ..
        } = engine.handle_peer_packet(&second, ctx)
        else {
            panic!("expected second socket request");
        };

        let first_out = Icmpv4Packet::new_checked(&first_req).unwrap().echo_ident();
        let second_out = Icmpv4Packet::new_checked(&second_req).unwrap().echo_ident();
        assert_ne!(
            first_out, second_out,
            "same original ident+seq must get distinct outbound idents"
        );
        assert_ne!(first_out, 7);
        assert_ne!(second_out, 7);
        assert_eq!(engine.nat_table.len(), 2);

        // Reply for the second peer first — must not steal the first entry.
        let mut response = echo_request(destination, "10.0.0.1".parse().unwrap())
            .payload()
            .to_vec();
        {
            let mut ipv4 = Ipv4Packet::new_unchecked(&mut response);
            let mut reply = Icmpv4Packet::new_unchecked(ipv4.payload_mut());
            reply.set_msg_type(Icmpv4Message::EchoReply);
            reply.set_echo_ident(second_out);
            reply.set_echo_seq_no(11);
            reply.fill_checksum();
            ipv4.set_src_addr(destination);
            ipv4.fill_checksum();
        }
        let replies = engine.handle_socket_response(destination, &mut response);
        let [reply] = replies.as_slice() else {
            panic!("expected one reply for second peer");
        };
        assert_eq!(reply.peer_manager_header().unwrap().to_peer_id.get(), 303);
        let ipv4 = Ipv4Packet::new_checked(reply.payload()).unwrap();
        assert_eq!(ipv4.dst_addr(), "10.0.0.3".parse::<Ipv4Addr>().unwrap());
        assert_eq!(
            Icmpv4Packet::new_checked(ipv4.payload())
                .unwrap()
                .echo_ident(),
            7,
            "peer must see original ident restored"
        );
        assert_eq!(engine.nat_table.len(), 1);
        assert!(engine.nat_table.contains_key(&IcmpNatKey {
            outbound_ident: first_out
        }));
    }

    #[test]
    fn no_tun_local_request_returns_echo_reply_to_origin_peer() {
        let engine = engine(None);
        let packet = echo_request("10.0.0.2".parse().unwrap(), "10.0.0.1".parse().unwrap());

        let IcmpProxyAction::SendToPeer(replies) = engine.handle_peer_packet(
            &packet,
            IcmpProxyContext {
                virtual_ipv4: Some("10.0.0.1".parse().unwrap()),
                no_tun: true,
                ..Default::default()
            },
        ) else {
            panic!("expected local reply");
        };
        let [reply] = replies.as_slice() else {
            panic!("expected one local reply");
        };
        let header = reply.peer_manager_header().unwrap();
        assert_eq!(header.from_peer_id.get(), 202);
        assert_eq!(header.to_peer_id.get(), 101);
        let ipv4 = Ipv4Packet::new_checked(reply.payload()).unwrap();
        assert_eq!(ipv4.src_addr(), "10.0.0.1".parse::<Ipv4Addr>().unwrap());
        assert_eq!(ipv4.dst_addr(), "10.0.0.2".parse::<Ipv4Addr>().unwrap());
        let reply = Icmpv4Packet::new_checked(ipv4.payload()).unwrap();
        assert_eq!(reply.echo_ident(), 7);
        assert_eq!(reply.echo_seq_no(), 11);
        assert_eq!(reply.data(), b"ping");
    }

    #[test]
    fn peer_packet_rejects_ipv4_header_shorter_than_minimum() {
        let engine = engine(None);
        let mut packet = echo_request("10.0.0.2".parse().unwrap(), "8.0.0.1".parse().unwrap());
        Ipv4Packet::new_unchecked(packet.mut_payload()).set_header_len(16);

        assert!(matches!(
            engine.handle_peer_packet(
                &packet,
                IcmpProxyContext {
                    virtual_ipv4: Some("8.0.0.1".parse().unwrap()),
                    no_tun: true,
                    ..Default::default()
                }
            ),
            IcmpProxyAction::Pass
        ));
    }

    #[test]
    fn mapped_request_and_socket_reply_round_trip() {
        let engine = engine(Some(ProxyCidrRule {
            cidr: "127.0.0.0/24".parse().unwrap(),
            mapped_cidr: Some("10.10.10.0/24".parse().unwrap()),
        }));
        let packet = echo_request("10.0.0.2".parse().unwrap(), "10.10.10.42".parse().unwrap());

        let IcmpProxyAction::SendToSocket {
            destination,
            packet: request,
        } = engine.handle_peer_packet(
            &packet,
            IcmpProxyContext {
                virtual_ipv4: Some("10.0.0.1".parse().unwrap()),
                ..Default::default()
            },
        )
        else {
            panic!("expected socket request");
        };
        assert_eq!(destination, "127.0.0.42".parse::<Ipv4Addr>().unwrap());
        let request = Icmpv4Packet::new_checked(&request).unwrap();
        assert_eq!(request.data(), b"ping");
        let outbound_ident = request.echo_ident();
        assert_ne!(outbound_ident, 7, "outbound ident must be rewritten");

        let mut response = echo_request(destination, "10.0.0.1".parse().unwrap())
            .payload()
            .to_vec();
        {
            let mut ipv4 = Ipv4Packet::new_unchecked(&mut response);
            let mut reply = Icmpv4Packet::new_unchecked(ipv4.payload_mut());
            reply.set_msg_type(Icmpv4Message::EchoReply);
            reply.set_echo_ident(outbound_ident);
            reply.set_echo_seq_no(11);
            reply.fill_checksum();
            ipv4.set_src_addr(destination);
            ipv4.fill_checksum();
        }
        let replies = engine.handle_socket_response(destination, &mut response);
        let [reply] = replies.as_slice() else {
            panic!("expected one socket reply");
        };
        let header = reply.peer_manager_header().unwrap();
        assert_eq!(header.from_peer_id.get(), 202);
        assert_eq!(header.to_peer_id.get(), 101);
        assert!(header.is_no_proxy());
        let ipv4 = Ipv4Packet::new_checked(reply.payload()).unwrap();
        assert_eq!(ipv4.src_addr(), "10.10.10.42".parse::<Ipv4Addr>().unwrap());
        assert_eq!(ipv4.dst_addr(), "10.0.0.2".parse::<Ipv4Addr>().unwrap());
        assert_eq!(
            Icmpv4Packet::new_checked(ipv4.payload())
                .unwrap()
                .echo_ident(),
            7
        );
    }

    #[test]
    fn socket_response_rejects_ipv4_header_shorter_than_minimum() {
        let engine = engine(Some(ProxyCidrRule {
            cidr: "127.0.0.0/24".parse().unwrap(),
            mapped_cidr: Some("10.10.10.0/24".parse().unwrap()),
        }));
        let destination = "127.0.0.42".parse().unwrap();
        let request = echo_request("10.0.0.2".parse().unwrap(), "10.10.10.42".parse().unwrap());
        let IcmpProxyAction::SendToSocket {
            packet: outbound, ..
        } = engine.handle_peer_packet(
            &request,
            IcmpProxyContext {
                virtual_ipv4: Some("10.0.0.1".parse().unwrap()),
                ..Default::default()
            },
        )
        else {
            panic!("expected socket request");
        };
        let outbound_ident = Icmpv4Packet::new_checked(&outbound).unwrap().echo_ident();
        let key = IcmpNatKey { outbound_ident };

        let mut response = echo_request(destination, "10.0.0.1".parse().unwrap())
            .payload()
            .to_vec();
        {
            let mut ipv4 = Ipv4Packet::new_unchecked(&mut response);
            ipv4.set_header_len(16);
            let mut reply = Icmpv4Packet::new_unchecked(ipv4.payload_mut());
            reply.set_msg_type(Icmpv4Message::EchoReply);
            reply.set_msg_code(0);
            reply.set_echo_ident(outbound_ident);
            reply.set_echo_seq_no(11);
        }

        assert!(
            engine
                .handle_socket_response(destination, &mut response)
                .is_empty()
        );
        assert!(engine.nat_table.contains_key(&key));
    }

    #[test]
    fn large_local_reply_preserves_all_ipv4_fragments() {
        let engine = engine(None);
        let packet = echo_request_with_payload(
            "10.0.0.2".parse().unwrap(),
            "10.0.0.1".parse().unwrap(),
            &[0; 2400],
        );

        let IcmpProxyAction::SendToPeer(replies) = engine.handle_peer_packet(
            &packet,
            IcmpProxyContext {
                virtual_ipv4: Some("10.0.0.1".parse().unwrap()),
                no_tun: true,
                ..Default::default()
            },
        ) else {
            panic!("expected local replies");
        };

        assert_eq!(replies.len(), 3);
        assert!(replies.iter().all(|packet| {
            let header = packet.peer_manager_header().unwrap();
            header.from_peer_id.get() == 202 && header.to_peer_id.get() == 101
        }));
    }

    #[test]
    fn large_socket_reply_preserves_all_ipv4_fragments() {
        let engine = engine(Some(ProxyCidrRule {
            cidr: "127.0.0.0/24".parse().unwrap(),
            mapped_cidr: Some("10.10.10.0/24".parse().unwrap()),
        }));
        let destination = "127.0.0.42".parse().unwrap();
        let packet = echo_request_with_payload(
            "10.0.0.2".parse().unwrap(),
            "10.10.10.42".parse().unwrap(),
            &[0; 2400],
        );
        let IcmpProxyAction::SendToSocket {
            packet: outbound, ..
        } = engine.handle_peer_packet(
            &packet,
            IcmpProxyContext {
                virtual_ipv4: Some("10.0.0.1".parse().unwrap()),
                ..Default::default()
            },
        )
        else {
            panic!("expected socket request");
        };
        let outbound_ident = Icmpv4Packet::new_checked(&outbound).unwrap().echo_ident();
        assert!(
            engine
                .nat_table
                .contains_key(&IcmpNatKey { outbound_ident })
        );

        let mut response =
            echo_request_with_payload(destination, "10.0.0.1".parse().unwrap(), &[0; 2400])
                .payload()
                .to_vec();
        {
            let mut ipv4 = Ipv4Packet::new_unchecked(&mut response);
            let mut reply = Icmpv4Packet::new_unchecked(ipv4.payload_mut());
            reply.set_msg_type(Icmpv4Message::EchoReply);
            reply.set_echo_ident(outbound_ident);
            reply.set_echo_seq_no(11);
            reply.fill_checksum();
            ipv4.set_src_addr(destination);
            // Raw sockets may return a buffer with bytes beyond the IPv4 total
            // length. The native implementation composes from the received
            // buffer length, so keep that case covered without changing the
            // existing in-place composer in this refactor.
            ipv4.set_total_len(1220);
            ipv4.fill_checksum();
        }
        let ipv4 = Ipv4Packet::new_checked(&response).unwrap();
        let echo_reply = Icmpv4Packet::new_checked(ipv4.payload()).unwrap();
        assert_eq!(echo_reply.msg_type(), Icmpv4Message::EchoReply);
        assert_eq!(echo_reply.echo_ident(), outbound_ident);
        assert_eq!(echo_reply.echo_seq_no(), 11);

        let replies = engine.handle_socket_response(destination, &mut response);
        assert_eq!(replies.len(), 3);
        assert!(replies.iter().all(|packet| {
            let header = packet.peer_manager_header().unwrap();
            header.from_peer_id.get() == 202
                && header.to_peer_id.get() == 101
                && header.is_no_proxy()
        }));
        let restored = Ipv4Packet::new_checked(replies[0].payload()).unwrap();
        assert_eq!(
            Icmpv4Packet::new_checked(restored.payload())
                .unwrap()
                .echo_ident(),
            7
        );
    }
}
