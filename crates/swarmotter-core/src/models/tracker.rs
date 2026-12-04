// SPDX-License-Identifier: Apache-2.0

//! Tracker models and tiers.

use serde::{Deserialize, Serialize};

/// Kind of tracker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackerKind {
    Http,
    Https,
    Udp,
    Dht,
}

impl TrackerKind {
    pub fn from_url(url: &str) -> Option<Self> {
        if url.starts_with("https://") {
            Some(Self::Https)
        } else if url.starts_with("http://") {
            Some(Self::Http)
        } else if url.starts_with("udp://") {
            Some(Self::Udp)
        } else if url.starts_with("dht://") || url == "dht" {
            Some(Self::Dht)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Udp => "udp",
            Self::Dht => "dht",
        }
    }
}

/// Tracker announce status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum TrackerStatus {
    #[default]
    NotContacted,
    Working,
    Updating,
    Ok,
    Error,
    Disabled,
}

/// Status of the most recent tracker scrape attempt. Scrape support is
/// independent of announce support: HTTP(S) tracker paths may be derivable,
/// while UDP and non-`announce*` paths are explicitly unsupported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TrackerScrapeStatus {
    #[default]
    NotContacted,
    Updating,
    Ok,
    Error,
    Unsupported,
}

/// Effective tracker priority after profile host rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackerPriority {
    Low,
    #[default]
    Normal,
    High,
}

impl TrackerPriority {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
        }
    }
}

/// Whether a tracker diagnostic sample is current, stale, or absent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackerSampleStatus {
    /// No announce attempt has produced evidence yet.
    #[default]
    Unavailable,
    /// The latest successful sample is older than the freshness window.
    Stale,
    /// Recent measured evidence exists. A successful zero-peer announce is a
    /// measured zero, not an unavailable sample.
    Current,
}

/// One BEP 19 webseed and its runtime evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebseedInfo {
    pub url: String,
    pub enabled: bool,
    pub status: TrackerStatus,
    /// Bytes verified from this webseed in the current/last engine run.
    pub bytes_verified: u64,
    pub attempts: u64,
    pub retries: u32,
    pub last_success: Option<u64>,
    pub last_attempt: Option<u64>,
    pub last_error: Option<String>,
    pub recent_errors: Vec<String>,
    pub latency_ms: Option<u64>,
}

/// A tracker URL and its tier grouping.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerTier {
    pub tier: usize,
    pub url: String,
}

/// Identifier for a tracker (URL-based).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TrackerId(pub String);

/// Tracker info as exposed by the API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerInfo {
    pub id: TrackerId,
    pub url: String,
    pub kind: TrackerKind,
    pub tier: usize,
    pub status: TrackerStatus,
    pub seeders: u64,
    pub leechers: u64,
    pub downloads: u64,
    pub last_error: Option<String>,
    pub last_message: Option<String>,
    pub next_announce: Option<u64>,
    pub last_announce: Option<u64>,
    pub scrape_status: TrackerScrapeStatus,
    pub last_scrape: Option<u64>,
    pub scrape_seeders: Option<u64>,
    pub scrape_leechers: Option<u64>,
    pub scrape_downloads: Option<u64>,
    pub last_scrape_error: Option<String>,
    /// Effective profile tracker priority after host rules.
    pub effective_priority: TrackerPriority,
    /// Whether the effective profile policy allows this tracker.
    pub allowed: bool,
    pub policy_source: String,
    /// Last successful announce sample, distinct from last attempt.
    pub last_success: Option<u64>,
    /// Last announce attempt, success or failure.
    pub last_attempt: Option<u64>,
    /// Consecutive failed announce attempts.
    pub retries: u32,
    pub latency_ms: Option<u64>,
    /// Peers returned by the last successful announce. `None` means never
    /// measured; `Some(0)` is a measured zero yield.
    pub peers_returned: Option<u64>,
    pub sample_status: TrackerSampleStatus,
    /// Bounded recent announce errors.
    pub recent_errors: Vec<String>,
}

