use std::collections::HashSet;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::net::UdpSocket;
use tokio::time::Instant;

use super::models::DiscoveredServer;

pub const DISCOVERY_PORT: u16 = 7359;
pub const DISCOVERY_MESSAGE: &[u8] = b"who is JellyfinServer?";

/// Stream Jellyfin servers discovered on the local network via UDP broadcast.
/// Each unique server is forwarded over `tx` as soon as its reply arrives
/// instead of waiting for the full discovery window to elapse.
pub async fn discover_stream(
    timeout: Duration,
    tx: async_channel::Sender<DiscoveredServer>,
) -> Result<()> {
    discover_stream_to(
        SocketAddr::from(([255, 255, 255, 255], DISCOVERY_PORT)),
        true,
        timeout,
        tx,
    )
    .await
}

pub(crate) async fn discover_stream_to(
    target: SocketAddr,
    broadcast: bool,
    timeout: Duration,
    tx: async_channel::Sender<DiscoveredServer>,
) -> Result<()> {
    if timeout.is_zero() {
        return Ok(());
    }
    let sock = UdpSocket::bind("0.0.0.0:0")
        .await
        .context("binding UDP discovery socket")?;
    if broadcast {
        sock.set_broadcast(true).context("enabling UDP broadcast")?;
    }
    sock.send_to(DISCOVERY_MESSAGE, target)
        .await
        .context("sending Jellyfin discovery broadcast")?;

    let deadline = Instant::now() + timeout;
    let mut seen_ids = HashSet::new();
    let mut seen_addresses = HashSet::new();
    let mut buf = [0u8; 4096];

    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, sock.recv_from(&mut buf)).await {
            Ok(Ok((len, _))) => {
                if let Ok(text) = std::str::from_utf8(&buf[..len]) {
                    if let Ok(server) = parse_discovery_response(text) {
                        if record_unique_server(&mut seen_ids, &mut seen_addresses, &server)
                            && tx.send(server).await.is_err()
                        {
                            break;
                        }
                    }
                }
            }
            Ok(Err(err)) if err.kind() == ErrorKind::Interrupted => continue,
            Ok(Err(_)) | Err(_) => break,
        }
    }
    Ok(())
}

fn normalize_endpoint(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn record_unique_server(
    seen_ids: &mut HashSet<String>,
    seen_addresses: &mut HashSet<String>,
    server: &DiscoveredServer,
) -> bool {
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

    if id_key.as_ref().is_some_and(|id| seen_ids.contains(id))
        || addr_key
            .as_ref()
            .is_some_and(|a| seen_addresses.contains(a))
    {
        return false;
    }
    if let Some(id) = id_key {
        seen_ids.insert(id);
    }
    if let Some(addr) = addr_key {
        seen_addresses.insert(addr);
    }
    true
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
    use std::time::{Duration, Instant};

    use tokio::net::UdpSocket;

    use super::{discover_stream, discover_stream_to, parse_discovery_response, DISCOVERY_MESSAGE};

    #[test]
    fn parses_and_validates_discovery_response() {
        let server = parse_discovery_response(
            r#"{"Id":"server","Name":"Jellyfin","Address":"http://host:8096"}"#,
        )
        .unwrap();
        assert_eq!(server.id.as_deref(), Some("server"));
        assert_eq!(server.address.as_deref(), Some("http://host:8096"));
        assert!(parse_discovery_response(r#"{"Name":"Jellyfin"}"#).is_err());
    }

    #[tokio::test]
    async fn streams_unique_servers_immediately_and_cancels_cleanly() {
        let (zero_tx, zero_rx) = async_channel::bounded(1);
        discover_stream(Duration::ZERO, zero_tx).await.unwrap();
        assert!(zero_rx.recv().await.is_err());

        let responder = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = responder.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let (len, peer) = responder.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..len], DISCOVERY_MESSAGE);
            for payload in [
                r#"{"Id":"srv-1","Name":"Home","Address":"http://192.168.1.10:8096/"}"#,
                r#"{"Id":"srv-1","Name":"Home","Address":"http://192.168.1.10:8096"}"#,
                r#"{"Name":"Dup addr","Address":"HTTP://192.168.1.10:8096"}"#,
                r#"{"Id":"srv-2","Name":"Studio","Address":"http://192.168.1.11:8096"}"#,
            ] {
                responder.send_to(payload.as_bytes(), peer).await.unwrap();
            }
        });

        let (tx, rx) = async_channel::bounded(8);
        let started = Instant::now();
        let task = tokio::spawn(discover_stream_to(addr, false, Duration::from_secs(2), tx));

        let first = tokio::time::timeout(Duration::from_millis(250), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.id.as_deref(), Some("srv-1"));
        assert!(started.elapsed() < Duration::from_millis(250));

        let second = tokio::time::timeout(Duration::from_millis(250), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.id.as_deref(), Some("srv-2"));
        assert!(tokio::time::timeout(Duration::from_millis(40), rx.recv())
            .await
            .is_err());

        let abort_at = Instant::now();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(abort_at.elapsed() < Duration::from_millis(100));
        server.await.unwrap();
    }
}
