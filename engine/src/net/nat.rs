//! User-mode NAT, as VirtualBox's NAT and QEMU's user networking: the guest sits alone on
//! 10.0.2.0/24 behind a gateway (10.0.2.2) that is this program. DHCP and DNS are answered
//! here; TCP and UDP to the outside go through the host's own sockets, so the guest reaches
//! whatever the host reaches, needing no driver or privilege on the host. 10.0.2.2 is the
//! host itself (127.0.0.1).
//!
//! Port forwarding rules, as VirtualBox's, open a host port and pass what arrives there to
//! a port of the guest: TCP connections are opened towards the guest, UDP datagrams relayed.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{
    Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, ToSocketAddrs, UdpSocket,
};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::packet::{self, Mac, be16, be32, ip};

pub const GUEST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
pub const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
pub const DNS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);
pub const GATEWAY_MAC: Mac = [0x52, 0x55, 0x0A, 0x00, 0x02, 0x02];

const MSS: usize = 1460;
const WINDOW: u16 = 65535;
/// Most bytes in flight to the guest: what the network card's queue and receive ring hold
/// without dropping, well past the 64 KB a window without scaling allows.
const MAX_IN_FLIGHT: usize = 128 * MSS;
const POLL: Duration = Duration::from_millis(2);
const RETRANSMIT: Duration = Duration::from_millis(300);
const UDP_IDLE: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Tcp,
    Udp,
}

/// A host port whose traffic goes to a guest port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortForward {
    pub protocol: Protocol,
    /// The host address listened on: 127.0.0.1 for this host only, 0.0.0.0 for every network.
    pub host: SocketAddrV4,
    pub guest_port: u16,
}

