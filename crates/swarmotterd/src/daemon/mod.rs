// SPDX-License-Identifier: Apache-2.0

//! Daemon runtime state implementing the API's `DaemonOps` trait.
//!
//! The runtime holds torrents, configuration, network health, and watch-
//! folder state. Torrent operations enforce network containment: in strict
//! fail-closed mode, torrent data-plane activity is blocked when the
//! configured path is unavailable, and torrents enter a `network_blocked`
//! state. The control plane (API/Web UI) remains available independently.

mod construction;
mod containment;
pub(crate) mod diagnostics;
mod library_query;
mod lifecycle;
mod persistence;
mod reliability;
pub use reliability::Watchdog;
#[path = "creation.rs"]
mod creation_runtime;
mod policy_runtime;
mod port_mapping;
mod port_test;
mod provenance;
#[path = "rss.rs"]
mod rss_runtime;
mod scheduler;
mod seeding;
mod session;
mod settings;
mod storage_controls;
mod tracker_ops;
mod trash;
#[path = "watch.rs"]
mod watch_runtime;

use diagnostics::*;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::{Mutex, RwLock};
use tokio::task::JoinHandle;

use serde_json::json;
use swarmotter_api::handlers::events::{Event, EventBroker};
use swarmotter_api::state::{AddTorrentOptions, DaemonOps};
use swarmotter_core::autopilot::{AutopilotAnalyzer, AutopilotConfig, AutopilotMode};
use swarmotter_core::config::Config;
use swarmotter_core::error::{CoreError, Result};
use swarmotter_core::hash::{InfoHash, TorrentKey};
use swarmotter_core::magnet::Magnet;
use swarmotter_core::meta;
use swarmotter_core::models::health::{HealthCalculator, HealthInput};
use swarmotter_core::models::network::{
    NetworkContainmentMode, NetworkContainmentStatus, NetworkHealth,
};
use swarmotter_core::models::peer::{EnginePeerHealth, Peer};
use swarmotter_core::models::stats::{
    AutopilotActionKind, AutopilotDecision, AutopilotInput, GlobalStats, PeerSchedulerDiagnostics,
    SchedulerDiagnostics, TorrentDiagnostics,
};
use swarmotter_core::models::storage::{
    StorageDiagnostics, StorageRootDiagnostics, StorageRootRole,
};
use swarmotter_core::models::torrent::{
    FilePriority, PauseReason, SeedingStatus, TorrentFile, TorrentState, TorrentSummary,
};
use swarmotter_core::models::tracker::{
    TrackerId, TrackerInfo, TrackerKind, TrackerScrapeStatus, TrackerStatus,
};
use swarmotter_core::models::{
    ConfigUpdateResult, DiagnosticLevel, DoctorCheck, DoctorReport, LogSnapshot,
    NetworkDiagnostics, NetworkInterfaceDiagnostic, NetworkPathCheck, ResetResult,
    WatchFolderStatus, WatchStatus,
};
use swarmotter_core::net::{self, InterfaceProbe, NetworkBinder, OsInterfaceProbe};
use swarmotter_core::queue::QueueState;
use swarmotter_core::ratio::{self, SeedDecision, TorrentAccounting};
use swarmotter_core::torrent::{ContainmentRecoveryIntent, Torrent, TorrentRegistry};
use swarmotter_core::tracker::{self, AnnounceEvent, AnnounceRequest};
use swarmotter_core::udp_tracker;
use swarmotter_core::watch;

use crate::containment_gate::ContainmentGate;
use crate::engine::{EngineCommand, EngineState, SharedPeerWorkerLimit, TorrentEngine};
use crate::netbinder::ContainedBinder;
use crate::peer_permits::{
    PeerPermitPool, PeerPermitSnapshot, PeerSessionBudget, DEFAULT_PER_TORRENT_PEER_LIMIT,
};
use crate::seeder::{DownloaderServeRegistry, SeedRegistration, SeedRegistry, SeederHub};
use storage_controls::{
    is_storage_work_cancelled, storage_root_admission_for_path, storage_work_cancelled_error,
    ExplicitRecheckOperation, StorageAdmissionController, StorageAdmissionPlan,
    StorageMetricRegistry, StorageRecheckController, StorageRootAdmission, StorageWorkCancellation,
};

