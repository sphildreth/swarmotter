// SPDX-License-Identifier: Apache-2.0

//! Live mainline DHT (BEP 5) runner.
//!
//! Drives KRPC over a contained UDP socket obtained from the `NetworkBinder`.
//! Bootstraps from configured nodes, then performs iterative `get_peers` for a
//! torrent's info hash to discover peers, and `announce_peer` to publish the
//! local torrent port. Private torrents disable DHT.
//!
//! All UDP traffic goes through the binder; fail-closed blocks DHT entirely.
//! The pure KRPC/routing logic lives in `swarmotter-core::dht`. See
//! `design/requirements.md` and ADR-0019.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, Mutex, Semaphore};
use tokio::time::timeout;

use swarmotter_core::dht::{
    self, build_get_peers, build_ping, KrpcResponse, NodeId, RoutingTable, TransactionId,
};
use swarmotter_core::error::{CoreError, Result};
use swarmotter_core::hash::PeerInfoHash;
use swarmotter_core::net::{ContainedUdpSocket, NetworkBinder};
use swarmotter_core::peer::PeerAddr;

const DHT_ALPHA: usize = 8;
const DHT_QUERY_WINDOW: Duration = Duration::from_millis(1_200);
const DHT_MAX_QUERIES: usize = 96;
const DHT_MAX_PEERS: usize = 256;
const DHT_DEFAULT_DEADLINE: Duration = Duration::from_secs(12);
const DHT_MAX_CONCURRENT_LOOKUPS: usize = 32;

/// Summary of a bounded DHT lookup.
#[derive(Debug, Clone, Default)]
pub struct DhtLookupResult {
    pub peers: Vec<PeerAddr>,
    pub queried_nodes: usize,
    pub responding_nodes: usize,
}

#[derive(Debug, Clone, Copy)]
struct DhtCandidate {
    id: Option<NodeId>,
    addr: SocketAddr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum DhtAddressFamily {
    V4,
    V6,
}

impl DhtAddressFamily {
    fn for_addr(addr: SocketAddr) -> Self {
        if addr.is_ipv6() {
            Self::V6
        } else {
            Self::V4
        }
    }

    fn matches(self, addr: SocketAddr) -> bool {
        matches!(
            (self, addr),
            (Self::V4, SocketAddr::V4(_)) | (Self::V6, SocketAddr::V6(_))
        )
    }
}

struct PendingDhtTxn {
    expected_from: SocketAddr,
    tx: mpsc::UnboundedSender<(SocketAddr, KrpcResponse)>,
}

#[derive(Default)]
struct PendingDhtTable {
    closed: bool,
    txns: HashMap<TransactionId, PendingDhtTxn>,
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct PendingBatchGuard {
    pending: Arc<StdMutex<PendingDhtTable>>,
    txns: Vec<TransactionId>,
}

impl Drop for PendingBatchGuard {
    fn drop(&mut self) {
        if self.txns.is_empty() {
            return;
        }
        let mut table = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for txn in &self.txns {
            table.txns.remove(txn);
        }
    }
}

struct DhtFamilySocket {
    socket: Arc<dyn ContainedUdpSocket>,
    pending: Arc<StdMutex<PendingDhtTable>>,
    closed: AtomicBool,
    _recv_task: AbortOnDrop,
}

impl DhtFamilySocket {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

/// A live DHT runner bound to a contained UDP socket.
pub struct DhtRunner {
    self_id: NodeId,
    binder: Arc<dyn NetworkBinder>,
    table: Arc<Mutex<RoutingTable>>,
    bootstrap: Arc<Mutex<Vec<SocketAddr>>>,
    bootstrap_specs: Vec<String>,
    port: u16,
    sockets: Arc<Mutex<HashMap<DhtAddressFamily, Arc<DhtFamilySocket>>>>,
    lookup_semaphore: Arc<Semaphore>,
}

impl DhtRunner {
    pub fn new(
        self_id: NodeId,
        binder: Arc<dyn NetworkBinder>,
        bootstrap: Vec<SocketAddr>,
        port: u16,
    ) -> Self {
        Self {
            self_id,
            binder,
            table: Arc::new(Mutex::new(RoutingTable::new(16))),
            bootstrap: Arc::new(Mutex::new(bootstrap)),
            bootstrap_specs: Vec::new(),
            port,
            sockets: Arc::new(Mutex::new(HashMap::new())),
            lookup_semaphore: Arc::new(Semaphore::new(DHT_MAX_CONCURRENT_LOOKUPS)),
        }
    }

    /// Attach raw bootstrap `host:port` specs so DHT can lazily re-resolve
    /// them through the binder if initial startup resolution returned empty.
    pub fn with_bootstrap_specs(mut self, specs: Vec<String>) -> Self {
        self.bootstrap_specs = specs;
        self
    }