/// Redact tracker user information and sensitive query values for diagnostics.
pub fn redact_tracker_url(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return "<invalid-tracker-url>".to_string();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    if url.query().is_some() {
        let pairs = url
            .query_pairs()
            .map(|(name, value)| {
                let lower = name.to_ascii_lowercase();
                let sensitive = lower.contains("pass")
                    || lower.contains("key")
                    || lower.contains("token")
                    || lower.contains("auth")
                    || lower.contains("secret")
                    || lower.contains("signature")
                    || lower == "sig";
                (
                    name.into_owned(),
                    if sensitive && !value.is_empty() {
                        "***".to_string()
                    } else {
                        value.into_owned()
                    },
                )
            })
            .collect::<Vec<_>>();
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    url.to_string()
}

/// Redact every tracker/webseed URL embedded in free-form diagnostic text.
pub fn redact_tracker_urls_in_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("http://").or_else(|| rest.find("https://")) {
        output.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let (url, suffix) = tail.split_at(end);
        let mut trimmed = url;
        let mut punctuation = String::new();
        while let Some(last) = trimmed.chars().last() {
            if matches!(last, ')' | ']' | '}' | ',' | '.' | ';' | ':') {
                punctuation.insert(0, last);
                trimmed = &trimmed[..trimmed.len() - last.len_utf8()];
            } else {
                break;
            }
        }
        output.push_str(&redact_tracker_url(trimmed));
        output.push_str(&punctuation);
        rest = suffix;
    }
    output.push_str(rest);
    output
}

/// Build effective BEP 12 tracker tiers. `announce-list` takes precedence over
/// the legacy single `announce` URL when it is present.
pub fn build_tiers(
    announce: Option<&str>,
    announce_list: Option<&[Vec<String>]>,
) -> Vec<TrackerTier> {
    if let Some(list) = announce_list.filter(|list| !list.is_empty()) {
        let mut out = Vec::new();
        for (i, tier) in list.iter().enumerate() {
            for url in tier {
                out.push(TrackerTier {
                    tier: i,
                    url: url.clone(),
                });
            }
        }
        return out;
    }
    announce
        .map(|url| {
            vec![TrackerTier {
                tier: 0,
                url: url.to_string(),
            }]
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_from_url() {
        assert_eq!(
            TrackerKind::from_url("http://a/announce"),
            Some(TrackerKind::Http)
        );
        assert_eq!(
            TrackerKind::from_url("https://a/announce"),
            Some(TrackerKind::Https)
        );
        assert_eq!(
            TrackerKind::from_url("udp://a:1337"),
            Some(TrackerKind::Udp)
        );
        assert_eq!(TrackerKind::from_url("dht"), Some(TrackerKind::Dht));
        assert_eq!(TrackerKind::from_url("ftp://x"), None);
    }

    #[test]
    fn build_tiers_order() {
        let tiers = build_tiers(
            Some("http://primary/a"),
            Some(&[
                vec!["http://b/a".into()],
                vec!["http://c/a".into(), "http://d/a".into()],
            ]),
        );
        assert_eq!(tiers[0].url, "http://b/a");
        assert_eq!(tiers[0].tier, 0);
        assert_eq!(tiers[2].url, "http://d/a");
        assert_eq!(tiers[2].tier, 1);
    }

    #[test]
    fn scrape_status_has_stable_wire_values() {
        for (status, expected) in [
            (TrackerScrapeStatus::NotContacted, "\"not_contacted\""),
            (TrackerScrapeStatus::Updating, "\"updating\""),
            (TrackerScrapeStatus::Ok, "\"ok\""),
            (TrackerScrapeStatus::Error, "\"error\""),
            (TrackerScrapeStatus::Unsupported, "\"unsupported\""),
        ] {
            assert_eq!(serde_json::to_string(&status).unwrap(), expected);
        }
    }
}