const PEER_DIAGNOSTIC_RECENT_WINDOW: Duration = Duration::from_secs(30);
const QUEUE_RECONCILE_DEBOUNCE: Duration = Duration::from_millis(25);
const AUTOPILOT_INTERVAL: Duration = Duration::from_secs(10);
const AUTOPILOT_ACTION_COOLDOWN: Duration = Duration::from_secs(60);
const AUTOPILOT_QUEUE_RELEASE_RETRY_DELAY: Duration = Duration::from_secs(60);
const ENGINE_INCOMPLETE_RETRY_DELAY: Duration = Duration::from_secs(60);
const MAX_ENGINE_RETRY_DELAY: Duration = Duration::from_secs(900);
const AUTOPILOT_STATE_LOCK_TIMEOUT: Duration = Duration::from_millis(250);
const MAGNET_METADATA_NO_PEERS_RETRY_DELAY: Duration = Duration::from_secs(60);
const MAGNET_METADATA_NO_PEERS_RETRY_MESSAGE: &str =
    "magnet metadata fetch: no peers discovered; will retry";
const MAGNET_METADATA_CANDIDATES_FAILED_RETRY_MESSAGE: &str =
    "magnet metadata fetch: discovered peers did not supply metadata; will retry";
const DAEMON_WRITABLE_HANDLE_BUDGET: usize = 256;
const STALE_ACTIVE_RECOVERY_MESSAGE: &str =
    "active torrent had no running engine; queued for lifecycle recovery";
const STALE_INACTIVE_ENGINE_RECOVERY_MESSAGE: &str =
    "queued torrent had stale engine bookkeeping; queued for lifecycle recovery";
static CONFIG_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
struct PeerPermitConfiguration {
    global: Arc<PeerPermitPool>,
    per_torrent: HashMap<TorrentKey, Arc<PeerPermitPool>>,
}

#[cfg(test)]
type AsyncTestPause = Arc<
    Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
>;

