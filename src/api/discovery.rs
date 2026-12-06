use std::collections::HashSet;
use std::io::ErrorKind;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use super::models::DiscoveredServer;

/// Discover Jellyfin servers on the local network via UDP broadcast.
pub fn discover(timeout_secs: u64) -> Vec<DiscoveredServer> {
    let mut found = Vec::new();
    let timeout = Duration::from_secs(timeout_secs);
    if timeout.is_zero() {
        return found;
    }
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return found;
    };
    if sock.set_broadcast(true).is_err() {
        return found;
    }
    if sock
        .send_to(b"who is JellyfinServer?", ("255.255.255.255", 7359))
        .is_err()
    {
        return found;
    }

    let deadline = Instant::now() + timeout;
    let mut seen_ids = HashSet::new();
    let mut seen_addresses = HashSet::new();
    let mut buf = [0u8; 4096];

    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining.is_zero() || sock.set_read_timeout(Some(remaining)).is_err() {
            break;
        }
        match sock.recv_from(&mut buf) {
            Ok((len, _)) => {
                if let Ok(text) = std::str::from_utf8(&buf[..len]) {
                    if let Ok(server) = parse_discovery_response(text) {
                        insert_unique_server(
                            &mut found,
                            &mut seen_ids,
                            &mut seen_addresses,
                            server,
                        );
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                break;
            }
            Err(_) => break,
        }
    }
    found
}

fn normalize_endpoint(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn insert_unique_server(
    found: &mut Vec<DiscoveredServer>,
    seen_ids: &mut HashSet<String>,
    seen_addresses: &mut HashSet<String>,
    server: DiscoveredServer,
) {
    let id_key = server
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let addr_key = server
        .address
        .as_deref()
        .or(server.endpoint_address.as_deref())
        .map(normalize_endpoint)
        .filter(|addr| !addr.is_empty());

    if let Some(id) = &id_key {
        if seen_ids.contains(id) {
            return;
        }
    }
    if let Some(addr) = &addr_key {
        if seen_addresses.contains(addr) {
            return;
        }
    }
    if let Some(id) = id_key {
        seen_ids.insert(id);
    }
    if let Some(addr) = addr_key {
        seen_addresses.insert(addr);
    }
    found.push(server);
}

fn parse_discovery_response(text: &str) -> Result<DiscoveredServer> {
    let server: DiscoveredServer =
        serde_json::from_str(text).context("parsing Jellyfin discovery response")?;
    if server.address.is_some() || server.endpoint_address.is_some() {
        Ok(server)
    } else {
        bail!("not a Jellyfin discovery response")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{discover, insert_unique_server, parse_discovery_response};

    #[test]
    fn parses_json_discovery_response() {
        let server = parse_discovery_response(
            r#"{"Id":"server","Name":"Jellyfin","Address":"http://host:8096"}"#,
        )
        .unwrap();

        assert_eq!(server.id.as_deref(), Some("server"));
        assert_eq!(server.address.as_deref(), Some("http://host:8096"));
    }

    #[test]
    fn rejects_non_discovery_json() {
        assert!(parse_discovery_response(r#"{"Name":"Jellyfin"}"#).is_err());
    }

    #[test]
    fn deduplicates_servers_by_id_and_normalized_address() {
        let mut found = Vec::new();
        let mut ids = HashSet::new();
        let mut addrs = HashSet::new();

        for text in [
            r#"{"Id":"srv-1","Name":"Home","Address":"http://192.168.1.10:8096/"}"#,
            r#"{"Id":"srv-1","Name":"Home","Address":"http://192.168.1.10:8096"}"#,
            r#"{"Name":"Home (no id)","Address":"HTTP://192.168.1.10:8096"}"#,
            r#"{"Id":"srv-2","Name":"Other","Address":"http://192.168.1.11:8096"}"#,
        ] {
            let server = parse_discovery_response(text).unwrap();
            insert_unique_server(&mut found, &mut ids, &mut addrs, server);
        }

        assert_eq!(found.len(), 2);
        assert_eq!(found[0].id.as_deref(), Some("srv-1"));
        assert_eq!(found[1].id.as_deref(), Some("srv-2"));
    }

    #[test]
    fn zero_timeout_returns_immediately() {
        assert!(discover(0).is_empty());
    }
}