    /// Derive a node id from a peer id seed.
    pub fn derive_from_peer_id(peer_id: &[u8; 20]) -> NodeId {
        NodeId::derive(peer_id)
    }

    /// Open the contained UDP socket. Returns an error in fail-closed mode.
    #[allow(dead_code)]
    pub async fn socket(&self) -> Result<Box<dyn ContainedUdpSocket>> {
        let first = self.bootstrap.lock().await.first().copied();
        self.socket_for(first).await
    }

    async fn socket_for(&self, remote: Option<SocketAddr>) -> Result<Box<dyn ContainedUdpSocket>> {
        self.binder.udp_socket_on(remote, self.port).await
    }

    async fn get_or_open_family_socket(
        &self,
        family: DhtAddressFamily,
        hint: SocketAddr,
    ) -> Result<Arc<DhtFamilySocket>> {
        let mut guard = self.sockets.lock().await;
        if let Some(existing) = guard.get(&family) {
            if !existing.is_closed() {
                return Ok(existing.clone());
            }
            guard.remove(&family);
        }

        let socket: Arc<dyn ContainedUdpSocket> = self.socket_for(Some(hint)).await?.into();
        let pending = Arc::new(StdMutex::new(PendingDhtTable::default()));
        let task_socket = socket.clone();
        let task_pending = pending.clone();
        let weak_sockets: Weak<Mutex<HashMap<DhtAddressFamily, Arc<DhtFamilySocket>>>> =
            Arc::downgrade(&self.sockets);

        let entry = Arc::new_cyclic(|weak_entry: &Weak<DhtFamilySocket>| {
            let weak_entry = weak_entry.clone();
            let recv_handle = tokio::spawn(async move {
                let mut buf = vec![0u8; 2048];
                while let Ok((from, n)) = task_socket.recv_from(&mut buf).await {
                    let Ok(resp) = dht::parse_response(&buf[..n]) else {
                        continue;
                    };
                    let sender = {
                        let mut table = task_pending.lock().unwrap_or_else(|e| e.into_inner());
                        match table.txns.get(&resp.txn) {
                            Some(pending_txn) if pending_txn.expected_from == from => {
                                table.txns.remove(&resp.txn).map(|p| p.tx)
                            }
                            _ => None,
                        }
                    };
                    if let Some(tx) = sender {
                        let _ = tx.send((from, resp));
                    }
                }
                if let Some(entry) = weak_entry.upgrade() {
                    entry.closed.store(true, Ordering::Release);
                }
                {
                    let mut table = task_pending.lock().unwrap_or_else(|e| e.into_inner());
                    table.closed = true;
                    table.txns.clear();
                }
                if let (Some(sockets), Some(entry)) = (weak_sockets.upgrade(), weak_entry.upgrade())
                {
                    let mut map = sockets.lock().await;
                    if map
                        .get(&family)
                        .is_some_and(|current| Arc::ptr_eq(current, &entry))
                    {
                        map.remove(&family);
                    }
                }
            });
            DhtFamilySocket {
                socket,
                pending,
                closed: AtomicBool::new(false),
                _recv_task: AbortOnDrop(recv_handle),
            }
        });

        guard.insert(family, entry.clone());
        Ok(entry)
    }

    async fn ensure_bootstrap_resolved(&self) -> Vec<SocketAddr> {
        {
            let guard = self.bootstrap.lock().await;
            if !guard.is_empty() {
                return guard.clone();
            }
        }
        if self.bootstrap_specs.is_empty() {
            return Vec::new();
        }
        let resolved =
            resolve_bootstrap_with_binder(self.binder.as_ref(), &self.bootstrap_specs).await;
        if !resolved.is_empty() {
            let mut guard = self.bootstrap.lock().await;
            if guard.is_empty() {
                *guard = resolved.clone();
            }
            return guard.clone();
        }
        Vec::new()
    }

    /// Bootstrap: ping each configured bootstrap node so it learns about us
    /// and we learn its id, inserting it into the routing table.
    #[allow(dead_code)]
    pub async fn bootstrap(&self) -> Result<()> {
        let bootstrap = self.ensure_bootstrap_resolved().await;
        for addr in bootstrap {
            let socket = self.socket_for(Some(addr)).await?;
            let txn = TransactionId::random();
            let q = build_ping(txn, self.self_id);
            let _ = socket.send_to(addr, &q).await;
            // Best-effort: read a response with a short timeout.
            let mut buf = vec![0u8; 2048];
            if let Ok(Ok((from, n))) =
                timeout(Duration::from_secs(3), socket.recv_from(&mut buf)).await
            {
                if let Ok(resp) = dht::parse_response(&buf[..n]) {
                    if let Some(id) = resp.sender_id {
                        self.table
                            .lock()
                            .await
                            .insert(dht::DhtNode { id, addr: from });
                    }
                }
            }
        }
        Ok(())
    }