#[derive(Debug, Clone)]
struct WatchObservation {
    fingerprint: watch::FileFingerprint,
    stable_scans: usize,
    processed_fingerprint: Option<watch::FileFingerprint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TorrentAddMutationOutcome {
    Inserted {
        hash: TorrentKey,
        state: TorrentState,
    },
    Duplicate {
        hash: TorrentKey,
    },
}

enum WatchReadOutcome {
    Stable(Vec<u8>),
    Changed(watch::FileFingerprint),
}

#[derive(Debug, Clone, Default)]
struct LivePeerWorkSnapshot {
    downloads: Vec<LiveTorrentTaskSnapshot>,
    seeders: Vec<LiveTorrentTaskSnapshot>,
}

impl LivePeerWorkSnapshot {
    fn is_empty(&self) -> bool {
        self.downloads.is_empty() && self.seeders.is_empty()
    }
}

#[derive(Debug, Clone)]
struct LiveTorrentTaskSnapshot {
    key: TorrentKey,
    state: TorrentState,
    seeding_status: SeedingStatus,
    error: Option<String>,
    containment_recovery_intent: Option<ContainmentRecoveryIntent>,
}

struct RecoveredSeederStart {
    meta: std::sync::Arc<meta::TorrentMeta>,
    active_dir: String,
    complete_dir: String,
    state: Arc<Mutex<EngineState>>,
}

impl LiveTorrentTaskSnapshot {
    fn from_torrent(key: TorrentKey, torrent: &Torrent) -> Self {
        Self {
            key,
            state: torrent.state,
            seeding_status: torrent.seeding_status,
            error: torrent.error.clone(),
            containment_recovery_intent: torrent.containment_recovery_intent,
        }
    }
}

#[derive(Debug, Clone)]
enum ConfigFileSnapshot {
    Missing,
    Bytes(Vec<u8>),
}

type RssStoreCache = Arc<RwLock<Option<(PathBuf, Arc<crate::rss_store::RssStore>)>>>;

#[derive(Clone)]
pub struct DaemonRuntime {
    pub registry: Arc<Mutex<TorrentRegistry>>,
    library_queries: Arc<Mutex<library_query::LibraryQueries>>,
    pub config: Arc<RwLock<Config>>,
    /// One compiled immutable peer-admission policy shared by every active
    /// engine, magnet metadata fetch, and inbound listener generation.
    peer_filter: Arc<RwLock<Arc<swarmotter_core::peer_filter::PeerFilter>>>,
    /// Runtime-only cached, opt-in listen-port reachability diagnostics. It is
    /// deliberately separate from containment health and port mapping.
    port_test: port_test::PortTestRuntime,
    /// Process-local, opt-in UPnP/NAT-PMP lifecycle state. Every mapping
    /// request retains the binder generation that created it, so teardown
    /// cannot silently migrate to a different network path.
    port_mapping: Arc<port_mapping::PortMappingRuntime>,
    pub network_health: Arc<RwLock<NetworkHealth>>,
    pub watch_imports: Arc<Mutex<VecDeque<watch::ImportResult>>>,
    watch_observations: Arc<Mutex<HashMap<watch::ObservationKey, WatchObservation>>>,
    /// Prevents the background loop and manual scan endpoint from processing
    /// the same eligible fingerprint concurrently.
    watch_scan_lock: Arc<Mutex<()>>,
    /// Lazily initialized shared RSS history database. The path is derived
    /// from the active state file (or `rss.history_file`) and re-resolved when
    /// configuration changes it.
    rss_store: RssStoreCache,
    /// Serializes overlapping polls for one subscription while allowing
    /// unrelated feeds to poll under the configured concurrency bound.
    rss_poll_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// Subscription ids with a poll currently in flight.
    rss_polls_in_progress: Arc<RwLock<HashSet<String>>>,
    /// Global intake serialization keeps simultaneous cross-feed offers from
    /// racing duplicate detection; the library add transaction remains the
    /// final authority.
    rss_import_lock: Arc<Mutex<()>>,
    /// Library changes captured before persistence and written to the main
    /// database outbox in the same transaction as the library state.
    rss_pending_events: Arc<Mutex<Vec<crate::rss_store::PendingLibraryEvent>>>,
    config_path: Option<PathBuf>,
    config_write_lock: Arc<Mutex<()>>,
    /// Serializes engine construction with data-plane configuration swaps.
    /// The guard spans binder creation and task bookkeeping so no task can be
    /// born under a policy that is being replaced.
    data_plane_transition_lock: Arc<Mutex<()>>,
    log_file_path: Option<PathBuf>,
    state_path: Option<PathBuf>,
    state_write_lock: Arc<Mutex<()>>,
    /// Per-torrent durable-content fingerprints of the last persisted
    /// generation, used to make progress persistence proportional to actual
    /// changes instead of rewriting the whole library. See ADR-0073.
    durable_fingerprints: Arc<Mutex<HashMap<TorrentKey, u64>>>,
    /// Memoized full metadata fingerprints keyed by cheap metadata identity.
    meta_fingerprints: Arc<Mutex<HashMap<TorrentKey, (u64, u64)>>>,
    /// Fingerprint of the durable queue document at the last save.
    durable_queue_fingerprint: Arc<Mutex<u64>>,
    /// Whether the durable state file is a SQLite generation that supports
    /// changed-record saves; legacy JSON state requires full saves until a
    /// successful migration save has run.
    incremental_persistence_ready: Arc<std::sync::atomic::AtomicBool>,
    /// Runtime-local count of changed-record saves. A
    /// process-global counter cannot be used by tests because other tests in
    /// the same process legitimately perform changed-record saves.
    changed_record_saves: Arc<std::sync::atomic::AtomicU64>,
    /// Test-local count of records successfully committed by changed-record saves.
    #[cfg(test)]
    changed_records_written: Arc<std::sync::atomic::AtomicU64>,
    storage_ownership_lock: Arc<Mutex<()>>,
    /// Root-scoped active-engine reservations and shared write pressure
    /// limiters. These are local-storage controls only.
    storage_admissions: StorageAdmissionController,
    /// Shared actual local-I/O accounting for storage diagnostics. This is
    /// observational and cannot alter admission or payload correctness.
    storage_metrics: StorageMetricRegistry,
    /// Root-scoped full-recheck permits. The RAII permit releases correctly if
    /// an API request is cancelled.
    storage_rechecks: StorageRecheckController,
    /// Cancellation signals for daemon-managed engine storage waits and
    /// startup verification. Lifecycle operations signal these before asking
    /// the engine to stop, so a saturated root cannot block command polling.
    engine_storage_cancellations: Arc<Mutex<HashMap<TorrentKey, StorageWorkCancellation>>>,
    /// Explicit API rechecks have no engine task while their disk work runs.
    /// Track them separately so move/pause/stop can cancel and await cleanup.
    explicit_rechecks: Arc<Mutex<HashMap<TorrentKey, ExplicitRecheckOperation>>>,
    engine_states: Arc<RwLock<HashMap<TorrentKey, Arc<Mutex<EngineState>>>>>,
    engine_cmds: Arc<Mutex<HashMap<TorrentKey, tokio::sync::mpsc::Sender<EngineCommand>>>>,
    /// Coalesced distribution of the configured per-torrent peer worker
    /// limit. Scheduler ticks update this lock-free state instead of
    /// submitting a per-engine command per tick. See ADR-0071.
    shared_peer_limit: Arc<SharedPeerWorkerLimit>,
    /// Active downloading torrents eligible for inbound verified-piece
    /// serving through the shared contained listener. See ADR-0075.
    downloader_serves: DownloaderServeRegistry,
    /// Shutdown signals matching each registered downloader serve context.
    downloader_serve_shutdowns: Arc<Mutex<HashMap<TorrentKey, tokio::sync::watch::Sender<bool>>>>,
    engine_handles: Arc<RwLock<HashMap<TorrentKey, JoinHandle<()>>>>,
    seeder_shutdowns: Arc<Mutex<HashMap<TorrentKey, tokio::sync::watch::Sender<bool>>>>,
    seeder_registry: SeedRegistry,
    /// Serializes the live registry with coarse/fine lifecycle transitions.
    seeder_lifecycle_lock: Arc<Mutex<()>>,
    seeder_listener_addr: Arc<Mutex<Option<std::net::SocketAddr>>>,
    seeder_listener_shutdown: Arc<Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
    seeder_listener_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    /// Per-torrent tracker announce sidecars. The TCP listener itself is
    /// process-wide and stored in `seeder_listener_handle`.
    seeder_handles: Arc<Mutex<HashMap<TorrentKey, JoinHandle<()>>>>,
    /// Runtime-owned process-wide peer budget plus retained per-torrent
    /// budgets shared by inbound, metadata, serial, parallel, endgame, TCP,
    /// and uTP sessions. See ADR-0053.
    peer_permit_pool: Arc<RwLock<Arc<PeerPermitPool>>>,
    torrent_peer_permit_pools: Arc<RwLock<HashMap<TorrentKey, Arc<PeerPermitPool>>>>,
    peer_sessions_denied: Arc<AtomicU64>,
    /// Last committed selfish-completion policy. Provisional configuration
    /// reconstruction must not perform irreversible removals before a full
    /// replacement is durably committed.
    selfish_completion_enabled: Arc<AtomicBool>,
    /// Deterministic post-teardown failure injection for transactional
    /// reconstruction tests. Production builds never include this hook.
    #[cfg(test)]
    peer_reconfiguration_fail_after_teardown: Arc<AtomicBool>,
    /// Deterministic failure after successful provisional reconstruction but
    /// before the candidate full configuration is persisted.
    #[cfg(test)]
    peer_reconfiguration_fail_persistence: Arc<AtomicBool>,
    /// Test-only pause immediately before candidate reconstruction while the
    /// transition lock is still owned.
    #[cfg(test)]
    peer_reconfiguration_pause: AsyncTestPause,
    #[cfg(test)]
    peer_reconfiguration_persistence_pause: AsyncTestPause,
    /// Deterministic shared-add persistence failure injection.
    #[cfg(test)]
    add_mutation_fail_persistence: Arc<AtomicBool>,
    /// Deterministic one-shot state-save failure injection used by
    /// transactional rollback tests (for example trash and reset).
    #[cfg(test)]
    fail_next_state_persist: Arc<AtomicBool>,
    /// Deterministic rollback conflict for trash retention tests.
    #[cfg(test)]
    trash_rollback_conflict: Arc<AtomicBool>,
    /// Deterministic pause between bounded watch read and metadata recheck.
    #[cfg(test)]
    watch_after_read_pause: AsyncTestPause,
    /// Deterministic pause while an engine owns the transition lock immediately
    /// before it resolves a storage-root admission.
    #[cfg(test)]
    storage_admission_pause: AsyncTestPause,
    /// Deterministic pause after an explicit recheck has finalized its state
    /// but before its normal persistence write begins.
    #[cfg(test)]
    explicit_recheck_before_persist_pause: AsyncTestPause,
    /// Deterministic pause after a root-control-only replacement owns the
    /// transition lock and before it installs the new controls.
    #[cfg(test)]
    root_control_replacement_pause: AsyncTestPause,
    /// Deterministic post-rename configuration-write failure used to verify
    /// that generic/root-control replacements restore their file snapshot.
    #[cfg(test)]
    generic_config_fail_after_rename: Arc<AtomicBool>,
    global_limiter: swarmotter_core::bandwidth::RateLimiter,
    /// One retained live limiter per torrent. The same buckets are shared by
    /// downloader and seeder tasks and survive lifecycle transitions.
    torrent_limiters:
        Arc<RwLock<HashMap<TorrentKey, Arc<swarmotter_core::bandwidth::RateLimiter>>>>,
    rate_samples: Arc<RwLock<HashMap<TorrentKey, RateSample>>>,
    engine_retry_after: Arc<RwLock<HashMap<TorrentKey, Instant>>>,
    engine_retry_attempts: Arc<RwLock<HashMap<TorrentKey, u32>>>,
    autopilot_decisions: Arc<RwLock<HashMap<TorrentKey, AutopilotDecision>>>,
    autopilot_last_action: Arc<RwLock<HashMap<TorrentKey, Instant>>>,
    autopilot_release_attempts: Arc<RwLock<HashMap<TorrentKey, u32>>>,
    // When holding both guards, acquire registry before queue (ADR-0077).
    queue: Arc<Mutex<QueueState<TorrentKey>>>,
    dht_runner: Arc<Mutex<Option<Arc<crate::dht::DhtRunner>>>>,
    queue_reconcile: Arc<Mutex<QueueReconcileState>>,
    event_broker: EventBroker,
    reliability: Arc<reliability::Reliability>,
    /// Process-wide containment gate shared by every data-plane component.
    /// See ADR-0051.
    pub(crate) containment_gate: Arc<ContainmentGate>,
    /// Injected interface probe. Production injects `OsInterfaceProbe`; tests
    /// inject a mutable fake. See ADR-0051.
    pub(crate) interface_probe: Arc<dyn InterfaceProbe + Send + Sync>,
    /// Runtime health-report channel for bind/listen/source-bind failures.
    /// A report blocks the gate and exposes `socket_bind_failed`.
    health_report_tx: tokio::sync::mpsc::UnboundedSender<HealthReport>,
    health_report_rx: Arc<Mutex<tokio::sync::mpsc::UnboundedReceiver<HealthReport>>>,
    /// A socket/source/listener bind failure remains authoritative until an
    /// explicit configuration replacement successfully revalidates every
    /// required bind. A healthy interface probe alone cannot clear it.
    bind_failure_latched: Arc<RwLock<Option<HealthReport>>>,
}

impl DaemonRuntime {
    /// Resolve a requested full locator to the canonical runtime owner key.
    ///
    /// Hybrid v2 aliases must be normalized before accessing queue entries,
    /// engine tasks, seeders, rate limiters, or storage reservations: those
    /// maps deliberately contain one entry under the hybrid's v1 primary.
    pub(super) async fn canonical_torrent_key(&self, key: TorrentKey) -> Option<TorrentKey> {
        self.registry.lock().await.canonical_key(&key)
    }

