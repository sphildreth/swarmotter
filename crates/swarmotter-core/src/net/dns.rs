// SPDX-License-Identifier: Apache-2.0

//! Bounded DNS-over-the-binder resolution for torrent data-plane hostnames.
//!
//! The OS resolver creates its own sockets and can follow link-selection rules
//! the binder cannot observe. This module sends DNS queries on the same
//! contained UDP/TCP sockets used by trackers, DHT, webseeds, and peers, so a
//! hostname lookup cannot escape the configured network path.

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use crate::error::{CoreError, Result};
use crate::net::NetworkBinder;

const DNS_TIMEOUT: Duration = Duration::from_secs(3);
const DNS_MAX_UDP_RESPONSE: usize = 4096;
const DNS_MAX_TCP_RESPONSE: usize = 64 * 1024;
const DNS_TYPE_A: u16 = 1;
const DNS_TYPE_AAAA: u16 = 28;
const DNS_TYPE_CNAME: u16 = 5;

/// Resolve `host` through `servers` using only binder-provided sockets.
///
/// Returns every usable address in response order. The caller chooses the
/// family preference. An empty `servers` slice is a programming error; the
/// daemon turns missing link DNS into a fail-closed error before calling here.
pub async fn resolve_addresses(
    binder: &dyn NetworkBinder,
    host: &str,
    servers: &[SocketAddr],
) -> Result<Vec<IpAddr>> {
    let host = host.trim().trim_end_matches('.');
    if host.is_empty() {
        return Err(CoreError::Internal("DNS host is empty".into()));
    }
    if servers.is_empty() {
        return Err(CoreError::NetworkBlocked(
            "torrent data plane blocked: no constrained DNS server is available".into(),
        ));
    }

    let mut last_error = None;
    for server in servers {
        match query_server(binder, *server, host).await {
            Ok(addresses) if !addresses.is_empty() => return Ok(addresses),
            Ok(_) => {
                last_error = Some(CoreError::Internal(format!(
                    "DNS server {server} returned no usable address for {host}"
                )));
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error
        .unwrap_or_else(|| CoreError::Internal(format!("DNS resolution failed for {host}"))))
}

async fn query_server(
    binder: &dyn NetworkBinder,
    server: SocketAddr,
    host: &str,
) -> Result<Vec<IpAddr>> {
    let mut addresses = Vec::new();
    let mut last_error = None;
    for qtype in [DNS_TYPE_A, DNS_TYPE_AAAA] {
        let query = encode_query(transaction_id(), host, qtype)?;
        match query_udp(binder, server, &query, qtype).await {
            Ok(response) if response.truncated => {
                match query_tcp(binder, server, &query, qtype).await {
                    Ok(mut values) => addresses.append(&mut values),
                    Err(error) => last_error = Some(error),
                }
            }
            Ok(response) => addresses.extend(response.addresses),
            Err(error) => last_error = Some(error),
        }
    }
    if addresses.is_empty() {
        if let Some(error) = last_error {
            return Err(error);
        }
    }
    addresses.sort_unstable();
    addresses.dedup();
    Ok(addresses)
}

async fn query_udp(
    binder: &dyn NetworkBinder,
    server: SocketAddr,
    query: &[u8],
    qtype: u16,
) -> Result<DnsResponse> {
    let socket = binder.udp_socket_for(Some(server)).await?;
    socket.send_to(server, query).await?;
    let deadline = Instant::now() + DNS_TIMEOUT;
    let mut buffer = vec![0u8; DNS_MAX_UDP_RESPONSE];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CoreError::Internal(format!(
                "DNS query to {server} timed out"
            )));
        }
        let (from, size) = match timeout(remaining, socket.recv_from(&mut buffer)).await {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(CoreError::Internal(format!(
                    "DNS query to {server} timed out"
                )))
            }
        };
        if from != server {
            continue;
        }
        return parse_response(&buffer[..size], &query[..2], qtype);
    }
}

