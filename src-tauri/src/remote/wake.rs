//! Wake-on-LAN: turning on a computer in the same local network.

use std::net::{Ipv4Addr, UdpSocket};

/// Hardware addresses a sleeping computer could be woken by.
pub fn own_addresses() -> Vec<String> {
    let mut found: Vec<String> = netdev::get_interfaces()
        .into_iter()
        // Virtual adapters have no gateway of their own.
        .filter(|i| i.is_up() && !i.is_loopback() && i.gateway.is_some())
        .filter_map(|i| i.mac_addr)
        .map(|mac| mac.octets())
        .filter(|mac| *mac != [0; 6])
        .map(|mac| mac.map(|byte| format!("{byte:02x}")).join(":"))
        .collect();
    found.dedup();
    found.truncate(4);
    found
}

/// Exactly `aa:bb:cc:dd:ee:ff`, and not a broadcast or empty address. What
/// other computers ask this one to send must pass this.
pub fn is_hardware_address(address: &str) -> bool {
    let parts: Vec<&str> = address.split(':').collect();
    let hex = |p: &&str| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit());
    parts.len() == 6
        && parts.iter().all(hex)
        && !parts.iter().all(|p| *p == "00")
        && !parts.iter().all(|p| p.eq_ignore_ascii_case("ff"))
}

fn magic_packet(address: &str) -> Option<Vec<u8>> {
    let mac: Vec<u8> = address
        .split(':')
        .map(|part| u8::from_str_radix(part, 16).ok())
        .collect::<Option<_>>()?;
    (mac.len() == 6).then(|| [vec![0xff; 6], mac.repeat(16)].concat())
}

/// Ask for the computers to be turned on. Nothing ever answers this. Blocks.
pub fn wake(addresses: &[String]) -> Result<(), String> {
    let packets: Vec<Vec<u8>> = addresses.iter().filter_map(|a| magic_packet(a)).collect();
    if packets.is_empty() {
        return Err("no address to wake".into());
    }
    // From every interface: the general broadcast leaves through only one.
    let mut sent = false;
    let local = netdev::get_interfaces()
        .into_iter()
        .filter(|i| i.is_up() && !i.is_loopback())
        .flat_map(|i| i.ipv4);
    for net in local {
        let Ok(socket) = UdpSocket::bind((net.addr(), 0)) else {
            continue;
        };
        if socket.set_broadcast(true).is_err() {
            continue;
        }
        for target in [net.broadcast(), Ipv4Addr::BROADCAST] {
            for packet in &packets {
                sent |= socket.send_to(packet, (target, 9)).is_ok();
            }
        }
    }
    if sent {
        Ok(())
    } else {
        Err("the wake-up signal could not be sent".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_magic_packets() {
        let packet = magic_packet("01:23:45:67:89:ab").unwrap();
        assert_eq!(packet.len(), 102);
        assert_eq!(packet[..6], [0xff; 6]);
        assert_eq!(packet[96..], [0x01, 0x23, 0x45, 0x67, 0x89, 0xab]);
        for bad in ["", "01:23", "zz:23:45:67:89:ab", "01:23:45:67:89:ab:cd"] {
            assert!(magic_packet(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn checks_hardware_addresses_strictly() {
        assert!(is_hardware_address("01:23:45:67:89:aB"));
        let bad = [
            "",
            "1:2:3:4:5:6",
            "01:23:45:67:89",
            "01:23:45:67:89:ab:cd",
            "zz:23:45:67:89:ab",
        ];
        for bad in bad.into_iter().chain([
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
            "+1:23:45:67:89:ab",
        ]) {
            assert!(!is_hardware_address(bad), "{bad}");
        }
    }
}