    pub(super) async fn require_torrent_key(&self, key: TorrentKey) -> Result<TorrentKey> {
        self.canonical_torrent_key(key)
            .await
            .ok_or_else(|| CoreError::NotFound("torrent".into()))
    }

    /// Borrow the process-wide containment gate. See ADR-0051.
    #[allow(dead_code)]
    pub fn containment_gate(&self) -> &ContainmentGate {
        &self.containment_gate
    }

    /// The bound address of the shared inbound peer listener, when active.
    pub async fn seeder_listener_addr(&self) -> Option<std::net::SocketAddr> {
        *self.seeder_listener_addr.lock().await
    }

    /// Send a runtime health report (used by tests to inject bind-failure
    /// transitions). See ADR-0051.
    #[allow(dead_code)]
    pub fn report_health(&self, status: NetworkContainmentStatus, detail: impl Into<String>) {
        let _ = self.health_report_tx.send(HealthReport {
            status,
            detail: detail.into(),
        });
    }

    /// Whether the engine handle registry is empty (test/diagnostic helper).
    #[allow(dead_code)]
    pub async fn engine_handles_empty(&self) -> bool {
        self.engine_handles.read().await.is_empty()
    }

    /// Whether a non-finished engine task is registered for one torrent.
    #[allow(dead_code)]
    pub async fn engine_running_for_test(&self, hash: &InfoHash) -> bool {
        self.engine_running_for_key_for_test(TorrentKey::v1(*hash))
            .await
    }