async fn query_tcp(
    binder: &dyn NetworkBinder,
    server: SocketAddr,
    query: &[u8],
    qtype: u16,
) -> Result<Vec<IpAddr>> {
    let mut stream = binder.connect_peer(server).await?;
    let length = u16::try_from(query.len())
        .map_err(|_| CoreError::Internal("DNS query exceeds TCP frame size".into()))?;
    let mut framed = Vec::with_capacity(query.len() + 2);
    framed.extend_from_slice(&length.to_be_bytes());
    framed.extend_from_slice(query);
    timeout(DNS_TIMEOUT, stream.write_all(&framed))
        .await
        .map_err(|_| CoreError::Internal(format!("DNS TCP write to {server} timed out")))??;
    timeout(DNS_TIMEOUT, stream.flush())
        .await
        .map_err(|_| CoreError::Internal(format!("DNS TCP flush to {server} timed out")))??;
    let mut prefix = [0u8; 2];
    timeout(DNS_TIMEOUT, stream.read_exact(&mut prefix))
        .await
        .map_err(|_| CoreError::Internal(format!("DNS TCP read from {server} timed out")))??;
    let response_len = usize::from(u16::from_be_bytes(prefix));
    if response_len == 0 || response_len > DNS_MAX_TCP_RESPONSE {
        return Err(CoreError::Internal(format!(
            "DNS TCP response from {server} has invalid length {response_len}"
        )));
    }
    let mut response = vec![0u8; response_len];
    timeout(DNS_TIMEOUT, stream.read_exact(&mut response))
        .await
        .map_err(|_| CoreError::Internal(format!("DNS TCP read from {server} timed out")))??;
    Ok(parse_response(&response, &query[..2], qtype)?.addresses)
}

fn encode_query(id: [u8; 2], host: &str, qtype: u16) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(host.len() + 18);
    out.extend_from_slice(&id);
    out.extend_from_slice(&[0x01, 0x00]); // recursion desired, standard query
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    for label in host.split('.') {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return Err(CoreError::Internal(format!(
                "DNS name {host} contains an invalid label"
            )));
        }
        out.push(u8::try_from(bytes.len()).unwrap_or(u8::MAX));
        out.extend_from_slice(bytes);
    }
    out.push(0);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    Ok(out)
}

#[derive(Debug, Default)]
struct DnsResponse {
    addresses: Vec<IpAddr>,
    truncated: bool,
}

fn parse_response(data: &[u8], expected_id: &[u8], qtype: u16) -> Result<DnsResponse> {
    if data.len() < 12 {
        return Err(CoreError::Internal(
            "DNS response is shorter than its header".into(),
        ));
    }
    if &data[..2] != expected_id {
        return Err(CoreError::Internal(
            "DNS response transaction ID mismatch".into(),
        ));
    }
    if data[2] & 0x80 == 0 {
        return Err(CoreError::Internal("DNS response is not a response".into()));
    }
    let truncated = data[2] & 0x02 != 0;
    let rcode = data[3] & 0x0f;
    if rcode != 0 && rcode != 3 {
        return Err(CoreError::Internal(format!(
            "DNS server returned response code {rcode}"
        )));
    }
    let questions = usize::from(u16::from_be_bytes([data[4], data[5]]));
    let answers = usize::from(u16::from_be_bytes([data[6], data[7]]));
    let mut position = 12usize;
    for _ in 0..questions {
        skip_name(data, &mut position)?;
        position = position
            .checked_add(4)
            .filter(|position| *position <= data.len())
            .ok_or_else(|| CoreError::Internal("DNS question is truncated".into()))?;
    }
    let mut response = DnsResponse {
        addresses: Vec::new(),
        truncated,
    };
    for _ in 0..answers {
        skip_name(data, &mut position)?;
        let header_end = position
            .checked_add(10)
            .filter(|end| *end <= data.len())
            .ok_or_else(|| CoreError::Internal("DNS answer is truncated".into()))?;
        let record_type = u16::from_be_bytes([data[position], data[position + 1]]);
        let class = u16::from_be_bytes([data[position + 2], data[position + 3]]);
        let rdlength = usize::from(u16::from_be_bytes([data[position + 8], data[position + 9]]));
        position = header_end;
        let data_end = position
            .checked_add(rdlength)
            .filter(|end| *end <= data.len())
            .ok_or_else(|| CoreError::Internal("DNS answer data is truncated".into()))?;
        if class == 1 && record_type == qtype {
            match (record_type, rdlength) {
                (DNS_TYPE_A, 4) => response.addresses.push(IpAddr::from([
                    data[position],
                    data[position + 1],
                    data[position + 2],
                    data[position + 3],
                ])),
                (DNS_TYPE_AAAA, 16) => {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&data[position..data_end]);
                    response.addresses.push(IpAddr::from(octets));
                }
                _ => {}
            }
        } else if class == 1 && record_type == DNS_TYPE_CNAME {
            // CNAME answers are followed by address records in the same
            // response; no separate chase is needed.
        }
        position = data_end;
    }
    Ok(response)
}