    /// Iterative `get_peers` with basic reachability counters for diagnostics.
    pub async fn get_peers_with_stats(
        &self,
        info_hash: PeerInfoHash,
        max_rounds: usize,
    ) -> Result<DhtLookupResult> {
        self.get_peers_with_stats_with_deadline(
            info_hash,
            max_rounds,
            Instant::now() + DHT_DEFAULT_DEADLINE,
        )
        .await
    }

    /// Iterative `get_peers` bounded by an explicit wall-clock deadline so
    /// partial peers already discovered in earlier rounds are returned cleanly.
    pub async fn get_peers_with_stats_with_deadline(
        &self,
        info_hash: PeerInfoHash,
        max_rounds: usize,
        deadline: Instant,
    ) -> Result<DhtLookupResult> {
        let started = Instant::now();
        let remaining = deadline.saturating_duration_since(started);
        if remaining.is_zero() {
            return Ok(DhtLookupResult::default());
        }
        let Ok(permit) = timeout(remaining, self.lookup_semaphore.acquire()).await else {
            return Ok(DhtLookupResult::default());
        };
        let _permit =
            permit.map_err(|_| CoreError::Internal("DHT lookup semaphore closed".into()))?;

        let bootstrap = self.ensure_bootstrap_resolved().await;
        let target = NodeId::from_bytes(*info_hash.as_bytes());
        let mut hints = self.lookup_family_hints(target, &bootstrap).await;
        if hints.is_empty() && !bootstrap.is_empty() {
            for addr in &bootstrap {
                add_family_hint(&mut hints, *addr);
            }
        }
        let mut result = DhtLookupResult::default();
        let mut seen_peers: HashSet<PeerAddr> = HashSet::new();
        let mut attempted_families: HashSet<DhtAddressFamily> = HashSet::new();
        let mut opened_socket = false;
        let mut first_error = None;
        let mut index = 0usize;

        while index < hints.len() && Instant::now() < deadline {
            let hint = hints[index];
            index += 1;
            let family = DhtAddressFamily::for_addr(hint);
            if !attempted_families.insert(family) {
                continue;
            }

            let family_socket = match self.get_or_open_family_socket(family, hint).await {
                Ok(socket) => {
                    opened_socket = true;
                    socket
                }
                Err(e) => {
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                    continue;
                }
            };

            let allow_family_reserve = attempted_families.len() == 1;
            let (partial, deferred_hints) = self
                .get_peers_with_socket(
                    info_hash,
                    max_rounds,
                    family_socket,
                    family,
                    hint,
                    &bootstrap,
                    started,
                    deadline,
                    allow_family_reserve,
                )
                .await;
            result.queried_nodes += partial.queried_nodes;
            result.responding_nodes += partial.responding_nodes;
            for peer in partial.peers {
                if seen_peers.insert(peer) {
                    result.peers.push(peer);
                }
            }
            for hint in deferred_hints {
                add_family_hint(&mut hints, hint);
            }
        }

        if !opened_socket {
            if let Some(e) = first_error {
                return Err(e);
            }
        }

        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    async fn get_peers_with_socket(
        &self,
        info_hash: PeerInfoHash,
        max_rounds: usize,
        family_socket: Arc<DhtFamilySocket>,
        family: DhtAddressFamily,
        seed_hint: SocketAddr,
        bootstrap: &[SocketAddr],
        lookup_started: Instant,
        lookup_deadline: Instant,
        allow_family_reserve: bool,
    ) -> (DhtLookupResult, Vec<SocketAddr>) {
        let mut result = DhtLookupResult::default();
        let mut deferred_hints = Vec::new();
        let mut queried: HashSet<SocketAddr> = HashSet::new();
        let mut queued: HashSet<SocketAddr> = HashSet::new();
        let mut pending: Vec<DhtCandidate> = Vec::new();
        let target = NodeId::from_bytes(*info_hash.as_bytes());
        // Seed with closest known routing-table nodes first; only fall back to
        // bootstrap nodes when the routing table has fewer than DHT_ALPHA
        // candidates for this address family.
        {
            let table = self.table.lock().await;
            for n in table.closest(&target, 32) {
                if family.matches(n.addr) && queued.insert(n.addr) {
                    pending.push(DhtCandidate {
                        id: Some(n.id),
                        addr: n.addr,
                    });
                }
            }
        }
        if pending.len() < DHT_ALPHA {
            for addr in bootstrap.iter().copied() {
                if family.matches(addr) && queued.insert(addr) {
                    pending.push(DhtCandidate { id: None, addr });
                }
            }
            if family.matches(seed_hint) && queued.insert(seed_hint) {
                pending.push(DhtCandidate {
                    id: None,
                    addr: seed_hint,
                });
            }
        }

        let total_budget = lookup_deadline.saturating_duration_since(lookup_started);
        for round in 0..max_rounds.max(1) {
            let now = Instant::now();
            if now >= lookup_deadline
                || queried.len() >= DHT_MAX_QUERIES
                || result.peers.len() >= DHT_MAX_PEERS
            {
                break;
            }
            if allow_family_reserve
                && round >= 2
                && !deferred_hints.is_empty()
                && now >= lookup_started + total_budget.mul_f32(0.7)
            {
                break;
            }
            pending.retain(|candidate| !queried.contains(&candidate.addr));
            sort_candidates_by_distance(&mut pending, target);
            if pending.is_empty() {
                break;
            }

            let remaining_budget = DHT_MAX_QUERIES.saturating_sub(queried.len());
            let batch_len = pending.len().min(DHT_ALPHA).min(remaining_budget);
            let batch: Vec<DhtCandidate> = pending.drain(..batch_len).collect();
            let (resp_tx, mut resp_rx) = mpsc::unbounded_channel();
            let mut guard = PendingBatchGuard {
                pending: family_socket.pending.clone(),
                txns: Vec::new(),
            };
            let mut outstanding = 0usize;
            for candidate in batch {
                let addr = candidate.addr;
                if !queried.insert(addr) {
                    continue;
                }
                result.queried_nodes += 1;
                let txn = {
                    let mut table = family_socket
                        .pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if table.closed {
                        None
                    } else {
                        let txn = unique_transaction_id(&table.txns);
                        table.txns.insert(
                            txn,
                            PendingDhtTxn {
                                expected_from: addr,
                                tx: resp_tx.clone(),
                            },
                        );
                        Some(txn)
                    }
                };
                let Some(txn) = txn else {
                    let q = build_get_peers(TransactionId::random(), self.self_id, info_hash);
                    let _ = family_socket.socket.send_to(addr, &q).await;
                    continue;
                };
                let q = build_get_peers(txn, self.self_id, info_hash);
                if family_socket.socket.send_to(addr, &q).await.is_err() {
                    let mut table = family_socket
                        .pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    table.txns.remove(&txn);
                    continue;
                }
                guard.txns.push(txn);
                outstanding += 1;
            }
            drop(resp_tx);

            let round_deadline = (Instant::now() + DHT_QUERY_WINDOW).min(lookup_deadline);
            while outstanding > 0 {
                let remaining = round_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match timeout(remaining, resp_rx.recv()).await {
                    Ok(Some((from, resp))) => {
                        outstanding -= 1;
                        result.responding_nodes += 1;
                        self.handle_response(
                            from,
                            &resp,
                            &mut result.peers,
                            &mut pending,
                            &mut queued,
                            &mut deferred_hints,
                            family,
                        )
                        .await;
                        if result.peers.len() >= DHT_MAX_PEERS {
                            result.peers.truncate(DHT_MAX_PEERS);
                            break;
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            drop(guard);
        }
        (result, deferred_hints)
    }

    async fn lookup_family_hints(
        &self,
        target: NodeId,
        bootstrap: &[SocketAddr],
    ) -> Vec<SocketAddr> {
        let mut hints = Vec::new();
        for addr in bootstrap {
            add_family_hint(&mut hints, *addr);
        }
        let table = self.table.lock().await;
        for n in table.closest(&target, 64) {
            add_family_hint(&mut hints, n.addr);
        }
        hints
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_response(
        &self,
        from: SocketAddr,
        resp: &KrpcResponse,
        discovered: &mut Vec<PeerAddr>,
        pending: &mut Vec<DhtCandidate>,
        queued: &mut HashSet<SocketAddr>,
        deferred_hints: &mut Vec<SocketAddr>,
        family: DhtAddressFamily,
    ) {
        if let Some(id) = resp.sender_id {
            self.table
                .lock()
                .await
                .insert(dht::DhtNode { id, addr: from });
        }
        for p in &resp.peers {
            if !discovered.contains(p) {
                discovered.push(*p);
            }
        }
        for n in &resp.nodes {
            if !family.matches(n.addr) {
                add_family_hint(deferred_hints, n.addr);
            } else if queued.insert(n.addr) {
                pending.push(DhtCandidate {
                    id: Some(n.id),
                    addr: n.addr,
                });
            }
        }
    }

    /// Announce this peer for an info hash to the closest known nodes that
    /// previously returned a token. Best-effort.
    #[allow(dead_code)]
    pub async fn announce_peer(
        &self,
        info_hash: PeerInfoHash,
        port: u16,
        tokens: &[(SocketAddr, Vec<u8>)],
    ) -> Result<()> {
        for (addr, token) in tokens {
            let socket = self.socket_for(Some(*addr)).await?;
            let txn = TransactionId::random();
            let q = dht::build_announce_peer(txn, self.self_id, info_hash, port, token.clone());
            let _ = socket.send_to(*addr, &q).await;
            let mut buf = vec![0u8; 2048];
            let _ = timeout(Duration::from_secs(3), socket.recv_from(&mut buf)).await;
        }
        Ok(())
    }

    /// Number of known nodes in the routing table (for API/UI status).
    #[allow(dead_code)]
    pub async fn node_count(&self) -> usize {
        self.table.lock().await.len()
    }
}

/// Resolve configured bootstrap node strings ("host:port") to SocketAddrs.
#[cfg(test)]
pub fn resolve_bootstrap(specs: &[String]) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for s in specs {
        if let Ok(addr) = s.parse::<SocketAddr>() {
            out.push(addr);
            continue;
        }
        if let Some((host, port)) = s.rsplit_once(':') {
            if let Ok(port) = port.parse::<u16>() {
                if let Ok(mut iter) = std::net::ToSocketAddrs::to_socket_addrs(&(host, port)) {
                    if let Some(addr) = iter.next() {
                        out.push(addr);
                    }
                }
            }
        }
    }
    out
}

/// Resolve configured bootstrap node strings through the containment binder.
/// IP literals are accepted directly; hostnames must pass the binder's DNS
/// policy so DHT bootstrap cannot resolve outside fail-closed containment.
pub async fn resolve_bootstrap_with_binder(
    binder: &dyn NetworkBinder,
    specs: &[String],
) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for s in specs {
        if let Ok(addr) = s.parse::<SocketAddr>() {
            out.push(addr);
            continue;
        }
        if let Some((host, port)) = s.rsplit_once(':') {
            if let Ok(port) = port.parse::<u16>() {
                if let Ok(addr) = binder.resolve_host(host, port).await {
                    out.push(addr);
                }
            }
        }
    }
    out
}

fn sort_candidates_by_distance(candidates: &mut [DhtCandidate], target: NodeId) {
    candidates.sort_by_key(|candidate| {
        candidate
            .id
            .map(|id| id.distance(&target))
            .unwrap_or([0u8; 20])
    });
}

fn add_family_hint(hints: &mut Vec<SocketAddr>, addr: SocketAddr) {
    let family = DhtAddressFamily::for_addr(addr);
    if !hints
        .iter()
        .any(|existing| DhtAddressFamily::for_addr(*existing) == family)
    {
        hints.push(addr);
    }
}

fn unique_transaction_id<V>(transactions: &HashMap<TransactionId, V>) -> TransactionId {
    loop {
        let txn = TransactionId::random();
        if !transactions.contains_key(&txn) {
            return txn;
        }
    }
}

#[cfg(test)]
mod utp_transport_tests {
    use super::*;
    use swarmotter_core::net::binder::BlockedBinder;
    use swarmotter_core::utp::UtpConnection;

    /// Fail-closed containment blocks uTP: connecting over a `BlockedBinder`
    /// must surface `NetworkBlocked` (the contained UDP socket is refused),
    /// proving uTP cannot bypass the network path.
    #[tokio::test]
    async fn utp_transport_fail_closed_blocks_connect() {
        let binder = Arc::new(BlockedBinder);
        match UtpConnection::connect(binder.as_ref(), "127.0.0.1:9".parse().unwrap()).await {
            Ok(_) => panic!("expected fail-closed to block uTP connect"),
            Err(e) => assert!(e.is_network_blocked()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use swarmotter_core::net::binder::LoopbackBinder;
    use swarmotter_core::peer::PeerAddr;

    use swarmotter_core::error::CoreError;

    struct CountingBootstrapUdpSocket {
        send_count: Arc<AtomicUsize>,
        last_target: Arc<Mutex<Option<SocketAddr>>>,
    }

    #[async_trait::async_trait]
    impl swarmotter_core::net::ContainedUdpSocket for CountingBootstrapUdpSocket {
        async fn send_to(&self, addr: SocketAddr, _data: &[u8]) -> Result<()> {
            self.send_count.fetch_add(1, Ordering::SeqCst);
            let mut last_target = self
                .last_target
                .lock()
                .map_err(|_| CoreError::Internal("failed to record bootstrap target".into()))?;
            *last_target = Some(addr);
            Err(CoreError::Internal(
                "bootstrap query intentionally not sent".into(),
            ))
        }

        async fn recv_from(&self, _buf: &mut [u8]) -> Result<(SocketAddr, usize)> {
            Err(CoreError::Internal("no response".into()))
        }

        fn local_addr(&self) -> Result<SocketAddr> {
            Ok(SocketAddr::from(([127, 0, 0, 1], 0)))
        }
    }

    #[derive(Clone)]
    struct CountingBootstrapBinder {
        send_count: Arc<AtomicUsize>,
        last_target: Arc<Mutex<Option<SocketAddr>>>,
    }

    impl CountingBootstrapBinder {
        fn new() -> Self {
            Self {
                send_count: Arc::new(AtomicUsize::new(0)),
                last_target: Arc::new(Mutex::new(None)),
            }
        }
    }

    #[async_trait::async_trait]
    impl swarmotter_core::net::NetworkBinder for CountingBootstrapBinder {
        async fn connect_peer(&self, _addr: SocketAddr) -> Result<tokio::net::TcpStream> {
            Err(CoreError::Internal("unsupported in test binder".into()))
        }

        async fn http_get(&self, _url: &str) -> Result<swarmotter_core::net::HttpResponse> {
            Err(CoreError::Internal("unsupported in test binder".into()))
        }

        async fn http_get_range(
            &self,
            _url: &str,
            _start: u64,
            _end_exclusive: u64,
        ) -> Result<swarmotter_core::net::HttpResponse> {
            Err(CoreError::Internal("unsupported in test binder".into()))
        }

        async fn resolve_host(&self, _host: &str, _port: u16) -> Result<SocketAddr> {
            Err(CoreError::Internal("unsupported in test binder".into()))
        }

        async fn udp_socket(&self) -> Result<Box<dyn swarmotter_core::net::ContainedUdpSocket>> {
            Ok(Box::new(CountingBootstrapUdpSocket {
                send_count: self.send_count.clone(),
                last_target: self.last_target.clone(),
            }))
        }

        async fn udp_socket_on(
            &self,
            _remote: Option<SocketAddr>,
            _local_port: u16,
        ) -> Result<Box<dyn swarmotter_core::net::ContainedUdpSocket>> {
            self.udp_socket().await
        }

        async fn bind_peer_listener(
            &self,
            _port: u16,
        ) -> Result<Box<dyn swarmotter_core::net::PeerListener>> {
            Err(CoreError::Internal("unsupported in test binder".into()))
        }

        fn traffic_allowed(&self) -> bool {
            true
        }
    }

    fn write_bstr(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(bytes.len().to_string().as_bytes());
        out.push(b':');
        out.extend_from_slice(bytes);
    }

    fn txn_from_query(buf: &[u8]) -> Vec<u8> {
        swarmotter_core::bencode::decode(buf)
            .ok()
            .and_then(|root| {
                root.as_dict()
                    .and_then(|d| d.iter().find(|(k, _)| k == b"t"))
                    .and_then(|(_, v)| v.as_str())
                    .map(Vec::from)
            })
            .unwrap_or_else(|| vec![0, 0])
    }

    fn response_start(responder_id: [u8; 20]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(b'd');
        write_bstr(&mut out, b"r");
        out.push(b'd');
        write_bstr(&mut out, b"id");
        write_bstr(&mut out, &responder_id);
        out
    }

    fn response_finish(out: &mut Vec<u8>, txn: &[u8]) {
        out.push(b'e');
        write_bstr(out, b"t");
        write_bstr(out, txn);
        write_bstr(out, b"y");
        write_bstr(out, b"r");
        out.push(b'e');
    }

    /// A minimal local DHT node that responds to get_peers with a peer and a
    /// node, exercising the contained UDP path over loopback.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dht_get_peers_discovers_peer_from_local_node() {
        // Local "DHT node" UDP socket.
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let node_addr = sock.local_addr().unwrap();
        let info_hash = PeerInfoHash::from_bytes([0xab; 20]);
        let info_hash_for_task = info_hash;
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let (_n, peer) = sock.recv_from(&mut buf).await.unwrap();
            // Build a get_peers response with one peer (1.2.3.4:6881) and one
            // node, plus a token.
            let mut out = Vec::new();
            out.push(b'd');
            // Copy the transaction id from the request.
            let txn = &buf[3..5]; // after "2:t" prefix in our encoding
                                  // Find the transaction id value robustly: re-decode.
            if let Ok(root) = swarmotter_core::bencode::decode(&buf[.._n]) {
                if let Some(t) = root
                    .as_dict()
                    .and_then(|d| d.iter().find(|(k, _)| k == b"t"))
                    .and_then(|(_, v)| v.as_str())
                {
                    out.extend_from_slice(b"1:t");
                    out.extend_from_slice(format!("{}:", t.len()).as_bytes());
                    out.extend_from_slice(t);
                }
            } else {
                let _ = txn;
            }
            out.extend_from_slice(b"1:y1:r1:rd");
            out.extend_from_slice(b"2:id20:");
            out.extend_from_slice(&[9u8; 20]);
            out.extend_from_slice(b"5:token3:tok");
            // values list with one compact peer.
            out.extend_from_slice(b"6:valuesl6:");
            out.extend_from_slice(&[1, 2, 3, 4, 0x1a, 0xe1]);
            out.extend_from_slice(b"e");
            // nodes with one compact node.
            out.extend_from_slice(b"5:nodes26:");
            let mut node = Vec::new();
            node.extend_from_slice(&[8u8; 20]);
            node.extend_from_slice(&[127, 0, 0, 1, 0x1a, 0xe3]);
            out.extend_from_slice(&node);
            out.extend_from_slice(b"ee");
            sock.send_to(&out, peer).await.unwrap();
            let _ = info_hash_for_task;
        });

        let binder = Arc::new(LoopbackBinder);
        let runner = DhtRunner::new(NodeId::random(), binder, vec![node_addr], 0);
        let peers = runner
            .get_peers_with_stats(info_hash, 2)
            .await
            .unwrap()
            .peers;
        assert!(!peers.is_empty(), "should have discovered a peer");
        assert_eq!(peers[0].port, 6881);
        assert_eq!(peers[0].ip.to_string(), "1.2.3.4");
        task.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dht_get_peers_follows_nodes6_from_ipv4_response() {
        let v4_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let v4_addr = v4_sock.local_addr().unwrap();
        let Ok(v6_sock) = tokio::net::UdpSocket::bind("[::1]:0").await else {
            return;
        };
        let v6_addr = v6_sock.local_addr().unwrap();
        let info_hash = PeerInfoHash::from_bytes([0xcd; 20]);

        let v4_task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let (n, peer) = v4_sock.recv_from(&mut buf).await.unwrap();
            let txn = txn_from_query(&buf[..n]);
            let mut out = response_start([9u8; 20]);
            write_bstr(&mut out, b"nodes6");
            let mut node = Vec::new();
            node.extend_from_slice(&[8u8; 20]);
            if let SocketAddr::V6(addr) = v6_addr {
                node.extend_from_slice(&addr.ip().octets());
                node.extend_from_slice(&addr.port().to_be_bytes());
            }
            write_bstr(&mut out, &node);
            response_finish(&mut out, &txn);
            v4_sock.send_to(&out, peer).await.unwrap();
        });

        let v6_task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let (n, peer) = v6_sock.recv_from(&mut buf).await.unwrap();
            let txn = txn_from_query(&buf[..n]);
            let mut out = response_start([8u8; 20]);
            write_bstr(&mut out, b"values");
            out.push(b'l');
            let mut compact_peer = Vec::new();
            compact_peer.extend_from_slice(&std::net::Ipv6Addr::LOCALHOST.octets());
            compact_peer.extend_from_slice(&6881u16.to_be_bytes());
            write_bstr(&mut out, &compact_peer);
            out.push(b'e');
            response_finish(&mut out, &txn);
            v6_sock.send_to(&out, peer).await.unwrap();
        });

        let binder = Arc::new(LoopbackBinder);
        let runner = DhtRunner::new(NodeId::random(), binder, vec![v4_addr], 0);
        let peers = runner
            .get_peers_with_stats(info_hash, 4)
            .await
            .unwrap()
            .peers;

        assert!(peers
            .iter()
            .any(|peer| peer.ip.is_ipv6() && peer.port == 6881));
        v4_task.await.unwrap();
        v6_task.await.unwrap();
    }

    #[tokio::test]
    async fn dht_fail_closed_blocks_socket() {
        let binder = Arc::new(swarmotter_core::net::binder::BlockedBinder);
        let runner = DhtRunner::new(NodeId::random(), binder, vec![], 0);
        match runner.socket().await {
            Ok(_) => panic!("expected fail-closed to block DHT socket"),
            Err(e) => assert!(e.is_network_blocked()),
        }
    }

    #[tokio::test]
    async fn dht_socket_uses_configured_port() {
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let binder = Arc::new(LoopbackBinder);
        let runner = DhtRunner::new(NodeId::random(), binder, vec![], port);
        let socket = runner.socket().await.unwrap();

        assert_eq!(socket.local_addr().unwrap().port(), port);
    }

    #[test]
    fn resolve_bootstrap_parses_addrs() {
        let specs = vec!["127.0.0.1:6881".to_string(), "1.2.3.4:6882".to_string()];
        let addrs = resolve_bootstrap(&specs);
        assert_eq!(addrs.len(), 2);
        assert_eq!(addrs[0].port(), 6881);
    }

    #[test]
    fn resolve_bootstrap_skips_invalid() {
        let addrs = resolve_bootstrap(&["not-an-addr".to_string()]);
        assert!(addrs.is_empty());
    }

    #[test]
    fn node_count_starts_empty() {
        let binder: Arc<dyn NetworkBinder> = Arc::new(LoopbackBinder);
        let runner = DhtRunner::new(NodeId::random(), binder, vec![], 0);
        let _ = PeerAddr::from_socket_addr("127.0.0.1:1".parse().unwrap());
        // node_count is async; assert via a minimal runtime.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let count = rt.block_on(runner.node_count());
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn dht_get_peers_queries_bootstrap_on_empty_routing_table() {
        let binder = CountingBootstrapBinder::new();
        let bootstrap_addr = "127.0.0.1:6881".parse().unwrap();
        let runner = DhtRunner::new(
            NodeId::random(),
            Arc::new(binder.clone()),
            vec![bootstrap_addr],
            0,
        );
        let result = runner
            .get_peers_with_stats(PeerInfoHash::from_bytes([0xaa; 20]), 1)
            .await
            .unwrap();

        assert_eq!(
            result.queried_nodes, 1,
            "expected a bootstrap query attempt"
        );
        assert_eq!(binder.send_count.load(Ordering::SeqCst), 1);
        assert_eq!(*binder.last_target.lock().unwrap(), Some(bootstrap_addr));
        assert_eq!(result.responding_nodes, 0);
        assert!(result.peers.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dht_concurrent_lookups_multiplex_without_serializing() {
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let node_addr = sock.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            for idx in 0..8u8 {
                let (n, peer) = sock.recv_from(&mut buf).await.unwrap();
                let txn = txn_from_query(&buf[..n]);
                let mut out = response_start([idx + 1; 20]);
                write_bstr(&mut out, b"values");
                out.push(b'l');
                let mut compact_peer = Vec::new();
                compact_peer.extend_from_slice(&[10, 0, 0, idx + 1]);
                compact_peer.extend_from_slice(&(6881u16 + u16::from(idx)).to_be_bytes());
                write_bstr(&mut out, &compact_peer);
                out.push(b'e');
                response_finish(&mut out, &txn);
                sock.send_to(&out, peer).await.unwrap();
            }
        });

        let binder = Arc::new(LoopbackBinder);
        let runner = Arc::new(DhtRunner::new(NodeId::random(), binder, vec![node_addr], 0));
        let mut handles = Vec::new();
        for idx in 0..8u8 {
            let r = runner.clone();
            handles.push(tokio::spawn(async move {
                r.get_peers_with_stats(PeerInfoHash::from_bytes([idx + 1; 20]), 1)
                    .await
                    .unwrap()
            }));
        }
        let started = Instant::now();
        for handle in handles {
            let res = handle.await.unwrap();
            assert_eq!(res.peers.len(), 1);
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "concurrent lookups should share the multiplexed socket without serializing"
        );
        task.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dht_deadline_returns_partial_peers_already_discovered() {
        let fast_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let fast_addr = fast_sock.local_addr().unwrap();
        let silent_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent_addr = silent_sock.local_addr().unwrap();

        let task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let (n, peer) = fast_sock.recv_from(&mut buf).await.unwrap();
            let txn = txn_from_query(&buf[..n]);
            let mut out = response_start([9u8; 20]);
            write_bstr(&mut out, b"values");
            out.push(b'l');
            write_bstr(&mut out, &[1, 2, 3, 4, 0x1a, 0xe1]);
            out.push(b'e');
            write_bstr(&mut out, b"nodes");
            let mut node = Vec::new();
            node.extend_from_slice(&[8u8; 20]);
            if let SocketAddr::V4(v4) = silent_addr {
                node.extend_from_slice(&v4.ip().octets());
                node.extend_from_slice(&v4.port().to_be_bytes());
            }
            write_bstr(&mut out, &node);
            response_finish(&mut out, &txn);
            fast_sock.send_to(&out, peer).await.unwrap();
        });

        let binder = Arc::new(LoopbackBinder);
        let runner = DhtRunner::new(NodeId::random(), binder, vec![fast_addr], 0);
        let res = runner
            .get_peers_with_stats_with_deadline(
                PeerInfoHash::from_bytes([0x55; 20]),
                6,
                Instant::now() + Duration::from_millis(250),
            )
            .await
            .unwrap();

        assert_eq!(res.peers.len(), 1);
        assert_eq!(res.peers[0].ip.to_string(), "1.2.3.4");
        task.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dht_lazily_resolves_bootstrap_specs_when_initial_bootstrap_empty() {
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let node_addr = sock.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let (n, peer) = sock.recv_from(&mut buf).await.unwrap();
            let txn = txn_from_query(&buf[..n]);
            let mut out = response_start([7u8; 20]);
            write_bstr(&mut out, b"values");
            out.push(b'l');
            write_bstr(&mut out, &[9, 8, 7, 6, 0x1a, 0xe1]);
            out.push(b'e');
            response_finish(&mut out, &txn);
            sock.send_to(&out, peer).await.unwrap();
        });

        let binder = Arc::new(LoopbackBinder);
        let runner = DhtRunner::new(NodeId::random(), binder, vec![], 0)
            .with_bootstrap_specs(vec![node_addr.to_string()]);
        let res = runner
            .get_peers_with_stats(PeerInfoHash::from_bytes([0x77; 20]), 1)
            .await
            .unwrap();

        assert_eq!(res.peers.len(), 1);
        assert_eq!(res.peers[0].ip.to_string(), "9.8.7.6");
        task.await.unwrap();
    }
}