    /// Test-only task-map inspection through the same canonical alias path
    /// used by lifecycle operations.
    #[allow(dead_code)]
    pub async fn engine_running_for_key_for_test(&self, key: TorrentKey) -> bool {
        let Some(key) = self.canonical_torrent_key(key).await else {
            return false;
        };
        self.engine_handles
            .read()
            .await
            .get(&key)
            .is_some_and(|handle| !handle.is_finished())
    }

    /// Whether the seeder registries are empty (test/diagnostic helper).
    #[allow(dead_code)]
    pub async fn seeder_registries_empty(&self) -> bool {
        self.seeder_shutdowns.lock().await.is_empty() && self.seeder_handles.lock().await.is_empty()
    }

    /// Construct the exact production data-plane binder for containment
    /// integration tests. Tests use this to prove already-created UDP sockets
    /// and policy/bind failure reporting, rather than calling gate/report
    /// helpers directly.
    #[allow(dead_code)]
    pub async fn data_plane_binder_for_test(&self) -> Arc<dyn swarmotter_core::net::NetworkBinder> {
        self.make_binder().await
    }

    /// Expose retained peer-pool identities to production-path integration
    /// tests that verify atomic data-plane reconstruction.
    #[doc(hidden)]
    #[allow(dead_code)]
    pub async fn peer_permit_pools_for_test(
        &self,
        hash: &TorrentKey,
    ) -> Option<(Arc<PeerPermitPool>, Arc<PeerPermitPool>)> {
        Some((
            self.peer_permit_pool.read().await.clone(),
            self.torrent_peer_permit_pools
                .read()
                .await
                .get(hash)
                .cloned()?,
        ))
    }
}

/// A runtime health report from a bind/listen/source-bind failure.
#[derive(Debug, Clone)]
pub struct HealthReport {
    pub status: NetworkContainmentStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Copy)]