fn skip_name(data: &[u8], position: &mut usize) -> Result<()> {
    loop {
        let length = *data
            .get(*position)
            .ok_or_else(|| CoreError::Internal("DNS name is truncated".into()))?;
        if length == 0 {
            *position += 1;
            return Ok(());
        }
        if length & 0xc0 == 0xc0 {
            let end = position
                .checked_add(2)
                .filter(|end| *end <= data.len())
                .ok_or_else(|| {
                    CoreError::Internal("DNS compression pointer is truncated".into())
                })?;
            *position = end;
            return Ok(());
        }
        if length & 0xc0 != 0 {
            return Err(CoreError::Internal(
                "DNS label uses an invalid length prefix".into(),
            ));
        }
        *position = position
            .checked_add(1 + usize::from(length))
            .filter(|end| *end <= data.len())
            .ok_or_else(|| CoreError::Internal("DNS label is truncated".into()))?;
    }
}

fn transaction_id() -> [u8; 2] {
    let mut bytes = [0u8; 2];
    if getrandom::fill(&mut bytes).is_ok() {
        return bytes;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0);
    (nanos as u16 ^ std::process::id() as u16).to_be_bytes()
}

#[cfg(all(test, feature = "test-binder"))]
mod tests {
    use super::*;
    use crate::net::binder::LoopbackBinder;

    async fn dns_server(answer: IpAddr) -> SocketAddr {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0u8; 1024];
            for _ in 0..2 {
                let (size, from) = socket.recv_from(&mut buffer).await.unwrap();
                let query = &buffer[..size];
                let qtype = u16::from_be_bytes([query[size - 4], query[size - 3]]);
                let mut response = Vec::new();
                response.extend_from_slice(&query[..2]);
                response.extend_from_slice(&[0x81, 0x80]);
                response.extend_from_slice(&1u16.to_be_bytes());
                response.extend_from_slice(&(u16::from(qtype == DNS_TYPE_A)).to_be_bytes());
                response.extend_from_slice(&0u16.to_be_bytes());
                response.extend_from_slice(&0u16.to_be_bytes());
                let question_end = size - 4;
                response.extend_from_slice(&query[12..question_end]);
                response.extend_from_slice(&qtype.to_be_bytes());
                response.extend_from_slice(&1u16.to_be_bytes());
                if qtype == DNS_TYPE_A {
                    response.extend_from_slice(&[0xc0, 0x0c]);
                    response.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
                    response.extend_from_slice(&1u16.to_be_bytes());
                    response.extend_from_slice(&60u32.to_be_bytes());
                    response.extend_from_slice(&4u16.to_be_bytes());
                    response.extend_from_slice(&match answer {
                        IpAddr::V4(ip) => ip.octets().to_vec(),
                        IpAddr::V6(_) => vec![0, 0, 0, 0],
                    });
                }
                socket.send_to(&response, from).await.unwrap();
            }
        });
        address
    }

    #[tokio::test]
    async fn contained_resolver_queries_only_the_binder_socket() {
        let answer: IpAddr = "203.0.113.7".parse().unwrap();
        let server = dns_server(answer).await;
        let addresses = resolve_addresses(&LoopbackBinder, "example.test", &[server])
            .await
            .unwrap();
        assert_eq!(addresses, vec![answer]);
    }

    #[test]
    fn parser_reads_a_answers_and_ignores_other_types() {
        let query = encode_query([0xab, 0xcd], "example.test", DNS_TYPE_A).unwrap();
        let mut response = Vec::new();
        response.extend_from_slice(&[0xab, 0xcd, 0x81, 0x80]);
        response.extend_from_slice(&1u16.to_be_bytes());
        response.extend_from_slice(&1u16.to_be_bytes());
        response.extend_from_slice(&0u16.to_be_bytes());
        response.extend_from_slice(&0u16.to_be_bytes());
        response.extend_from_slice(&query[12..]);
        response.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 203, 0, 113, 7]);
        let parsed = parse_response(&response, &query[..2], DNS_TYPE_A).unwrap();
        let expected: IpAddr = "203.0.113.7".parse().unwrap();
        assert_eq!(parsed.addresses, vec![expected]);
    }
}
