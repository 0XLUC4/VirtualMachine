//! Building and reading Ethernet, ARP, IPv4, UDP and TCP frames.

use std::net::Ipv4Addr;

pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;
pub const PROTOCOL_ICMP: u8 = 1;
pub const PROTOCOL_TCP: u8 = 6;
pub const PROTOCOL_UDP: u8 = 17;

pub type Mac = [u8; 6];
pub const BROADCAST: Mac = [0xFF; 6];

pub fn be16(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

pub fn be32(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

pub fn ip(bytes: &[u8], at: usize) -> Ipv4Addr {
    Ipv4Addr::new(bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3])
}

/// The Internet checksum: one's complement of the one's complement sum of 16-bit words.
pub fn checksum(data: &[u8], initial: u32) -> u16 {
    let mut sum = initial;
    let (pairs, rest) = data.as_chunks::<2>();
    for pair in pairs {
        sum += u32::from(u16::from_be_bytes(*pair));
    }
    if let [last] = rest {
        sum += u32::from(*last) << 8;
    }
    while sum > 0xFFFF {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// The sum of the IPv4 pseudo header, which TCP and UDP checksums include.
pub fn pseudo_header(source: Ipv4Addr, destination: Ipv4Addr, protocol: u8, length: usize) -> u32 {
    let mut sum = 0u32;
    for word in source.octets().chunks(2).chain(destination.octets().chunks(2)) {
        sum += u32::from(u16::from_be_bytes([word[0], word[1]]));
    }
    sum + u32::from(protocol) + length as u32
}

pub fn ethernet(destination: Mac, source: Mac, ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.extend(destination);
    frame.extend(source);
    frame.extend(ethertype.to_be_bytes());
    frame.extend(payload);
    frame
}

/// An IPv4 packet around `payload`, with its header checksum.
pub fn ipv4(source: Ipv4Addr, destination: Ipv4Addr, protocol: u8, payload: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(20 + payload.len());
    packet.extend([0x45, 0x00]);
    packet.extend(((20 + payload.len()) as u16).to_be_bytes());
    packet.extend([0, 0, 0x40, 0x00, 64, protocol, 0, 0]); // Id 0, don't fragment, TTL 64.
    packet.extend(source.octets());
    packet.extend(destination.octets());
    let sum = checksum(&packet[..20], 0);
    packet[10..12].copy_from_slice(&sum.to_be_bytes());
    packet.extend(payload);
    packet
}

pub fn udp(source: (Ipv4Addr, u16), destination: (Ipv4Addr, u16), payload: &[u8]) -> Vec<u8> {
    let length = 8 + payload.len();
    let mut segment = Vec::with_capacity(length);
    segment.extend(source.1.to_be_bytes());
    segment.extend(destination.1.to_be_bytes());
    segment.extend((length as u16).to_be_bytes());
    segment.extend([0, 0]);
    segment.extend(payload);
    let sum = checksum(&segment, pseudo_header(source.0, destination.0, PROTOCOL_UDP, length));
    segment[6..8].copy_from_slice(&if sum == 0 { 0xFFFF } else { sum }.to_be_bytes());
    ipv4(source.0, destination.0, PROTOCOL_UDP, &segment)
}

pub const TCP_FIN: u8 = 0x01;
pub const TCP_SYN: u8 = 0x02;
pub const TCP_RST: u8 = 0x04;
pub const TCP_PSH: u8 = 0x08;
pub const TCP_ACK: u8 = 0x10;

/// A TCP segment in an IPv4 packet. SYNs carry `syn`: a maximum segment size and, when
/// windows are scaled, the sender's window scale.
#[allow(clippy::too_many_arguments)]
pub fn tcp(
    source: (Ipv4Addr, u16),
    destination: (Ipv4Addr, u16),
    sequence: u32,
    acknowledgment: u32,
    flags: u8,
    window: u16,
    syn: Option<(u16, Option<u8>)>,
    payload: &[u8],
) -> Vec<u8> {
    let options: Vec<u8> = syn.map_or_else(Vec::new, |(mss, scale)| {
        let [high, low] = mss.to_be_bytes();
        let mut options = vec![2, 4, high, low];
        if let Some(scale) = scale {
            options.extend([1, 3, 3, scale]); // No-op, then the window scale.
        }
        options
    });
    let header = 20 + options.len();
    let mut segment = Vec::with_capacity(header + payload.len());
    segment.extend(source.1.to_be_bytes());
    segment.extend(destination.1.to_be_bytes());
    segment.extend(sequence.to_be_bytes());
    segment.extend(acknowledgment.to_be_bytes());
    segment.extend([((header / 4) as u8) << 4, flags]);
    segment.extend(window.to_be_bytes());
    segment.extend([0, 0, 0, 0]);
    segment.extend(options);
    segment.extend(payload);
    let length = segment.len();
    let sum = checksum(&segment, pseudo_header(source.0, destination.0, PROTOCOL_TCP, length));
    segment[16..18].copy_from_slice(&sum.to_be_bytes());
    ipv4(source.0, destination.0, PROTOCOL_TCP, &segment)
}

/// The window scale a SYN's options (the bytes after the fixed header) offer, if any.
pub fn window_scale(options: &[u8]) -> Option<u8> {
    let mut at = 0;
    while let Some(&kind) = options.get(at) {
        match kind {
            0 => return None,
            1 => at += 1,
            _ => {
                let length = usize::from(*options.get(at + 1)?);
                if kind == 3 && length == 3 {
                    // Shifts above 14 are taken as 14 (RFC 7323).
                    return options.get(at + 2).map(|&shift| shift.min(14));
                }
                at += length.max(2);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_window_scale_among_options() {
        // MSS, SACK permitted, timestamps, no-op, window scale 7: what Linux sends.
        let options = [2, 4, 5, 180, 4, 2, 8, 10, 0, 0, 0, 1, 0, 0, 0, 0, 1, 3, 3, 7];
        assert_eq!(window_scale(&options), Some(7));
        assert_eq!(window_scale(&[2, 4, 5, 180]), None);
        assert_eq!(window_scale(&[2, 4, 5, 180, 0, 3, 3, 7]), None);
        assert_eq!(window_scale(&[3, 3, 20]), Some(14));
        let segment = tcp((Ipv4Addr::LOCALHOST, 1), (Ipv4Addr::LOCALHOST, 2), 0, 0, TCP_SYN, 0, Some((1460, Some(0))), &[]);
        assert_eq!(window_scale(&segment[20 + 20..]), Some(0));
    }

    #[test]
    fn checksums_verify_to_zero() {
        let packet = ipv4(Ipv4Addr::new(10, 0, 2, 2), Ipv4Addr::new(10, 0, 2, 15), PROTOCOL_UDP, &[1, 2, 3]);
        assert_eq!(checksum(&packet[..20], 0), 0);
        let datagram = udp((Ipv4Addr::new(10, 0, 2, 3), 53), (Ipv4Addr::new(10, 0, 2, 15), 4000), b"abc");
        let segment = &datagram[20..];
        let sum = pseudo_header(Ipv4Addr::new(10, 0, 2, 3), Ipv4Addr::new(10, 0, 2, 15), PROTOCOL_UDP, segment.len());
        assert_eq!(checksum(segment, sum), 0);
    }
}