struct RateSample {
    downloaded: u64,
    uploaded: u64,
    rate_down: u64,
    rate_up: u64,
    last_download_at: Option<Instant>,
    last_upload_at: Option<Instant>,
    no_download_since: Option<Instant>,
    at: Instant,
    /// Highest observed download rate for this torrent, considering both the
    /// current smoothed rate and the instantaneous reconciliation sample. Used
    /// by the health calculator as a normalization reference when no bandwidth
    /// cap is set.
    peak_rate_down: u64,
    /// Highest observed upload rate for this torrent, considering both the
    /// current smoothed rate and the instantaneous reconciliation sample. This
    /// is recorded for operational troubleshooting and structured performance
    /// logs.
    peak_rate_up: u64,
}

#[derive(Debug, Clone, Default)]
struct LiveTorrentDiagnostics {
    active_peer_workers: usize,
    known_peers: usize,
    peer_scheduler: Option<PeerSchedulerDiagnostics>,
    useful_peers: Option<usize>,
    choked_peers: Option<usize>,
    unchoked_peers: Option<usize>,
    recent_peer_failures: Option<u32>,
    recent_tracker_failures: Option<u32>,
    tracker_ok: bool,
    tracker_message: Option<String>,
    last_announce: Option<u64>,
    tracker_last_ok_seconds_ago: Option<u64>,
    dht_discovery_ok: Option<bool>,
    dht_last_seen_seconds_ago: Option<u64>,
    pex_discovery_ok: Option<bool>,
    pex_last_seen_seconds_ago: Option<u64>,
}

#[derive(Debug, Default)]
struct QueueReconcileState {
    scheduled: bool,
    dirty: bool,
}

#[derive(Debug, Clone, Default)]
struct StorageRootAccumulator {
    roles: Vec<StorageRootRole>,
    torrent_count: usize,
    active_torrents: usize,
    active_bytes: u64,
    active_write_rate: u64,
}

#[derive(Debug, Clone)]
struct EngineStartSnapshot {
    meta: std::sync::Arc<meta::TorrentMeta>,
    complete_dir: String,
    active_dir: String,
    downloaded: u64,
    uploaded: u64,
    download_limit: u64,
    upload_limit: u64,
    encryption_mode: swarmotter_core::config::PeerEncryptionMode,
    needs_metadata: bool,
    metadata_only: bool,
    intake_selection: Option<swarmotter_core::policy::IntakePolicySnapshot>,
    partial_file_suffix: Option<String>,
    tracker_host_rules: Vec<swarmotter_core::policy::TrackerHostRule>,
    disabled_trackers: Vec<String>,
    magnet_info_hash: Option<InfoHash>,
    magnet_identity: Option<swarmotter_core::hash::TorrentIdentity>,
    magnet_name: Option<String>,
    magnet_trackers: Vec<String>,
    magnet_select_only_file_indices: Vec<usize>,
    magnet_direct_peers: Vec<swarmotter_core::magnet::MagnetDirectPeer>,
    priorities: Vec<FilePriority>,
    wanted: Vec<bool>,
}

