// SPDX-License-Identifier: Apache-2.0

//! Shared API state.
//!
//! The `AppState` holds a reference to the daemon's runtime state behind an
//! async-safe `Arc`. The daemon constructs the concrete state and passes it to
//! the API router. The API never creates torrent network sockets directly; it
//! issues commands to the daemon which enforces network containment.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use swarmotter_core::autopilot::{AutopilotConfig, AutopilotMode};
use swarmotter_core::config::Config;
use swarmotter_core::error::{CoreError, Result};
use swarmotter_core::hash::TorrentKey;
use swarmotter_core::models::diagnostics::{
    ConfigUpdateResult, DoctorReport, LogSnapshot, NetworkDiagnostics, ResetResult, WatchStatus,
};
use swarmotter_core::models::network::NetworkHealth;
use swarmotter_core::models::peer::Peer;
use swarmotter_core::models::stats::{AutopilotDecision, GlobalStats, TorrentDiagnostics};
use swarmotter_core::models::storage::StorageDiagnostics;
use swarmotter_core::models::torrent::TorrentSummary;
use swarmotter_core::models::torrent::{PauseReason, TorrentFile};
use swarmotter_core::models::tracker::TrackerInfo;
use swarmotter_core::peer_filter::{ManualPeerBan, PeerFilterConfig, PeerFilterStatus};
use swarmotter_core::policy::PolicyFileExclusionRule;
use swarmotter_core::port_mapping::PortMappingStatus;
use swarmotter_core::port_test::PortTestStatus;
use tokio::sync::Mutex;

/// Options applied when registering a newly added torrent.
#[derive(Debug, Clone, Default)]
pub struct AddTorrentOptions {
    pub download_dir: Option<String>,
    /// Explicit active-data root for this newly registered torrent. This is
    /// independent from the completed-data root and wins over a profile's
    /// incomplete directory for the captured storage snapshot.
    pub incomplete_dir: Option<String>,
    pub paused: bool,
    /// Whether `paused` came from an explicit caller choice. If false, the
    /// daemon resolves the effective profile/global start behavior.
    pub start_behavior_explicit: bool,
    /// Explicit profile requested at add time.
    pub profile: Option<String>,
    /// Labels assigned before policy resolution so label mappings can select a
    /// profile deterministically.
    pub labels: Vec<String>,
    /// File indices that must be marked unwanted before payload transfer. For
    /// magnets the same captured selection is applied after contained BEP 9
    /// metadata retrieval reveals the real file list.
    pub unwanted_file_indices: Vec<usize>,
    /// Additional structured rules captured alongside the selected profile's
    /// intake rules. They are evaluated before payload work, including after
    /// a magnet's contained metadata resolution.
    pub file_exclusion_rules: Vec<PolicyFileExclusionRule>,
    /// Optional active-only filename suffix such as `.part`. When omitted,
    /// the selected profile's intake suffix is retained.
    pub partial_file_suffix: Option<String>,
    /// Register as a metadata-first preview. A `.torrent` remains paused; a
    /// magnet may retrieve metadata through the daemon's contained network
    /// path, then pauses before any payload storage or transfer begins.
    pub preview: bool,
}

/// A read-only proposal for resolving payload locations. It deliberately
/// performs no filesystem operation and never changes the torrent; callers
/// use it to inspect a move or profile assignment before applying it.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoragePathPreviewRequest {
    /// Proposed explicit completed-data root. Omit to retain the current
    /// resolved location.
    #[serde(default)]
    pub download_dir: Option<String>,
    /// Proposed explicit active-data root. Omit to retain the current
    /// resolved location.
    #[serde(default)]
    pub incomplete_dir: Option<String>,
    /// Proposed explicit profile assignment. Profile storage never silently
    /// moves existing data, so a response can make that invariant visible
    /// before a caller applies the assignment.
    #[serde(default)]
    pub profile: Option<String>,
}

/// Bounded, deterministic filesystem paths a storage operation would use.
/// Paths are strings for API/UI display only; this preview never creates,
/// opens, or moves a payload file.
#[derive(Debug, Clone, serde::Serialize)]
pub struct StoragePathPreview {
    pub complete_dir: String,
    pub incomplete_dir: String,
    pub partial_file_suffix: Option<String>,
    pub complete_files: Vec<String>,
    pub incomplete_files: Vec<String>,
    pub file_count: usize,
    pub truncated: bool,
}

