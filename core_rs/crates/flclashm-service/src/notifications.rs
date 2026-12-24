//! Subscription expiry notice scheduling, legacy migration, and durable deduplication.
//!
//! Direct port of Go `core/backend/service/notifications.go`.

use std::collections::BTreeMap;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::customization::decode_provider_header;
use crate::profiles::ProfileRepository;
use crate::store::{ApplicationJournal, StorageError, lock_unpoisoned};
use crate::subscriptions::{extract_string_map, provider_header};

/// Semantic subscription expiry notice delivered to the platform host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionNotice {
    pub title: String,
    pub days: i32,
    pub support_url: String,
    pub locale: String,
}

/// Platform hook for displaying semantic subscription expiry notifications.
pub trait SubscriptionNotifier: Send + Sync {
    /// Displays `notice` and returns `Ok(true)` if shown so backend deduplication records it.
    fn notify_subscription(&self, notice: &SubscriptionNotice) -> Result<bool, String>;
}

/// Migrates legacy `subscriptionNotifications` from `legacy_settings` into `ApplicationJournal` once.
pub fn migrate_notices_into_journal(
    journal: &mut ApplicationJournal,
    legacy_settings: Option<&[u8]>,
) -> bool {
    if journal.notices_migrated {
        return false;
    }
    journal.notices_migrated = true;
    journal.subscription_notices.clear();

    if let Some(raw) = legacy_settings
        && let Ok(parsed) = serde_json::from_slice::<Value>(raw)
        && let Some(notices) = parsed
            .get("subscriptionNotifications")
            .and_then(Value::as_object)
    {
        for (key, val) in notices {
            if key.starts_with("subscription_notified_")
                && key.len() < 512
                && let Some(expire) = val.as_i64()
                && expire > 0
            {
                journal.subscription_notices.insert(key.clone(), expire);
            }
        }
    }
    true
}

/// Evaluates subscription expiry thresholds (`3, 2, 1, 0, -1` days) at `now`,
/// dispatches unseen notices through `notifier`, and updates durable deduplication records.
///
/// `notice_lock` serializes the check → notify → record sequence across concurrent callers
/// without holding the `ServiceState` mutex (which callbacks acquire internally).
pub fn check_subscription_notices<F>(
    notice_lock: &Mutex<()>,
    repo: &ProfileRepository,
    notifier: &dyn SubscriptionNotifier,
    now: DateTime<Utc>,
    mut is_already_sent: impl FnMut(&str, i64) -> bool,
    mut record_sent: F,
) -> Result<(), StorageError>
where
    F: FnMut(String, i64, usize, &[String]) -> Result<(), StorageError>,
{
    let _serial = lock_unpoisoned(notice_lock);
    let catalog = repo.snapshot();
    let locale = catalog
        .settings
        .get("appSetting")
        .and_then(|v| v.get("locale"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let profile_ids: Vec<String> = catalog
        .profiles
        .iter()
        .filter_map(|p| {
            p.metadata
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();

    for record in &catalog.profiles {
        let expire = record
            .metadata
            .get("subscriptionInfo")
            .and_then(|v| v.get("expire"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if expire <= 0 {
            continue;
        }
        let Some(expiry) = DateTime::<Utc>::from_timestamp(expire, 0) else {
            continue;
        };
        let days: i32 = if expiry < now {
            -1
        } else {
            let secs = (expiry - now).num_seconds();
            (secs / 86_400) as i32
        };
        if days > 3 {
            continue;
        }

        let id = record
            .metadata
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut label = record
            .metadata
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if label.is_empty() {
            label = id.to_owned();
        }
        let key = format!("subscription_notified_{id}_{days}d");
        if is_already_sent(&key, expire) {
            continue;
        }

        let headers = extract_string_map(record.metadata.get("providerHeaders"));
        if let Some(raw_service) = provider_header(&headers, "servicename") {
            let decoded = decode_provider_header(raw_service);
            if !decoded.is_empty() {
                label = decoded;
            }
        }
        let support_url = headers
            .get("support-url")
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();

        let notice = SubscriptionNotice {
            title: label,
            days,
            support_url,
            locale: locale.clone(),
        };
        let displayed = notifier.notify_subscription(&notice).unwrap_or(false);
        if !displayed {
            continue;
        }
        record_sent(key, expire, catalog.profiles.len(), &profile_ids)?;
    }

    Ok(())
}

/// Bounds obsolete subscription notice entries when map size exceeds `max(128, profiles * 5)`.
pub fn prune_subscription_notices(
    notices: &mut BTreeMap<String, i64>,
    profile_count: usize,
    profile_ids: &[String],
) {
    let limit = 128usize.max(profile_count.saturating_mul(5));
    if notices.len() <= limit {
        return;
    }
    let mut keep = BTreeMap::new();
    for pid in profile_ids {
        for threshold in [-1, 0, 1, 2, 3] {
            let k = format!("subscription_notified_{pid}_{threshold}d");
            if let Some(&v) = notices.get(&k) {
                keep.insert(k, v);
            }
        }
    }
    *notices = keep;
}
