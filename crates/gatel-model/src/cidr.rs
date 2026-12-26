use std::net::IpAddr;
/// Zero-allocation CIDR membership check, normalizing IPv4-mapped IPv6 peers (`::ffff:a.b.c.d`)
/// when matched against IPv4 networks while keeping native IPv6 rules distinct.
pub fn ip_in_network(ip: IpAddr, network: IpAddr, prefix: u8) -> bool {
    let v4_matches = |a: std::net::Ipv4Addr, b: std::net::Ipv4Addr, prefix: u8| -> bool {
        if prefix > 32 {
            return false;
        }
        let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
        (u32::from(a) & mask) == (u32::from(b) & mask)
    };
    let v6_matches = |a: std::net::Ipv6Addr, b: std::net::Ipv6Addr, prefix: u8| -> bool {
        if prefix > 128 {
            return false;
        }
        let mask = if prefix == 0 {
            0
        } else {
            u128::MAX << (128 - prefix)
        };
        (u128::from(a) & mask) == (u128::from(b) & mask)
    };
    match (ip, network) {
        (IpAddr::V4(a), IpAddr::V4(b)) => v4_matches(a, b, prefix),
        (IpAddr::V6(a), IpAddr::V6(b)) => v6_matches(a, b, prefix),
        (IpAddr::V6(a), IpAddr::V4(b)) => match a.to_ipv4_mapped() {
            Some(mapped_a) => v4_matches(mapped_a, b, prefix),
            None => false,
        },
        (IpAddr::V4(a), IpAddr::V6(b)) => {
            b.to_ipv4_mapped().is_some() && v6_matches(a.to_ipv6_mapped(), b, prefix)
        }
    }
}

/// Parse `10.0.0.0/8` or a bare address, which means a single host.
pub fn parse_cidr(raw: &str) -> Result<(IpAddr, u8), String> {
    let (address, prefix) = match raw.split_once('/') {
        Some((address, prefix)) => (
            address,
            prefix
                .parse::<u8>()
                .map_err(|_| format!("`{prefix}` is not a prefix length"))?,
        ),
        None => (raw, u8::MAX),
    };
    let ip: IpAddr = address
        .parse()
        .map_err(|_| format!("`{address}` is not an IP address"))?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let prefix = if prefix == u8::MAX { max } else { prefix };
    if prefix > max {
        return Err(format!("/{prefix} is too long for {ip}"));
    }
    Ok((ip, prefix))
}