impl AddTorrentOptions {
    pub fn new(download_dir: Option<String>, paused: bool) -> Self {
        Self {
            download_dir,
            incomplete_dir: None,
            paused,
            // Preserve the historical programmatic-add behavior: `false`
            // delegates to the daemon's queue/profile policy, while `true`
            // remains an explicit pause request.
            start_behavior_explicit: paused,
            profile: None,
            labels: Vec::new(),
            unwanted_file_indices: Vec::new(),
            file_exclusion_rules: Vec::new(),
            partial_file_suffix: None,
            preview: false,
        }
    }

    /// Construct options from an API request where no paused/start value may
    /// have been supplied. Existing programmatic callers should use `new`.
    pub fn request(
        download_dir: Option<String>,
        paused: bool,
        start_behavior_explicit: bool,
        profile: Option<String>,
        labels: Vec<String>,
    ) -> Self {
        Self {
            download_dir,
            incomplete_dir: None,
            paused,
            start_behavior_explicit,
            profile,
            labels,
            unwanted_file_indices: Vec::new(),
            file_exclusion_rules: Vec::new(),
            partial_file_suffix: None,
            preview: false,
        }
    }
}

/// Operations the API requires from the daemon runtime.
///
/// The daemon implements this trait against its real state. Tests can provide
/// a fake implementation.
// `async_trait` adds `#[must_use]` to the boxed futures it generates; newer
// clippy flags that as redundant because `Future` is already `must_use`.
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait DaemonOps: Send + Sync + 'static {
    /// List all torrents.
    async fn list_torrents(&self) -> Vec<TorrentSummary>;
    async fn query_torrent_page(
        &self,
        query: crate::handlers::torrents::TorrentListQuery,
    ) -> crate::handlers::torrents::TorrentListResponse {
        query.apply(self.list_torrents().await)
    }
    /// Get a single torrent's summary.
    async fn get_torrent(&self, hash: &TorrentKey) -> Option<TorrentSummary>;
    /// Return the exact original full `.torrent` document retained for an
    /// existing torrent. This never reconstructs a document from canonical
    /// metadata or performs any network retrieval.
    async fn original_metainfo(&self, _hash: &TorrentKey) -> Result<Vec<u8>> {
        Err(CoreError::NotFound(
            "original torrent metainfo is unavailable for this torrent".into(),
        ))
    }
    /// Add a torrent from a `.torrent` file body.
    async fn add_torrent_file(
        &self,
        bytes: Vec<u8>,
        options: AddTorrentOptions,
    ) -> Result<TorrentKey>;
    /// Add a torrent from a magnet URI.
    async fn add_magnet(&self, magnet: &str, options: AddTorrentOptions) -> Result<TorrentKey>;
    /// Remove a torrent, optionally deleting its data.
    async fn remove_torrent(&self, hash: &TorrentKey, delete_data: bool) -> Result<()>;
    /// Remove multiple torrents, optionally deleting their data.
    async fn remove_torrents(
        &self,
        hashes: Vec<TorrentKey>,
        delete_data: bool,
    ) -> Result<Vec<TorrentKey>> {
        let mut removed = Vec::new();
        for hash in hashes {
            match self.remove_torrent(&hash, delete_data).await {
                Ok(()) => removed.push(hash),
                Err(CoreError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(removed)
    }
    /// Pause a torrent.
    async fn pause(&self, hash: &TorrentKey) -> Result<()>;
    /// Pause with the origin available to implementations that record lifecycle history.
    async fn pause_with_reason(&self, hash: &TorrentKey, _reason: PauseReason) -> Result<()> {
        self.pause(hash).await
    }
    /// Resume a torrent.
    async fn resume(&self, hash: &TorrentKey) -> Result<()>;
    /// Start a torrent now (bypass queue).
    async fn start_now(&self, hash: &TorrentKey) -> Result<()>;
    /// Stop a torrent.
    async fn stop(&self, hash: &TorrentKey) -> Result<()>;
    /// Stop with an operation source when history attribution is available.
    async fn stop_with_reason(&self, hash: &TorrentKey, _reason: PauseReason) -> Result<()> {
        self.stop(hash).await
    }
    /// Force a recheck.
    async fn recheck(&self, hash: &TorrentKey) -> Result<()>;
    /// Reannounce to trackers.
    async fn reannounce(&self, hash: &TorrentKey) -> Result<()>;
    /// Move torrent data.
    async fn move_data(&self, hash: &TorrentKey, path: String) -> Result<()>;
    /// Rename a file/path.
    async fn rename_path(
        &self,
        hash: &TorrentKey,
        file_index: usize,
        new_path: String,
    ) -> Result<()>;
    /// Update labels/categories.
    async fn set_labels(&self, hash: &TorrentKey, labels: Vec<String>) -> Result<()>;
    /// Set or clear an operator annotation without changing source metadata.
    async fn set_torrent_annotation(
        &self,
        _hash: &TorrentKey,
        _annotation: Option<String>,
    ) -> Result<TorrentSummary> {
        Err(CoreError::NotFound("torrent".into()))
    }
    /// Generate a deterministic full-identity magnet for one torrent.
    async fn torrent_magnet(
        &self,
        _hash: &TorrentKey,
        _tracker_policy: swarmotter_core::magnet::MagnetTrackerPolicy,
        _include_private_trackers: bool,
    ) -> Result<String> {
        Err(CoreError::NotFound("torrent".into()))
    }
    /// Build a tar archive of retained original metainfo with a per-item
    /// manifest. Missing originals are reported, never reconstructed.
    async fn export_metainfo_archive(&self, _hashes: Vec<TorrentKey>) -> Result<Vec<u8>> {
        Err(CoreError::NotFound("torrent".into()))
    }
    /// Set per-torrent bandwidth limits (bytes/sec; 0 = unlimited). Applies
    /// live to a running engine/seeder.
    async fn set_torrent_limits(
        &self,
        hash: &TorrentKey,
        limits: swarmotter_core::bandwidth::TorrentBandwidth,
    ) -> Result<()>;
    /// Replace the complete persisted per-torrent seeding policy.
    async fn set_torrent_seeding(
        &self,
        hash: &TorrentKey,
        seeding: swarmotter_core::ratio::TorrentSeeding,
    ) -> Result<TorrentSummary>;

    /// Explain the profile-derived effective policy for a torrent.
    async fn torrent_policy(
        &self,
        _hash: &TorrentKey,
    ) -> Option<swarmotter_core::policy::EffectiveTorrentPolicy> {
        None
    }
    /// Preview the contained local filesystem paths a move or assignment
    /// would resolve to. This is intentionally read-only and has no network
    /// behavior.
    async fn preview_torrent_storage_paths(
        &self,
        _hash: &TorrentKey,
        _request: StoragePathPreviewRequest,
    ) -> Result<StoragePathPreview> {
        Err(CoreError::NotFound("torrent".into()))
    }
    /// Assign or clear an explicit profile for a torrent. Storage paths remain
    /// unchanged; moving data is a separate explicit operation.
    async fn set_torrent_profile(
        &self,
        _hash: &TorrentKey,
        _profile: Option<String>,
    ) -> Result<()> {
        Err(CoreError::NotFound("torrent".into()))
    }
    /// Set or clear a durable per-torrent peer-wire encryption override.
    /// `None` restores profile/label/global inheritance.
    async fn set_torrent_encryption_mode(
        &self,
        _hash: &TorrentKey,
        _encryption_mode: Option<swarmotter_core::config::PeerEncryptionMode>,
    ) -> Result<()> {
        Err(CoreError::NotFound("torrent".into()))
    }

    /// List files for a torrent.
    async fn list_files(&self, hash: &TorrentKey) -> Option<Vec<TorrentFile>>;
    /// Set wanted/unwanted files.
    async fn set_wanted(
        &self,
        hash: &TorrentKey,
        file_indices: Vec<usize>,
        wanted: bool,
    ) -> Result<()>;
    /// Set file priority.
    async fn set_priority(
        &self,
        hash: &TorrentKey,
        file_indices: Vec<usize>,
        priority: swarmotter_core::models::torrent::FilePriority,
    ) -> Result<()>;

    /// List trackers for a torrent.
    async fn list_trackers(&self, hash: &TorrentKey) -> Option<Vec<TrackerInfo>>;
    /// Add a tracker.
    async fn add_tracker(&self, hash: &TorrentKey, url: String) -> Result<()>;
    /// Remove a tracker.
    async fn remove_tracker(&self, hash: &TorrentKey, url: String) -> Result<()>;
    /// Edit a tracker.
    async fn edit_tracker(&self, hash: &TorrentKey, old_url: String, new_url: String)
        -> Result<()>;
    /// Retry tracker discovery now. The daemon may reannounce every configured
    /// tracker for the torrent; the supplied URL identifies the operator action.
    async fn retry_tracker(&self, _hash: &TorrentKey, _url: String) -> Result<()> {
        Err(CoreError::NotFound("tracker".into()))
    }
    /// Enable or disable one exact tracker URL for this torrent.
    async fn set_tracker_enabled(
        &self,
        _hash: &TorrentKey,
        _url: String,
        _enabled: bool,
    ) -> Result<Vec<TrackerInfo>> {
        Err(CoreError::NotFound("tracker".into()))
    }
    /// Preview trackers at or above a consecutive-failure threshold.
    async fn cleanup_trackers_preview(
        &self,
        _hash: &TorrentKey,
        _failure_threshold: u32,
    ) -> Result<Vec<TrackerInfo>> {
        Err(CoreError::NotFound("torrent".into()))
    }
    /// Disable affected trackers after a preview. The daemon revalidates the
    /// threshold at execution time.
    async fn cleanup_trackers(
        &self,
        _hash: &TorrentKey,
        _failure_threshold: u32,
    ) -> Result<Vec<TrackerInfo>> {
        Err(CoreError::NotFound("torrent".into()))
    }
    /// Redacted tracker/webseed/peer-source diagnostic text.
    async fn tracker_diagnostics(&self, _hash: &TorrentKey) -> Result<String> {
        Err(CoreError::NotFound("torrent".into()))
    }
    /// Enabled webseeds and their verified byte/error/retry evidence.
    async fn list_webseeds(
        &self,
        _hash: &TorrentKey,
    ) -> Option<Vec<swarmotter_core::models::tracker::WebseedInfo>> {
        None
    }

    /// List peers for a torrent.
    async fn list_peers(&self, hash: &TorrentKey) -> Option<Vec<Peer>>;

    /// Report the compiled global peer-admission policy and its active-instance
    /// counters. This is distinct from network containment: admitted peers
    /// still use the contained data-plane binder.
    async fn peer_filter_status(&self) -> PeerFilterStatus;
    /// Replace the complete global peer-admission policy through the daemon's
    /// normal persistent configuration transaction.
    async fn replace_peer_filter(&self, peer_filter: PeerFilterConfig) -> Result<PeerFilterStatus>;
    /// Add or update a global manual IP ban after confirming the supplied
    /// torrent exists. The torrent hash scopes the UI action; the policy is
    /// deliberately global so every torrent receives the same protection.
    async fn ban_peer(&self, hash: &TorrentKey, ban: ManualPeerBan) -> Result<PeerFilterStatus>;
    /// Remove a global manual IP ban after confirming the supplied torrent
    /// exists. Removing an absent ban is idempotent.
    async fn unban_peer(&self, hash: &TorrentKey, ip: String) -> Result<PeerFilterStatus>;
    /// Remove a global manual IP ban without requiring a currently selected
    /// torrent. This supports the global peer-admission settings surface.
    /// Removing an absent ban is idempotent.
    async fn unban_global_peer(&self, ip: String) -> Result<PeerFilterStatus>;

    /// Queue: move up.
    async fn queue_move_up(&self, hash: &TorrentKey) -> Result<()>;
    /// Queue: move down.
    async fn queue_move_down(&self, hash: &TorrentKey) -> Result<()>;
    /// Queue: move to top.
    async fn queue_move_to_top(&self, hash: &TorrentKey) -> Result<()>;
    /// Queue: move to bottom.
    async fn queue_move_to_bottom(&self, hash: &TorrentKey) -> Result<()>;

    /// Whether the master traffic switch is active. While active, no
    /// download, upload, metadata fetch, or inbound peer service may start.
    async fn session_paused(&self) -> bool {
        false
    }
    /// Set the durable master traffic switch. Implementations must stop all
    /// live transfer work before returning when activating the switch.
    async fn set_session_paused(&self, _paused: bool) -> Result<()> {
        Ok(())
    }

    /// Get the current configuration (read-only view).
    async fn get_config(&self) -> Config;
    /// Update safe runtime settings (bandwidth/queue/seeding limits).
    async fn update_settings(&self, patch: SettingsPatch) -> Result<()>;
    /// Replace the full validated configuration.
    async fn replace_config(&self, config: Config) -> Result<ConfigUpdateResult>;
    /// Reset all download state, configured storage contents, and daemon logs.
    async fn reset_downloads(&self) -> Result<ResetResult>;

    /// Control-plane and essential worker liveness, independent of VPN status.
    async fn application_live(&self) -> bool {
        true
    }

    /// Network containment health.
    async fn network_health(&self) -> NetworkHealth;
    /// Last known opt-in listen-port reachability result. This is
    /// informational and never changes torrent lifecycle behavior.
    async fn port_test_status(&self) -> PortTestStatus {
        let config = self.get_config().await;
        if !config.port_test.enabled {
            PortTestStatus::disabled(config.torrent.listen_port)
        } else if config.port_test.endpoint.is_none() {
            PortTestStatus::unconfigured(config.torrent.listen_port)
        } else {
            PortTestStatus::unknown(config.torrent.listen_port)
        }
    }
    /// Run an opt-in reachability test. Implementations must use the
    /// contained data-plane path; the default preserves a no-I/O fake daemon.
    async fn run_port_test(&self) -> PortTestStatus {
        self.port_test_status().await
    }
    /// Current opt-in router port-mapping lifecycle snapshot. It is
    /// informational: a mapping failure never changes torrent scheduling.
    async fn port_mapping_status(&self) -> PortMappingStatus {
        let config = self.get_config().await;
        if config.port_mapping.enabled {
            PortMappingStatus::pending(&config.port_mapping, config.torrent.listen_port)
        } else {
            PortMappingStatus::disabled(config.torrent.listen_port)
        }
    }
    /// Force an immediate contained router mapping reconciliation. The
    /// default remains no-I/O for API test fakes.
    async fn refresh_port_mapping(&self) -> PortMappingStatus {
        self.port_mapping_status().await
    }
    /// Rich network diagnostics for API dashboards.
    async fn network_diagnostics(&self) -> NetworkDiagnostics;
    /// Storage root diagnostics for API dashboards.
    async fn storage_roots(&self) -> StorageDiagnostics {
        let cfg = self.get_config().await;
        let download_root = cfg.storage.download_dir.clone().unwrap_or_else(|| {
            cfg.storage
                .temp_dir
                .as_ref()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join("swarmotter-downloads")
                .display()
                .to_string()
        });
        let mut configured_roots = BTreeMap::new();
        configured_roots.insert(
            download_root,
            vec![swarmotter_core::models::storage::StorageRootRole::Download],
        );
        for (path, role) in [
            (
                cfg.storage.resume_dir.as_ref(),
                swarmotter_core::models::storage::StorageRootRole::Resume,
            ),
            (
                cfg.storage.state_dir.as_ref(),
                swarmotter_core::models::storage::StorageRootRole::State,
            ),
            (
                cfg.storage.temp_dir.as_ref(),
                swarmotter_core::models::storage::StorageRootRole::Temporary,
            ),
        ] {
            if let Some(path) = path {
                configured_roots
                    .entry(path.clone())
                    .or_insert_with(Vec::new)
                    .push(role);
            }
        }
        if cfg.logging.file {
            if let Some(path) = cfg
                .logging
                .file_path
                .as_deref()
                .and_then(|path| std::path::Path::new(path).parent())
            {
                configured_roots
                    .entry(path.display().to_string())
                    .or_insert_with(Vec::new)
                    .push(swarmotter_core::models::storage::StorageRootRole::Log);
            }
        }
        let roots = configured_roots
            .into_iter()
            .map(|(root, roles)| {
                swarmotter_core::storage::inspect_storage_root(
                    std::path::Path::new(&root),
                    roles,
                    &cfg.storage,
                    swarmotter_core::storage::StorageRootUsage::default(),
                )
            })
            .collect();
        StorageDiagnostics {
            roots,
            minimum_free_space_bytes: cfg.storage.minimum_free_space_bytes,
            minimum_free_space_percent: cfg.storage.minimum_free_space_percent,
            generated_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        }
    }
    /// Doctor/system health checks.
    async fn doctor_report(&self) -> DoctorReport;
    /// Recent daemon log lines.
    async fn recent_logs(&self, max_lines: usize) -> LogSnapshot;
    /// Global stats.
    async fn global_stats(&self) -> GlobalStats;
    /// Per-torrent diagnostics and stats.
    async fn torrent_stats(&self, hash: &TorrentKey) -> Option<TorrentDiagnostics>;
    /// Global autopilot status exposed through the API.
    async fn autopilot_status(&self) -> AutopilotConfig {
        self.get_config().await.autopilot
    }
    /// Per-torrent autopilot decision and snapshot.
    async fn torrent_autopilot_decision(&self, _hash: &TorrentKey) -> Option<AutopilotDecision> {
        None
    }
    /// Set or clear a per-torrent autopilot mode override.
    async fn set_torrent_autopilot_mode_override(
        &self,
        _hash: &TorrentKey,
        _mode: Option<AutopilotMode>,
    ) -> Result<()> {
        Err(CoreError::NotFound("torrent".into()))
    }

    /// Trigger a watch-folder scan.
    async fn watch_scan(&self) -> Result<()>;
    /// Watch-folder configured status.
    async fn watch_status(&self) -> WatchStatus;
    /// Watch-folder import history.
    async fn watch_history(&self) -> Vec<swarmotter_core::watch::ImportResult>;

    /// Current local trash status and retention rules.
    async fn trash_status(&self) -> Result<swarmotter_core::trash::TrashStatus> {
        Err(CoreError::NotFound("trash".into()))
    }
    /// Preview cleanup without touching files, queue state, or metainfo.
    async fn preview_trash(
        &self,
        _request: swarmotter_core::trash::TrashSelectionRequest,
    ) -> Result<swarmotter_core::trash::TrashPreview> {
        Err(CoreError::NotFound("trash".into()))
    }
    /// Execute a previously previewed cleanup selection with execution-time
    /// ownership and root revalidation.
    async fn apply_trash(
        &self,
        _request: swarmotter_core::trash::TrashSelectionRequest,
    ) -> Result<swarmotter_core::trash::TrashApplyResult> {
        Err(CoreError::NotFound("trash".into()))
    }
    /// Restore one ready trash entry. Existing destinations are never
    /// overwritten.
    async fn restore_trash(
        &self,
        _entry_id: &str,
        _request: swarmotter_core::trash::RestoreRequest,
    ) -> Result<swarmotter_core::trash::RestoreResult> {
        Err(CoreError::NotFound("trash".into()))
    }
    /// Permanently purge one trash entry.
    async fn purge_trash(&self, _entry_id: &str) -> Result<()> {
        Err(CoreError::NotFound("trash".into()))
    }

    /// Create metainfo from a bounded local source and optionally seed it.
    async fn create_torrent(
        &self,
        _request: swarmotter_core::creation::TorrentCreationRequest,
    ) -> Result<swarmotter_core::creation::TorrentCreationResult> {
        Err(CoreError::NotFound("torrent creation".into()))
    }
    /// Configured local roots permitted to contain creation sources.
    async fn torrent_creation_roots(&self) -> Vec<String> {
        Vec::new()
    }

    /// RSS subscription status, including poll state and bounded counts.
    async fn rss_status(&self) -> Vec<swarmotter_core::rss::RssSubscriptionStatus> {
        Vec::new()
    }
    /// Create or replace one RSS subscription through the daemon's validated
    /// configuration transaction. `previous_id` supports an id-preserving
    /// edit; renaming is intentionally a delete plus create.
    async fn rss_upsert_subscription(
        &self,
        _subscription: swarmotter_core::rss::RssSubscription,
        _previous_id: Option<String>,
    ) -> Result<swarmotter_core::rss::RssSubscriptionStatus> {
        Err(CoreError::NotFound("rss subscription".into()))
    }
    /// Delete one RSS subscription. History and verified completions remain
    /// durable unless completions are explicitly cleared.
    async fn rss_delete_subscription(&self, _id: &str) -> Result<()> {
        Err(CoreError::NotFound("rss subscription".into()))
    }
    /// Preview a feed without adding torrents or marking entries seen.
    async fn rss_preview(&self, _id: &str) -> Result<swarmotter_core::rss::RssPreview> {
        Err(CoreError::NotFound("rss subscription".into()))
    }
    /// Preview an unsaved subscription body without persisting it, adding
    /// torrents, or marking entries seen.
    async fn rss_preview_draft(
        &self,
        _subscription: swarmotter_core::rss::RssSubscription,
    ) -> Result<swarmotter_core::rss::RssPreview> {
        Err(CoreError::NotFound("rss subscription".into()))
    }
    /// Poll one feed on demand. `import_current` explicitly imports current
    /// matches; `reconsider` re-evaluates stored older listings.
    async fn rss_poll(
        &self,
        _id: &str,
        _import_current: bool,
        _reconsider: bool,
    ) -> Result<swarmotter_core::rss::RssPollResult> {
        Err(CoreError::NotFound("rss subscription".into()))
    }
    /// Explicitly retry dismissed or failed listings for one subscription.
    async fn rss_retry(
        &self,
        _id: &str,
        _entry_key: Option<String>,
    ) -> Result<swarmotter_core::rss::RssPollResult> {
        Err(CoreError::NotFound("rss subscription".into()))
    }
    /// Paginated RSS decision history.
    async fn rss_decisions(
        &self,
        _id: &str,
        _limit: usize,
        _before: Option<i64>,
    ) -> Result<swarmotter_core::rss::RssDecisionPage> {
        Err(CoreError::NotFound("rss subscription".into()))
    }
    /// Explicitly clear every verified completion identity. Routine pruning
    /// and feed deletion never do this.
    async fn rss_clear_completions(&self) -> Result<usize> {
        Ok(0)
    }
    /// Whether durable duplicate lookups are using their indexes.
    async fn rss_duplicate_lookup_is_indexed(&self) -> Result<bool> {
        Ok(true)
    }
    /// Backfill completion evidence supported by current durable state.
    async fn rss_backfill_completion_evidence(&self) {}
}

/// A patch of safe runtime settings.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SettingsPatch {
    pub bandwidth: Option<swarmotter_core::bandwidth::BandwidthLimits>,
    pub queue: Option<swarmotter_core::queue::QueueLimits>,
    pub seeding: Option<swarmotter_core::ratio::SeedingPolicy>,
    pub autopilot: Option<AutopilotConfig>,
}

/// Shared application state.
pub type SharedState = Arc<AppState>;

#[derive(Clone)]
pub struct AppState {
    pub daemon: Arc<dyn DaemonOps>,
    pub config: Arc<Mutex<Config>>,
    pub build: BuildInfo,
    pub broker: crate::handlers::events::EventBroker,
    pub transmission: TransmissionCompatState,
    pub qbittorrent: QbittorrentCompatState,
}

/// Process-local state for the Transmission RPC compatibility adapter.
#[derive(Clone)]
pub struct TransmissionCompatState {
    pub(crate) session_id: Arc<String>,
    pub(crate) ids: Arc<Mutex<TransmissionIdCache>>,
}

impl TransmissionCompatState {
    pub fn new() -> Self {
        Self {
            session_id: Arc::new(generate_session_id()),
            ids: Arc::new(Mutex::new(TransmissionIdCache::default())),
        }
    }

    pub fn session_id(&self) -> &str {
        self.session_id.as_str()
    }
}

impl Default for TransmissionCompatState {
    fn default() -> Self {
        Self::new()
    }
}

/// Time a qBittorrent compatibility session remains valid after login.
const QBITTORRENT_SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
struct QbittorrentSession {
    require_auth: bool,
    auth_token: Option<String>,
    expires_at: Instant,
}

/// Process-local state for the qBittorrent Web API compatibility adapter.
///
/// Sessions are random, expiring, revocable, and bound to the authentication
/// generation (require-auth flag and API token) that issued them. Enabling
/// authentication or rotating the token therefore invalidates old cookies.
#[derive(Clone)]
pub struct QbittorrentCompatState {
    sessions: Arc<Mutex<HashMap<String, QbittorrentSession>>>,
}

impl QbittorrentCompatState {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn issue_session(&self, require_auth: bool, auth_token: Option<&str>) -> String {
        let mut sessions = self.sessions.lock().await;
        let now = Instant::now();
        sessions.retain(|_, session| session.expires_at > now);
        let id = generate_session_id();
        sessions.insert(
            id.clone(),
            QbittorrentSession {
                require_auth,
                auth_token: auth_token.map(str::to_string),
                expires_at: now + QBITTORRENT_SESSION_TTL,
            },
        );
        id
    }

    pub async fn session_valid(
        &self,
        session_id: &str,
        require_auth: bool,
        auth_token: Option<&str>,
    ) -> bool {
        let mut sessions = self.sessions.lock().await;
        let now = Instant::now();
        sessions.retain(|_, session| session.expires_at > now);
        sessions.get(session_id).is_some_and(|session| {
            session.require_auth == require_auth && session.auth_token.as_deref() == auth_token
        })
    }

    pub async fn revoke_session(&self, session_id: &str) {
        self.sessions.lock().await.remove(session_id);
    }
}

impl Default for QbittorrentCompatState {
    fn default() -> Self {
        Self::new()
    }
}

/// Process-local Transmission integer ID mapping over SwarmOtter info hashes.
#[derive(Debug, Default)]
pub struct TransmissionIdCache {
    next_id: i64,
    hash_to_id: BTreeMap<TorrentKey, i64>,
    id_to_hash: BTreeMap<i64, TorrentKey>,
}

impl TransmissionIdCache {
    pub fn id_for(&mut self, hash: TorrentKey) -> i64 {
        if let Some(id) = self.hash_to_id.get(&hash) {
            return *id;
        }
        self.next_id += 1;
        let id = self.next_id;
        self.hash_to_id.insert(hash, id);
        self.id_to_hash.insert(id, hash);
        id
    }

    pub fn hash_for_id(&self, id: i64) -> Option<TorrentKey> {
        self.id_to_hash.get(&id).copied()
    }
}

fn generate_session_id() -> String {
    let mut bytes = [0u8; 32];
    let filled = getrandom::fill(&mut bytes).is_ok();
    if !filled {
        // OS randomness failure is exceptional; preserve startup availability
        // with a best-effort fallback and make the degradation loud.
        let fallback = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
            ^ u128::from(std::process::id());
        let encoded = format!("{fallback:032x}");
        for (target, source) in bytes.iter_mut().zip(encoded.as_bytes()) {
            *target = *source;
        }
        tracing::error!("OS randomness unavailable while creating compatibility session ID");
    }
    let mut out = String::with_capacity(43);
    out.push_str("swarmotter-");
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Build/version metadata.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BuildInfo {
    pub version: &'static str,
    pub commit: &'static str,
    pub target: &'static str,
}

impl Default for BuildInfo {
    fn default() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION"),
            commit: option_env!("SWARMOTTER_BUILD_COMMIT").unwrap_or("unknown"),
            target: std::env::consts::ARCH,
        }
    }
}

/// A helper to ignore an unused state field warning.
#[allow(dead_code)]
pub fn _state_used(s: &SharedState) -> bool {
    Arc::strong_count(s) > 0
}

// Suppress unused import in this module when some models aren't referenced yet.
#[allow(unused_imports)]
use swarmotter_core::models::torrent::TorrentState as _;

#[cfg(test)]
mod session_tests {
    use super::*;

    #[tokio::test]
    async fn qbittorrent_sessions_are_random_revocable_and_bound_to_auth_generation() {
        let state = QbittorrentCompatState::new();
        let first = state.issue_session(false, None).await;
        let second = state.issue_session(false, None).await;
        assert_ne!(first, second);
        assert!(first.starts_with("swarmotter-"));
        assert!(state.session_valid(&first, false, None).await);
        assert!(!state.session_valid(&first, true, Some("token")).await);

        let authenticated = state.issue_session(true, Some("token")).await;
        assert!(
            state
                .session_valid(&authenticated, true, Some("token"))
                .await
        );
        assert!(
            !state
                .session_valid(&authenticated, true, Some("rotated"))
                .await
        );

        state.revoke_session(&authenticated).await;
        assert!(
            !state
                .session_valid(&authenticated, true, Some("token"))
                .await
        );
    }
}