impl EngineStartSnapshot {
    fn from_torrent(torrent: &Torrent, config: &Config) -> Self {
        let policy = DaemonRuntime::effective_policy_with_config(config, torrent);
        let (complete_dir, active_dir) =
            DaemonRuntime::policy_storage_paths_with_config(config, torrent);
        Self {
            meta: torrent.meta.clone(),
            complete_dir,
            active_dir,
            downloaded: torrent.downloaded,
            uploaded: torrent.uploaded,
            download_limit: policy.download_limit.value,
            upload_limit: policy.upload_limit.value,
            encryption_mode: policy.encryption_mode.value,
            needs_metadata: torrent.needs_metadata,
            metadata_only: torrent.needs_metadata && torrent.policy.preview_until_started,
            intake_selection: torrent
                .needs_metadata
                .then(|| torrent.policy.intake_snapshot.clone())
                .flatten(),
            partial_file_suffix: torrent
                .policy
                .intake_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.partial_file_suffix.clone()),
            tracker_host_rules: policy.tracker.host_rules.value,
            disabled_trackers: torrent.disabled_trackers.clone(),
            magnet_info_hash: torrent.magnet_info_hash,
            magnet_identity: torrent.magnet_identity.clone(),
            magnet_name: torrent.magnet_name.clone(),
            magnet_trackers: torrent.magnet_trackers.clone(),
            magnet_select_only_file_indices: torrent.magnet_select_only_file_indices.clone(),
            magnet_direct_peers: torrent.magnet_direct_peers.clone(),
            priorities: torrent.priorities.clone(),
            wanted: torrent.wanted.clone(),
        }
    }

    fn magnet_params(&self) -> Result<Option<crate::engine::MagnetParams>> {
        if !self.needs_metadata {
            return Ok(None);
        }

        // Legacy v1 records may predate `magnet_identity`, but they must
        // still carry a real v1 magnet hash. Never synthesize a metadata
        // session from the placeholder's synthetic hash (or its zero v2
        // compatibility field): that could make a corrupted restore issue
        // tracker/DHT/peer requests for an unrelated swarm.
        let identity = match self.magnet_identity.clone() {
            Some(identity) if identity.primary_key().is_some() => identity,
            Some(_) | None => {
                let info_hash = self
                    .magnet_info_hash
                    .filter(|hash| *hash != InfoHash::ZERO)
                    .ok_or_else(|| {
                        CoreError::MalformedTorrent(
                            "unresolved magnet is missing an explicit nonzero identity".into(),
                        )
                    })?;
                swarmotter_core::hash::TorrentIdentity::v1(info_hash)
            }
        };
        let wire_info_hash = identity
            .primary_key()
            .map(TorrentKey::peer_info_hash)
            .ok_or_else(|| {
                CoreError::MalformedTorrent(
                    "unresolved magnet does not provide a usable peer-wire identity".into(),
                )
            })?;

        Ok(Some(crate::engine::MagnetParams {
            // Pure-v2 magnets do not have a v1 compatibility value. Keep the
            // legacy field visibly zero rather than leaking the placeholder's
            // synthetic hash into a future caller.
            info_hash: self.magnet_info_hash.unwrap_or(InfoHash::ZERO),
            wire_info_hash,
            identity,
            name: self
                .magnet_name
                .clone()
                .unwrap_or_else(|| self.meta.name.clone()),
            trackers: self.magnet_trackers.clone(),
            select_only_file_indices: self.magnet_select_only_file_indices.clone(),
        }))
    }
}

impl LiveTorrentDiagnostics {
    fn from_engine_state(s: &EngineState, now: Instant) -> Self {
        let unchoked_peers = s
            .peer_health
            .values()
            .filter(|p| {
                p.unchoked
                    && p.last_seen
                        .map(|seen| now.duration_since(seen) < PEER_DIAGNOSTIC_RECENT_WINDOW)
                        .unwrap_or(false)
            })
            .count();
        Self {
            active_peer_workers: s.active_peers,
            known_peers: s.peers.len(),
            peer_scheduler: Some(s.peer_scheduler.clone()),
            useful_peers: Some(useful_peer_count(&s.peer_health, now)),
            choked_peers: None,
            unchoked_peers: Some(unchoked_peers),
            recent_peer_failures: Some(s.peer_disconnects_recent),
            recent_tracker_failures: Some(s.tracker_failures_recent),
            tracker_ok: s.tracker_ok,
            tracker_message: s.tracker_message.clone(),
            last_announce: s.last_announce,
            tracker_last_ok_seconds_ago: instant_age_seconds(now, s.tracker_last_ok),
            dht_discovery_ok: Some(s.dht_discovery_ok),
            dht_last_seen_seconds_ago: instant_age_seconds(now, s.dht_last_seen),
            pex_discovery_ok: Some(s.pex_discovery_ok),
            pex_last_seen_seconds_ago: instant_age_seconds(now, s.pex_last_seen),
        }
    }
}