/// Starts the NAT on its thread, with the guest's MAC address and its port forwarding
/// rules. Frames from the guest go into the returned sender; frames for the guest come out
/// through `deliver`. A rule whose host port is taken is reported on stderr and skipped.
pub fn spawn(guest_mac: Mac, forwards: &[PortForward], deliver: impl Fn(Vec<u8>) + Send + 'static) -> Sender<Vec<u8>> {
    let (to_nat, from_guest) = mpsc::channel::<Vec<u8>>();
    let mut nat = Nat::new(Box::new(deliver));
    nat.guest_mac = guest_mac;
    for forward in forwards {
        if let Err(err) = nat.forward(*forward) {
            eprintln!("virtualmachine: port forwarding from {} not set up: {err}", forward.host);
        }
    }
    std::thread::Builder::new()
        .name("virtualmachine-nat".into())
        .spawn(move || {
            loop {
                match from_guest.recv_timeout(POLL) {
                    Ok(frame) => nat.input(&frame),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                while let Ok(frame) = from_guest.try_recv() {
                    nat.input(&frame);
                }
                nat.poll();
            }
        })
        .expect("the NAT thread starts");
    to_nat
}

/// The host address behind a guest-visible one: the gateway is the host itself.
fn host_address(address: Ipv4Addr) -> Ipv4Addr {
    if address == GATEWAY { Ipv4Addr::LOCALHOST } else { address }
}

fn guest_address(address: Ipv4Addr) -> Ipv4Addr {
    if address.is_loopback() { GATEWAY } else { address }
}

struct UdpFlow {
    socket: UdpSocket,
    guest_port: u16,
    last_used: Instant,
}

enum TcpState {
    Connecting(Receiver<std::io::Result<TcpStream>>),
    Established(TcpStream),
}

/// A forwarded host port, listening.
enum Listener {
    Tcp(TcpListener, u16),
    /// Datagrams from the guest's port go out through this socket, so replies come from the
    /// port the host side sent to.
    Udp(UdpSocket, u16),
}

struct TcpFlow {
    state: TcpState,
    /// The guest's side and the remote side as the guest sees it.
    guest_port: u16,
    remote: (Ipv4Addr, u16),
    /// Next byte expected from the guest.
    receive_next: u32,
    /// Oldest byte not acknowledged by the guest, and the next one to send.
    send_unacked: u32,
    send_next: u32,
    guest_window: u32,
    /// The guest's window scale, when it offered one: windows are then scaled both ways
    /// (ours by 0).
    guest_scale: Option<u8>,
    /// Bytes sent and not yet acknowledged, from `send_unacked`.
    unacked: Vec<u8>,
    /// Bytes from the guest not yet written to the host.
    to_host: Vec<u8>,
    host_done: bool,
    fin_sent: bool,
    guest_done: bool,
    shut: bool,
    last_progress: Instant,
    /// A forwarded connection waiting for the guest's SYN-ACK: when our SYN went out first.
    opening: Option<Instant>,
}

type TcpKey = (u16, Ipv4Addr, u16);

struct Nat {
    deliver: Box<dyn Fn(Vec<u8>) + Send>,
    guest_mac: Mac,
    udp: HashMap<(u16, SocketAddrV4), UdpFlow>,
    tcp: HashMap<TcpKey, TcpFlow>,
    dns_answers: Receiver<(u16, Vec<u8>)>,
    dns_sender: Sender<(u16, Vec<u8>)>,
    listeners: Vec<Listener>,
}

impl Nat {
    fn new(deliver: Box<dyn Fn(Vec<u8>) + Send>) -> Self {
        let (dns_sender, dns_answers) = mpsc::channel();
        Self {
            deliver,
            guest_mac: [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            udp: HashMap::new(),
            tcp: HashMap::new(),
            dns_answers,
            dns_sender,
            listeners: Vec::new(),
        }
    }

    /// Opens the host side of a forwarding rule.
    fn forward(&mut self, forward: PortForward) -> std::io::Result<()> {
        let listener = match forward.protocol {
            Protocol::Tcp => {
                let listener = TcpListener::bind(forward.host)?;
                listener.set_nonblocking(true)?;
                Listener::Tcp(listener, forward.guest_port)
            }
            Protocol::Udp => {
                let socket = UdpSocket::bind(forward.host)?;
                socket.set_nonblocking(true)?;
                Listener::Udp(socket, forward.guest_port)
            }
        };
        self.listeners.push(listener);
        Ok(())
    }

    fn send_ip(&self, packet: Vec<u8>) {
        (self.deliver)(packet::ethernet(self.guest_mac, GATEWAY_MAC, packet::ETHERTYPE_IPV4, &packet));
    }

    fn input(&mut self, frame: &[u8]) {
        if frame.len() < 14 {
            return;
        }
        self.guest_mac.copy_from_slice(&frame[6..12]);
        let payload = &frame[14..];
        match be16(frame, 12) {
            packet::ETHERTYPE_ARP => self.arp(payload),
            packet::ETHERTYPE_IPV4 => self.ipv4(payload),
            _ => {}
        }
    }

    /// Answers "who has 10.0.2.x" for every address but the guest's own.
    fn arp(&self, request: &[u8]) {
        if request.len() < 28 || be16(request, 6) != 1 {
            return;
        }
        let target = ip(request, 24);
        if target == GUEST {
            return;
        }
        let mut reply = request[..28].to_vec();
        reply[7] = 2; // Reply.
        reply[8..14].copy_from_slice(&GATEWAY_MAC);
        reply[14..18].copy_from_slice(&target.octets());
        reply[18..24].copy_from_slice(&request[8..14]);
        reply[24..28].copy_from_slice(&request[14..18]);
        (self.deliver)(packet::ethernet(self.guest_mac, GATEWAY_MAC, packet::ETHERTYPE_ARP, &reply));
    }

    fn ipv4(&mut self, packet: &[u8]) {
        if packet.len() < 20 || packet[0] >> 4 != 4 {
            return;
        }
        let header = usize::from(packet[0] & 0x0F) * 4;
        let total = usize::from(be16(packet, 2)).min(packet.len());
        if total < header {
            return;
        }
        let (source, destination) = (ip(packet, 12), ip(packet, 16));
        let body = &packet[header..total];
        match packet[9] {
            packet::PROTOCOL_ICMP => self.icmp(source, destination, body),
            packet::PROTOCOL_UDP => self.udp(source, destination, body),
            packet::PROTOCOL_TCP => self.tcp(destination, body),
            _ => {}
        }
    }

    /// Pings to the gateway and the DNS server are answered here.
    fn icmp(&self, source: Ipv4Addr, destination: Ipv4Addr, message: &[u8]) {
        if message.len() < 8 || message[0] != 8 || !(destination == GATEWAY || destination == DNS) {
            return;
        }
        let mut reply = message.to_vec();
        reply[0] = 0;
        reply[2..4].fill(0);
        let sum = packet::checksum(&reply, 0);
        reply[2..4].copy_from_slice(&sum.to_be_bytes());
        self.send_ip(packet::ipv4(destination, source, packet::PROTOCOL_ICMP, &reply));
    }

    // --- UDP: DHCP, DNS, and the rest through host sockets ---

    fn udp(&mut self, source: Ipv4Addr, destination: Ipv4Addr, datagram: &[u8]) {
        if datagram.len() < 8 {
            return;
        }
        let (source_port, destination_port) = (be16(datagram, 0), be16(datagram, 2));
        let data = &datagram[8..usize::from(be16(datagram, 4)).clamp(8, datagram.len())];
        match (destination, destination_port) {
            (_, 67) => self.dhcp(data),
            (DNS, 53) => self.dns(source_port, data),
            _ => self.udp_out(source_port, destination, destination_port, data),
        }
        let _ = source;
    }

    fn udp_out(&mut self, guest_port: u16, destination: Ipv4Addr, port: u16, data: &[u8]) {
        let remote = SocketAddrV4::new(host_address(destination), port);
        let forwarded = self.listeners.iter().find_map(|listener| match listener {
            Listener::Udp(socket, forwarded_port) if *forwarded_port == guest_port => Some(socket),
            _ => None,
        });
        if let Some(socket) = forwarded {
            let _ = socket.send_to(data, remote);
            return;
        }
        let flow = match self.udp.entry((guest_port, remote)) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else { return };
                if socket.set_nonblocking(true).is_err() {
                    return;
                }
                entry.insert(UdpFlow {
                    socket,
                    guest_port,
                    last_used: Instant::now(),
                })
            }
        };
        flow.last_used = Instant::now();
        let _ = flow.socket.send_to(data, remote);
    }

    fn dhcp(&self, request: &[u8]) {
        if request.len() < 240 || request[0] != 1 || request[236..240] != [99, 130, 83, 99] {
            return;
        }
        let mut kind = 0;
        let mut at = 240;
        while at + 1 < request.len() && request[at] != 255 {
            if request[at] == 0 {
                at += 1;
                continue;
            }
            let length = usize::from(request[at + 1]);
            if request[at] == 53 && length >= 1 && at + 2 < request.len() {
                kind = request[at + 2];
            }
            at += 2 + length;
        }
        let reply_kind = match kind {
            1 => 2, // Discover: offer.
            3 => 5, // Request: acknowledge.
            _ => return,
        };
        let mut reply = vec![0u8; 240];
        reply[0] = 2; // Reply.
        reply[1] = 1; // Ethernet.
        reply[2] = 6;
        reply[4..8].copy_from_slice(&request[4..8]); // Transaction id.
        reply[16..20].copy_from_slice(&GUEST.octets());
        reply[20..24].copy_from_slice(&GATEWAY.octets());
        reply[28..44].copy_from_slice(&request[28..44]); // Client hardware address.
        reply[236..240].copy_from_slice(&[99, 130, 83, 99]);
        reply.extend([53, 1, reply_kind]);
        reply.extend([54, 4]);
        reply.extend(GATEWAY.octets());
        reply.extend([51, 4]);
        reply.extend(86_400u32.to_be_bytes());
        reply.extend([1, 4, 255, 255, 255, 0]);
        reply.extend([3, 4]);
        reply.extend(GATEWAY.octets());
        reply.extend([6, 4]);
        reply.extend(DNS.octets());
        reply.push(255);
        let datagram = packet::udp((GATEWAY, 67), (Ipv4Addr::BROADCAST, 68), &reply);
        (self.deliver)(packet::ethernet(packet::BROADCAST, GATEWAY_MAC, packet::ETHERTYPE_IPV4, &datagram));
    }

    /// Resolves A queries with the host's resolver, off this thread; other types get an
    /// empty answer, which makes systems fall back to IPv4.
    fn dns(&self, guest_port: u16, query: &[u8]) {
        let Some((name, question_end)) = question(query) else { return };
        let query = query.to_vec();
        let kind = be16(&query, question_end - 4);
        let answers = self.dns_sender.clone();
        std::thread::spawn(move || {
            let addresses: Option<Vec<Ipv4Addr>> = if kind == 1 {
                (name.as_str(), 0).to_socket_addrs().ok().map(|found| {
                    found
                        .filter_map(|address| match address {
                            SocketAddr::V4(v4) => Some(*v4.ip()),
                            SocketAddr::V6(_) => None,
                        })
                        .collect()
                })
            } else {
                Some(Vec::new())
            };
            let _ = answers.send((guest_port, dns_reply(&query, question_end, addresses.as_deref())));
        });
    }

    // --- TCP, proxied to host sockets ---

    fn tcp(&mut self, destination: Ipv4Addr, segment: &[u8]) {
        if segment.len() < 20 {
            return;
        }
        let guest_port = be16(segment, 0);
        let port = be16(segment, 2);
        let sequence = be32(segment, 4);
        let acknowledgment = be32(segment, 8);
        let offset = usize::from(segment[12] >> 4) * 4;
        let flags = segment[13];
        let window = u32::from(be16(segment, 14));
        let payload = segment.get(offset..).unwrap_or(&[]);
        let key = (guest_port, destination, port);
        if flags & packet::TCP_RST != 0 {
            self.tcp.remove(&key);
            return;
        }
        if !self.tcp.contains_key(&key) {
            if flags & packet::TCP_SYN != 0 && flags & packet::TCP_ACK == 0 {
                let scale = packet::window_scale(segment.get(20..offset).unwrap_or(&[]));
                self.tcp_open(key, sequence, window as u16, scale);
            } else if flags & packet::TCP_ACK != 0 {
                // A segment of a connection this NAT does not know: reset it.
                let reset = packet::tcp((destination, port), (GUEST, guest_port), acknowledgment, 0, packet::TCP_RST, 0, None, &[]);
                self.send_ip(reset);
            }
            return;
        }
        let mut reply_ack = false;
        let mut reset = false;
        if let Some(flow) = self.tcp.get_mut(&key) {
            if flow.opening.is_some() {
                // A forwarded connection: the guest accepts it with its SYN-ACK.
                if flags & (packet::TCP_SYN | packet::TCP_ACK) == packet::TCP_SYN | packet::TCP_ACK
                    && acknowledgment == flow.send_next
                {
                    flow.opening = None;
                    flow.receive_next = sequence.wrapping_add(1);
                    flow.guest_scale = packet::window_scale(segment.get(20..offset).unwrap_or(&[]));
                    flow.guest_window = window;
                    flow.send_unacked = acknowledgment;
                    flow.last_progress = Instant::now();
                    self.tcp_ack(&key);
                }
                return;
            }
            if flags & packet::TCP_SYN != 0 {
                // The guest repeats its SYN: our SYN-ACK went missing or is still coming.
                if let TcpState::Established(_) = flow.state {
                    let syn_ack = packet::tcp(
                        flow.remote,
                        (GUEST, flow.guest_port),
                        flow.send_unacked.wrapping_sub(1),
                        flow.receive_next,
                        packet::TCP_SYN | packet::TCP_ACK,
                        WINDOW,
                        Some((MSS as u16, flow.guest_scale.map(|_| 0))),
                        &[],
                    );
                    (self.deliver)(packet::ethernet(self.guest_mac, GATEWAY_MAC, packet::ETHERTYPE_IPV4, &syn_ack));
                }
                return;
            }
            flow.guest_window = window << flow.guest_scale.unwrap_or(0);
            if flags & packet::TCP_ACK != 0 {
                let acked = acknowledgment.wrapping_sub(flow.send_unacked);
                let in_flight = flow.send_next.wrapping_sub(flow.send_unacked);
                if acked > 0 && acked <= in_flight {
                    let data = (acked as usize).min(flow.unacked.len());
                    flow.unacked.drain(..data);
                    flow.send_unacked = acknowledgment;
                    flow.last_progress = Instant::now();
                }
            }
            if !payload.is_empty() {
                if sequence == flow.receive_next {
                    flow.to_host.extend_from_slice(payload);
                    flow.receive_next = flow.receive_next.wrapping_add(payload.len() as u32);
                }
                reply_ack = true;
            }
            if flags & packet::TCP_FIN != 0 && sequence.wrapping_add(payload.len() as u32) == flow.receive_next && !flow.guest_done {
                flow.receive_next = flow.receive_next.wrapping_add(1);
                flow.guest_done = true;
                reply_ack = true;
            }
            if matches!(flow.state, TcpState::Connecting(_)) && !payload.is_empty() {
                reset = true;
            }
        }
        if reset {
            self.tcp.remove(&key);
            return;
        }
        if reply_ack {
            self.tcp_ack(&key);
        }
    }

    fn tcp_open(&mut self, key: TcpKey, sequence: u32, window: u16, scale: Option<u8>) {
        let (guest_port, destination, port) = key;
        let (sender, receiver) = mpsc::channel();
        let target = SocketAddr::V4(SocketAddrV4::new(host_address(destination), port));
        std::thread::spawn(move || {
            let _ = sender.send(TcpStream::connect_timeout(&target, CONNECT_TIMEOUT));
        });
        // Our initial sequence number: any value works; time makes reuse unlikely.
        let start = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.subsec_nanos());
        self.tcp.insert(
            key,
            TcpFlow {
                state: TcpState::Connecting(receiver),
                guest_port,
                remote: (destination, port),
                receive_next: sequence.wrapping_add(1),
                send_unacked: start.wrapping_add(1),
                send_next: start.wrapping_add(1),
                guest_window: u32::from(window),
                guest_scale: scale,
                unacked: Vec::new(),
                to_host: Vec::new(),
                host_done: false,
                fin_sent: false,
                guest_done: false,
                shut: false,
                last_progress: Instant::now(),
                opening: None,
            },
        );
    }

    /// A connection to a forwarded host port: the NAT opens one to the guest, from the
    /// client's address as the guest sees it.
    fn tcp_accept(&mut self, stream: TcpStream, client: SocketAddrV4, guest_port: u16) {
        if stream.set_nonblocking(true).is_err() {
            return;
        }
        let _ = stream.set_nodelay(true);
        let remote = (guest_address(*client.ip()), client.port());
        let start = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.subsec_nanos());
        let flow = TcpFlow {
            state: TcpState::Established(stream),
            guest_port,
            remote,
            receive_next: 0,
            send_unacked: start,
            send_next: start.wrapping_add(1),
            guest_window: 0,
            guest_scale: None,
            unacked: Vec::new(),
            to_host: Vec::new(),
            host_done: false,
            fin_sent: false,
            guest_done: false,
            shut: false,
            last_progress: Instant::now(),
            opening: Some(Instant::now()),
        };
        self.send_ip(Self::syn(&flow));
        self.tcp.insert((guest_port, remote.0, remote.1), flow);
    }

    /// The SYN opening a forwarded connection; it offers window scaling (ours is 0).
    fn syn(flow: &TcpFlow) -> Vec<u8> {
        packet::tcp(
            flow.remote,
            (GUEST, flow.guest_port),
            flow.send_unacked,
            0,
            packet::TCP_SYN,
            WINDOW,
            Some((MSS as u16, Some(0))),
            &[],
        )
    }

    fn tcp_ack(&self, key: &TcpKey) {
        let Some(flow) = self.tcp.get(key) else { return };
        let ack = packet::tcp(
            flow.remote,
            (GUEST, flow.guest_port),
            flow.send_next,
            flow.receive_next,
            packet::TCP_ACK,
            WINDOW,
            None,
            &[],
        );
        self.send_ip(ack);
    }

    // --- Polling host sockets ---

    fn poll(&mut self) {
        while let Ok((guest_port, reply)) = self.dns_answers.try_recv() {
            let datagram = packet::udp((DNS, 53), (GUEST, guest_port), &reply);
            self.send_ip(datagram);
        }
        self.poll_listeners();
        self.poll_udp();
        self.poll_tcp();
    }

    /// New connections and datagrams on forwarded host ports.
    fn poll_listeners(&mut self) {
        let mut accepted = Vec::new();
        let mut datagrams = Vec::new();
        let mut buffer = [0u8; 65536];
        for listener in &self.listeners {
            match listener {
                Listener::Tcp(listener, guest_port) => {
                    while let Ok((stream, SocketAddr::V4(client))) = listener.accept() {
                        accepted.push((stream, client, *guest_port));
                    }
                }
                Listener::Udp(socket, guest_port) => {
                    while let Ok((length, from)) = socket.recv_from(&mut buffer) {
                        if let SocketAddr::V4(from) = from {
                            let source = (guest_address(*from.ip()), from.port());
                            datagrams.push(packet::udp(source, (GUEST, *guest_port), &buffer[..length]));
                        }
                    }
                }
            }
        }
        for (stream, client, guest_port) in accepted {
            self.tcp_accept(stream, client, guest_port);
        }
        for datagram in datagrams {
            self.send_ip(datagram);
        }
    }

    fn poll_udp(&mut self) {
        let mut buffer = [0u8; 65536];
        let mut replies = Vec::new();
        self.udp.retain(|_, flow| {
            while let Ok((length, from)) = flow.socket.recv_from(&mut buffer) {
                if let SocketAddr::V4(from) = from {
                    let source = (guest_address(*from.ip()), from.port());
                    replies.push(packet::udp(source, (GUEST, flow.guest_port), &buffer[..length]));
                }
                flow.last_used = Instant::now();
            }
            flow.last_used.elapsed() < UDP_IDLE
        });
        for reply in replies {
            self.send_ip(reply);
        }
    }

    fn poll_tcp(&mut self) {
        let mut out = Vec::new();
        let mut buffer = vec![0u8; 65536];
        self.tcp.retain(|_, flow| {
            // A connection completing: SYN-ACK, or a reset when it failed.
            if let TcpState::Connecting(receiver) = &flow.state {
                match receiver.try_recv() {
                    Ok(Ok(stream)) => {
                        let _ = stream.set_nonblocking(true);
                        let _ = stream.set_nodelay(true);
                        out.push(packet::tcp(
                            flow.remote,
                            (GUEST, flow.guest_port),
                            flow.send_unacked.wrapping_sub(1),
                            flow.receive_next,
                            packet::TCP_SYN | packet::TCP_ACK,
                            WINDOW,
                            Some((MSS as u16, flow.guest_scale.map(|_| 0))),
                            &[],
                        ));
                        flow.state = TcpState::Established(stream);
                    }
                    Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => {
                        out.push(packet::tcp(
                            flow.remote,
                            (GUEST, flow.guest_port),
                            0,
                            flow.receive_next,
                            packet::TCP_RST | packet::TCP_ACK,
                            0,
                            None,
                            &[],
                        ));
                        return false;
                    }
                    Err(mpsc::TryRecvError::Empty) => return true,
                }
            }
            // A forwarded connection the guest has not accepted yet: SYN again, or give up
            // (closing the host side) when nothing listens in the guest.
            if let Some(since) = flow.opening {
                if since.elapsed() > CONNECT_TIMEOUT {
                    return false;
                }
                if flow.last_progress.elapsed() > RETRANSMIT {
                    out.push(Self::syn(flow));
                    flow.last_progress = Instant::now();
                }
                return true;
            }
            let TcpState::Established(stream) = &mut flow.state else { return true };
            // Guest to host.
            while !flow.to_host.is_empty() {
                match stream.write(&flow.to_host) {
                    Ok(0) => break,
                    Ok(written) => {
                        flow.to_host.drain(..written);
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => {
                        flow.host_done = true;
                        flow.to_host.clear();
                    }
                }
            }
            if flow.guest_done && flow.to_host.is_empty() && !flow.shut {
                let _ = stream.shutdown(Shutdown::Write);
                flow.shut = true;
            }
            // Host to guest, within the guest's window.
            let window = (flow.guest_window as usize).min(MAX_IN_FLIGHT);
            while !flow.host_done {
                let in_flight = flow.send_next.wrapping_sub(flow.send_unacked) as usize;
                let room = window.saturating_sub(in_flight).min(buffer.len());
                if room == 0 {
                    break;
                }
                match stream.read(&mut buffer[..room]) {
                    Ok(0) => flow.host_done = true,
                    Ok(length) => {
                        for chunk in buffer[..length].chunks(MSS) {
                            out.push(packet::tcp(
                                flow.remote,
                                (GUEST, flow.guest_port),
                                flow.send_next,
                                flow.receive_next,
                                packet::TCP_ACK | packet::TCP_PSH,
                                WINDOW,
                                None,
                                chunk,
                            ));
                            flow.send_next = flow.send_next.wrapping_add(chunk.len() as u32);
                        }
                        if flow.unacked.is_empty() {
                            flow.last_progress = Instant::now();
                        }
                        flow.unacked.extend_from_slice(&buffer[..length]);
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => flow.host_done = true,
                }
            }
            // The host closed: FIN once everything before it went out.
            if flow.host_done && !flow.fin_sent {
                out.push(packet::tcp(
                    flow.remote,
                    (GUEST, flow.guest_port),
                    flow.send_next,
                    flow.receive_next,
                    packet::TCP_FIN | packet::TCP_ACK,
                    WINDOW,
                    None,
                    &[],
                ));
                flow.send_next = flow.send_next.wrapping_add(1);
                flow.fin_sent = true;
            }
            // Lost on the way in (a full receive ring): send again from the oldest byte.
            if !flow.unacked.is_empty() && flow.last_progress.elapsed() > RETRANSMIT {
                let window = (flow.guest_window as usize).clamp(MSS, MAX_IN_FLIGHT);
                let mut sequence = flow.send_unacked;
                for chunk in flow.unacked[..flow.unacked.len().min(window)].chunks(MSS) {
                    out.push(packet::tcp(
                        flow.remote,
                        (GUEST, flow.guest_port),
                        sequence,
                        flow.receive_next,
                        packet::TCP_ACK | packet::TCP_PSH,
                        WINDOW,
                        None,
                        chunk,
                    ));
                    sequence = sequence.wrapping_add(chunk.len() as u32);
                }
                flow.last_progress = Instant::now();
            }
            // Done when both sides closed and the guest has everything.
            let fin_acked = flow.fin_sent && flow.send_unacked == flow.send_next;
            !(fin_acked && flow.guest_done)
        });
        for segment in out {
            self.send_ip(segment);
        }
    }
}

/// The queried name and where the question ends.
fn question(query: &[u8]) -> Option<(String, usize)> {
    if query.len() < 17 || be16(query, 4) == 0 {
        return None;
    }
    let mut labels = Vec::new();
    let mut at = 12;
    loop {
        let length = usize::from(*query.get(at)?);
        if length == 0 {
            at += 1;
            break;
        }
        if length & 0xC0 != 0 {
            return None;
        }
        labels.push(String::from_utf8_lossy(query.get(at + 1..at + 1 + length)?).into_owned());
        at += 1 + length;
    }
    let end = at + 4;
    (end <= query.len()).then(|| (labels.join("."), end))
}

/// A response to `query` with A records, or "no such name" when `addresses` is none.
fn dns_reply(query: &[u8], question_end: usize, addresses: Option<&[Ipv4Addr]>) -> Vec<u8> {
    let mut reply = query[..question_end].to_vec();
    let found = addresses.unwrap_or(&[]);
    let code: u16 = if addresses.is_some() { 0 } else { 3 };
    reply[2..4].copy_from_slice(&(0x8180 | code).to_be_bytes()); // Response, recursion.
    reply[4..6].copy_from_slice(&1u16.to_be_bytes());
    reply[6..8].copy_from_slice(&(found.len() as u16).to_be_bytes());
    reply[8..12].fill(0);
    for address in found {
        reply.extend([0xC0, 0x0C, 0, 1, 0, 1]); // The question's name, A, IN.
        reply.extend(60u32.to_be_bytes());
        reply.extend([0, 4]);
        reply.extend(address.octets());
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    fn nat() -> (Nat, Arc<Mutex<VecDeque<Vec<u8>>>>) {
        let frames = Arc::new(Mutex::new(VecDeque::new()));
        let sink = frames.clone();
        (Nat::new(Box::new(move |frame| sink.lock().unwrap().push_back(frame))), frames)
    }

    fn from_guest(nat: &mut Nat, ip_packet: Vec<u8>) {
        let frame = packet::ethernet(GATEWAY_MAC, [0x52, 0x54, 0, 0x12, 0x34, 0x56], packet::ETHERTYPE_IPV4, &ip_packet);
        nat.input(&frame);
    }

    #[test]
    fn dhcp_offers_the_guest_address() {
        let (mut nat, frames) = nat();
        let mut discover = vec![0u8; 240];
        discover[0] = 1;
        discover[4..8].copy_from_slice(&[1, 2, 3, 4]);
        discover[236..240].copy_from_slice(&[99, 130, 83, 99]);
        discover.extend([53, 1, 1, 255]);
        from_guest(&mut nat, packet::udp((Ipv4Addr::UNSPECIFIED, 68), (Ipv4Addr::BROADCAST, 67), &discover));
        let reply = frames.lock().unwrap().pop_front().unwrap();
        let bootp = &reply[14 + 20 + 8..];
        assert_eq!(bootp[0], 2);
        assert_eq!(&bootp[4..8], &[1, 2, 3, 4]);
        assert_eq!(ip(bootp, 16), GUEST);
        assert_eq!(&bootp[240..243], &[53, 1, 2]);
    }

    #[test]
    fn arp_answers_for_the_gateway() {
        let (mut nat, frames) = nat();
        let mut request = vec![0, 1, 8, 0, 6, 4, 0, 1];
        request.extend([0x52, 0x54, 0, 0x12, 0x34, 0x56]);
        request.extend(GUEST.octets());
        request.extend([0; 6]);
        request.extend(GATEWAY.octets());
        nat.input(&packet::ethernet(packet::BROADCAST, [0x52, 0x54, 0, 0x12, 0x34, 0x56], packet::ETHERTYPE_ARP, &request));
        let reply = frames.lock().unwrap().pop_front().unwrap();
        assert_eq!(&reply[14 + 8..14 + 14], &GATEWAY_MAC);
    }

    #[test]
    fn dns_reply_layout() {
        let mut query = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        query.extend([7]);
        query.extend(b"example");
        query.extend([3]);
        query.extend(b"com");
        query.extend([0, 0, 1, 0, 1]);
        let (name, end) = question(&query).unwrap();
        assert_eq!(name, "example.com");
        let reply = dns_reply(&query, end, Some(&[Ipv4Addr::new(93, 184, 215, 14)]));
        assert_eq!(be16(&reply, 6), 1);
        assert_eq!(&reply[reply.len() - 4..], &[93, 184, 215, 14]);
    }

    /// A whole TCP exchange with a real host server: handshake, data both ways, close.
    #[test]
    fn tcp_proxies_to_the_host() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut request = [0u8; 5];
            stream.read_exact(&mut request).unwrap();
            stream.write_all(b"world").unwrap();
        });
        let (mut nat, frames) = nat();
        let gateway = (GATEWAY, port);
        let guest = (GUEST, 40_000);
        from_guest(&mut nat, packet::tcp(guest, gateway, 1000, 0, packet::TCP_SYN, 65535, Some((1460, None)), &[]));
        let start = Instant::now();
        let syn_ack = loop {
            nat.poll();
            if let Some(frame) = frames.lock().unwrap().pop_front() {
                break frame;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "no SYN-ACK");
            std::thread::sleep(Duration::from_millis(5));
        };
        let tcp = &syn_ack[14 + 20..];
        assert_eq!(tcp[13], packet::TCP_SYN | packet::TCP_ACK);
        assert_eq!(be32(tcp, 8), 1001);
        let ours = be32(tcp, 4).wrapping_add(1);
        from_guest(&mut nat, packet::tcp(guest, gateway, 1001, ours, packet::TCP_ACK, 65535, None, &[]));
        from_guest(&mut nat, packet::tcp(guest, gateway, 1001, ours, packet::TCP_ACK | packet::TCP_PSH, 65535, None, b"hello"));
        let mut received = Vec::new();
        let start = Instant::now();
        while !received.ends_with(b"world") {
            nat.poll();
            while let Some(frame) = frames.lock().unwrap().pop_front() {
                let segment = &frame[14 + 20..];
                let offset = usize::from(segment[12] >> 4) * 4;
                received.extend_from_slice(&segment[offset..]);
            }
            assert!(start.elapsed() < Duration::from_secs(5), "no data back: {received:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    /// The TCP segment of a frame for the guest: its source, flags, sequence, ack, payload.
    fn segment(frame: &[u8]) -> ((Ipv4Addr, u16), u8, u32, u32, Vec<u8>) {
        let segment = &frame[14 + 20..];
        let offset = usize::from(segment[12] >> 4) * 4;
        let source = (ip(frame, 14 + 12), be16(segment, 0));
        (source, segment[13], be32(segment, 4), be32(segment, 8), segment[offset..].to_vec())
    }

    fn wait_for_frame(nat: &mut Nat, frames: &Arc<Mutex<VecDeque<Vec<u8>>>>, what: &str) -> Vec<u8> {
        let start = Instant::now();
        loop {
            nat.poll();
            if let Some(frame) = frames.lock().unwrap().pop_front() {
                return frame;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "no {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn forwarded_port(nat: &Nat) -> u16 {
        match &nat.listeners[0] {
            Listener::Tcp(listener, _) => listener.local_addr().unwrap().port(),
            Listener::Udp(socket, _) => socket.local_addr().unwrap().port(),
        }
    }

    /// A host client reaches a server in the guest through a forwarded port: the NAT opens
    /// the connection to the guest, then data goes both ways.
    #[test]
    fn tcp_port_forwarding_reaches_the_guest() {
        let (mut nat, frames) = nat();
        let host = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
        nat.forward(PortForward { protocol: Protocol::Tcp, host, guest_port: 80 }).unwrap();
        let port = forwarded_port(&nat);
        let client = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.write_all(b"ping").unwrap();
            let mut answer = [0u8; 4];
            stream.read_exact(&mut answer).unwrap();
            answer
        });
        let syn = wait_for_frame(&mut nat, &frames, "SYN to the guest");
        let (client_side, flags, isn, _, _) = segment(&syn);
        assert_eq!(flags, packet::TCP_SYN);
        assert_eq!(client_side.0, GATEWAY, "loopback clients come from the gateway");
        assert_eq!(be16(&syn, 14 + 20 + 2), 80);
        let guest = (GUEST, 80);
        from_guest(
            &mut nat,
            packet::tcp(guest, client_side, 5000, isn.wrapping_add(1), packet::TCP_SYN | packet::TCP_ACK, 65535, Some((1460, None)), &[]),
        );
        let mut received = Vec::new();
        let start = Instant::now();
        while received != b"ping" {
            nat.poll();
            while let Some(frame) = frames.lock().unwrap().pop_front() {
                received.extend(segment(&frame).4);
            }
            assert!(start.elapsed() < Duration::from_secs(5), "no data from the host: {received:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
        from_guest(
            &mut nat,
            packet::tcp(guest, client_side, 5001, isn.wrapping_add(5), packet::TCP_ACK | packet::TCP_PSH, 65535, None, b"pong"),
        );
        let start = Instant::now();
        while !client.is_finished() {
            nat.poll();
            assert!(start.elapsed() < Duration::from_secs(5), "the host client got no answer");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(&client.join().unwrap(), b"pong");
    }

    /// Datagrams to a forwarded UDP port reach the guest; its replies come back from that port.
    #[test]
    fn udp_port_forwarding_relays_both_ways() {
        let (mut nat, frames) = nat();
        let host = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
        nat.forward(PortForward { protocol: Protocol::Udp, host, guest_port: 5353 }).unwrap();
        let port = forwarded_port(&nat);
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        client.send_to(b"hello", ("127.0.0.1", port)).unwrap();
        let frame = wait_for_frame(&mut nat, &frames, "datagram for the guest");
        let datagram = &frame[14 + 20..];
        let source = (ip(&frame, 14 + 12), be16(datagram, 0));
        assert_eq!((source.0, be16(datagram, 2)), (GATEWAY, 5353));
        assert_eq!(&datagram[8..], b"hello");
        from_guest(&mut nat, packet::udp((GUEST, 5353), source, b"world"));
        let mut answer = [0u8; 16];
        let (length, from) = client.recv_from(&mut answer).unwrap();
        assert_eq!((&answer[..length], from.port()), (&b"world"[..], port));
    }

    #[test]
    fn a_taken_host_port_is_an_error() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(host) = taken.local_addr().unwrap() else { unreachable!() };
        let (mut nat, _) = nat();
        assert!(nat.forward(PortForward { protocol: Protocol::Tcp, host, guest_port: 22 }).is_err());
    }
}
