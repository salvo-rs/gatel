//! RFC 7239 `Forwarded` client address extraction across trusted proxy hops.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use super::is_trusted;

/// Walk `Forwarded` header fields from right to left, stopping fail-closed at
/// `last_trusted` on the first untrusted client IP or any malformed, missing,
/// obfuscated, or duplicate `for=` hop.
pub(super) fn client_ip(headers: &http::HeaderMap, peer: IpAddr, trusted_proxies: &[(IpAddr, u8)]) -> IpAddr {
    let mut last_trusted = peer;
    for header in headers.get_all("forwarded").iter().rev() {
        let Ok(text) = header.to_str() else {
            return last_trusted;
        };
        let Some(elements) = split_unquoted(text, ',') else {
            return last_trusted;
        };
        for element in elements.into_iter().rev() {
            let trimmed = element.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some(parsed) = parse_element_for(trimmed) else {
                return last_trusted;
            };
            let canonical = parsed.to_canonical();
            if is_trusted(canonical, trusted_proxies) {
                last_trusted = canonical;
                continue;
            }
            return canonical;
        }
    }
    last_trusted
}

fn split_unquoted(input: &str, delimiter: char) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0;
    for (index, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => in_quotes = true,
            c if c == delimiter => {
                parts.push(&input[start..index]);
                start = index + c.len_utf8();
            }
            _ => {}
        }
    }
    if in_quotes || escaped {
        return None;
    }
    parts.push(&input[start..]);
    Some(parts)
}

fn parse_element_for(element: &str) -> Option<IpAddr> {
    let pairs = split_unquoted(element, ';')?;
    let mut found = None;
    for pair in pairs {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let (name, raw_value) = pair.split_once('=')?;
        let name = name.trim();
        if name.is_empty() || !name.bytes().all(is_tchar) {
            return None;
        }
        let value = decode_value(raw_value.trim())?;
        if name.eq_ignore_ascii_case("for") {
            // Duplicate `for=` parameters in a single hop are ambiguous.
            if found.is_some() {
                return None;
            }
            found = Some(parse_node_ip(&value)?);
        }
    }
    found
}

fn decode_value(raw: &str) -> Option<String> {
    if let Some(rest) = raw.strip_prefix('"') {
        let inner = rest.strip_suffix('"')?;
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                out.push(chars.next()?);
            } else if ch == '"' {
                return None;
            } else {
                out.push(ch);
            }
        }
        Some(out)
    } else {
        (!raw.is_empty()
            && raw
                .bytes()
                .all(|b| is_tchar(b) || matches!(b, b':' | b'[' | b']')))
        .then(|| raw.to_owned())
    }
}

fn parse_node_ip(node: &str) -> Option<IpAddr> {
    if let Some(rest) = node.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let addr = host.parse::<Ipv6Addr>().ok()?;
        if !tail.is_empty() {
            let port = tail.strip_prefix(':')?;
            if !valid_node_port(port) {
                return None;
            }
        }
        return Some(IpAddr::V6(addr));
    }
    if let Ok(addr) = node.parse::<Ipv4Addr>() {
        return Some(IpAddr::V4(addr));
    }
    let (host, port) = node.rsplit_once(':')?;
    if !valid_node_port(port) {
        return None;
    }
    host.parse::<Ipv4Addr>().ok().map(IpAddr::V4)
}

fn valid_node_port(port: &str) -> bool {
    if let Some(obf) = port.strip_prefix('_') {
        return !obf.is_empty()
            && obf
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    }
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_map(values: &[&str]) -> http::HeaderMap {
        let mut map = http::HeaderMap::new();
        for value in values {
            map.append("forwarded", value.parse().unwrap());
        }
        map
    }

    #[test]
    fn parses_rfc7239_ipv4_ipv6_ports_quotes_and_multi_hop_chains() {
        let peer: IpAddr = "10.0.0.1".parse().unwrap();
        let trusted = vec![
            ("10.0.0.0".parse().unwrap(), 8),
            ("2001:db8:1::".parse().unwrap(), 48),
        ];

        assert_eq!(
            client_ip(
                &header_map(&["for=192.0.2.60;proto=http;by=203.0.113.43"]),
                peer,
                &trusted
            ),
            "192.0.2.60".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            client_ip(&header_map(&["for=\"192.0.2.60:4711\""]), peer, &trusted),
            "192.0.2.60".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            client_ip(
                &header_map(&["for=192.0.2.60:4711;host=example.com:8443"]),
                peer,
                &trusted
            ),
            "192.0.2.60".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            client_ip(&header_map(&["for=\"[2001:db8:cafe::17]:4711\""]), peer, &trusted),
            "2001:db8:cafe::17".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            client_ip(
                &header_map(&["For=\"[2001:db8:cafe::17]\";host=\"example.com:8443\""]),
                peer,
                &trusted
            ),
            "2001:db8:cafe::17".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            client_ip(
                &header_map(&["for=\"192.0.2.60:_obfport\";ext=\"a,b;c\""]),
                peer,
                &trusted
            ),
            "192.0.2.60".parse::<IpAddr>().unwrap()
        );
        // Right-to-left across multiple headers and trusted hops: spoofed leftmost entry ignored.
        assert_eq!(
            client_ip(
                &header_map(&[
                    "for=198.51.100.99",
                    "for=203.0.113.195, for=\"[2001:db8:1::2]:8080\", for=10.1.2.3",
                ]),
                peer,
                &trusted,
            ),
            "203.0.113.195".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn fails_closed_on_unknown_obfuscated_duplicate_or_malformed_hops() {
        let peer: IpAddr = "10.0.0.1".parse().unwrap();
        let hop: IpAddr = "10.0.0.2".parse().unwrap();
        let trusted = vec![("10.0.0.0".parse().unwrap(), 8)];
        for bad in [
            "for=198.51.100.1, proto=https",
            "for=198.51.100.1, for=unknown",
            "for=198.51.100.1, for=_hidden",
            "for=198.51.100.1;for=203.0.113.2",
            "for=\"[2001:db8::1]:99999\"",
            "for=\"192.0.2.1:99999\"",
            "for=2001:db8::1",
        ] {
            assert_eq!(client_ip(&header_map(&[bad]), peer, &trusted), peer, "{bad}");
            let chained = format!("{bad}, for={hop}");
            assert_eq!(
                client_ip(&header_map(&[&chained]), peer, &trusted),
                hop,
                "{chained}"
            );
        }
        assert_eq!(
            client_ip(&header_map(&["for=\"unclosed, for=10.0.0.2"]), peer, &trusted),
            peer
        );
        assert_eq!(
            client_ip(&header_map(&["for=\"unclosed", "for=10.0.0.2"]), peer, &trusted),
            hop
        );
    }
}