fn useful_peer_count(
    peer_health: &HashMap<std::net::SocketAddr, EnginePeerHealth>,
    now: Instant,
) -> usize {
    peer_health
        .values()
        .filter(|p| {
            let last_seen_recent = p
                .last_seen
                .map(|seen| now.duration_since(seen) < PEER_DIAGNOSTIC_RECENT_WINDOW)
                .unwrap_or(false);
            p.has_missing_pieces
                && !p.blocked
                && (p.unchoked || p.useful_recently)
                && last_seen_recent
        })
        .count()
}

fn instant_age_seconds(now: Instant, seen: Option<Instant>) -> Option<u64> {
    seen.map(|instant| now.saturating_duration_since(instant).as_secs())
}

fn default_download_dir_string(cfg: &Config) -> String {
    cfg.storage
        .temp_dir
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("swarmotter-downloads")
        .display()
        .to_string()
}

fn resolve_download_dir_from_config(download_dir: Option<&str>, cfg: &Config) -> String {
    download_dir
        .map(str::to_string)
        .or_else(|| cfg.storage.download_dir.clone())
        .unwrap_or_else(|| default_download_dir_string(cfg))
}

fn resolve_incomplete_dir_from_config(download_dir: &str, cfg: &Config) -> String {
    cfg.storage
        .incomplete_dir
        .clone()
        .unwrap_or_else(|| download_dir.to_string())
}

/// Construct a storage handle whose durable fast-resume placement matches the
/// active configuration. Payload paths remain rooted at `download_dir`; only
/// metadata moves when the operator opts into `storage.resume_dir`.
pub(super) fn storage_io_with_config(
    meta: impl Into<std::sync::Arc<meta::TorrentMeta>>,
    download_dir: impl Into<PathBuf>,
    cfg: &Config,
) -> swarmotter_core::storage::StorageIo {
    swarmotter_core::storage::StorageIo::new(meta, download_dir)
        .with_handle_budget(Some(daemon_storage_handle_budget()))
        .with_resume_dir(cfg.storage.resume_dir.as_ref().map(PathBuf::from))
}

pub(super) fn daemon_storage_handle_budget() -> Arc<swarmotter_core::storage::StorageHandleBudget> {
    static BUDGET: std::sync::OnceLock<Arc<swarmotter_core::storage::StorageHandleBudget>> =
        std::sync::OnceLock::new();
    BUDGET
        .get_or_init(|| {
            swarmotter_core::storage::StorageHandleBudget::new(DAEMON_WRITABLE_HANDLE_BUDGET)
        })
        .clone()
}

/// Resolve the local storage-root control that owns a torrent's active write
/// directory. Controls intentionally do not affect network containment.
#[cfg(test)]
fn storage_root_admission_for_download(
    cfg: &Config,
    download_dir: Option<&str>,
) -> Option<StorageRootAdmission> {
    let complete_dir = resolve_download_dir_from_config(download_dir, cfg);
    let active_dir = resolve_incomplete_dir_from_config(&complete_dir, cfg);
    storage_root_admission_for_path(cfg, Path::new(&active_dir))
}

/// Profile storage selects a path; root controls remain globally configured
/// and are then chosen by that resolved active path.
fn storage_root_admission_for_torrent(
    cfg: &Config,
    torrent: &Torrent,
) -> Option<StorageRootAdmission> {
    let (_, active_dir) = DaemonRuntime::policy_storage_paths_with_config(cfg, torrent);
    storage_root_admission_for_path(cfg, Path::new(&active_dir))
}

fn torrent_event(kind: &'static str, key: TorrentKey, state: TorrentState) -> Event {
    let info_hash = key.to_locator();
    Event::new(
        kind,
        json!({
            "info_hash": info_hash,
            "state": state.as_str(),
        }),
    )
    .with_info_hash(info_hash)
}

fn torrent_removed_event(key: TorrentKey, delete_data: bool) -> Event {
    let info_hash = key.to_locator();
    Event::new(
        "torrent_removed",
        json!({
            "info_hash": info_hash,
            "delete_data": delete_data,
        }),
    )
    .with_info_hash(info_hash)
}

fn torrent_metadata_event(key: TorrentKey) -> Event {
    let info_hash = key.to_locator();
    Event::new(
        "torrent_metadata_received",
        json!({
            "info_hash": info_hash,
        }),
    )
    .with_info_hash(info_hash)
}

fn stats_updated_event() -> Event {
    Event::new("stats_updated", json!({}))
}
