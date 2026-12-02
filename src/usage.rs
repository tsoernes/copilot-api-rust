//! Durable request usage history for the Rust gateway.
//!
//! This store has its own schema and must not silently migrate an upstream
//! original gateway database. It records only usage actually reported by a provider.
use std::{collections::BTreeMap, path::Path, sync::Mutex, time::Duration};

use crate::usage_details::{MAX_DETAIL_FIELDS, MAX_DETAIL_KEY_LEN};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{Datelike, Days, Local, NaiveDate, SecondsFormat, TimeZone, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

const APPLICATION_ID: i64 = 0x43505255; // "CPRU"
const SCHEMA_VERSION: i64 = 1;
// Fail explicitly rather than silently truncating an abnormally large daily report.
const MAX_DAILY_BUCKETS: usize = 3660;
const MAX_TOKEN_DETAILS_JSON_BYTES: usize = 8192;
const MAX_RATE_SESSION_ID_BYTES: usize = 1024;
const QUOTA_SAMPLE_BUCKET_MS: i64 = 5 * 60 * 1000;
const QUOTA_RUNOUT_LOOKBACK_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const QUOTA_RUNOUT_MIN_SPAN_MS: i64 = 10 * 60 * 1000;
const MAX_QUOTA_WINDOW_KEY_BYTES: usize = 2048;
const MAX_QUOTA_HISTORY_PERIODS: usize = 24;

#[derive(Clone, Copy, Debug)]
struct QuotaSnapshotPoint {
    observed_at_ms: i64,
    remaining: f64,
}

#[derive(Debug)]
struct QuotaRunout {
    estimate: String,
    sample_span_ms: Option<i64>,
    sample_count: usize,
}

#[derive(Debug)]
struct QuotaWindowSnapshot {
    index: usize,
    key: Option<String>,
    history_key: Option<String>,
    remaining: Option<f64>,
    unlimited: bool,
    reset_at: Option<i64>,
    limit: Option<f64>,
    used: Option<f64>,
    used_percent: Option<f64>,
}

/// One upstream-reported usage observation. All-zero tokens without reported AIU are ignored.
/// Times are milliseconds; token counts are nonnegative integers.
#[derive(Clone, Debug, Default)]
pub struct UsageEvent {
    pub model: String,
    pub endpoint: String,
    pub session_id: String,
    pub trace_id: String,
    pub request_id: Option<String>,
    pub user_agent: String,
    /// Zero means use the current time.
    pub created_at_ms: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_input_tokens: i64,
    pub cache_creation_input_tokens: i64,
    pub total_tokens: i64,
    pub total_nano_aiu: Option<i64>,
    pub duration_ms: Option<i64>,
    pub first_token_ms: Option<i64>,
    pub request_outcome: Option<String>,
    /// Optional provider-reported nested token counters, keyed by wire path.
    /// These may overlap aggregate counters and must not be added to totals.
    pub token_details: Option<BTreeMap<String, i64>>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

pub struct UsageStore {
    db: Mutex<Connection>,
}

fn iso(ms: i64) -> Result<String> {
    let dt = Utc
        .timestamp_millis_opt(ms)
        .single()
        .ok_or_else(|| anyhow!("invalid timestamp"))?;
    Ok(dt.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn valid_token_details(details: &BTreeMap<String, i64>) -> bool {
    details.len() <= MAX_DETAIL_FIELDS
        && details.iter().all(|(key, value)| {
            !key.is_empty()
                && key.len() <= MAX_DETAIL_KEY_LEN
                && !key.chars().any(char::is_control)
                && *value >= 0
        })
}

fn parse_token_details(raw: Option<String>) -> Option<BTreeMap<String, i64>> {
    let raw = raw.filter(|raw| raw.len() <= MAX_TOKEN_DETAILS_JSON_BYTES)?;
    let details: BTreeMap<String, i64> = serde_json::from_str(&raw).ok()?;
    valid_token_details(&details).then_some(details)
}

fn quota_snapshot_key(
    plan: Option<&str>,
    token_based: Option<bool>,
    window: &Value,
    index: usize,
) -> Result<Option<String>> {
    let identity = window
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| window.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .unwrap_or_else(|| format!("window-{index}"));
    let unit = window
        .get("unit")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let reset = window
        .get("resetDate")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let limit = window.get("limit").map(Value::to_string);
    let key = serde_json::to_string(&(plan, token_based, identity, unit, reset, limit))?;
    Ok((key.len() <= MAX_QUOTA_WINDOW_KEY_BYTES).then_some(key))
}

fn quota_history_key(
    plan: Option<&str>,
    token_based: Option<bool>,
    window: &Value,
    index: usize,
) -> Result<Option<String>> {
    let identity = window
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| window.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .unwrap_or_else(|| format!("window-{index}"));
    let unit = window
        .get("unit")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let key = serde_json::to_string(&(plan, token_based, identity, unit))?;
    Ok((key.len() <= MAX_QUOTA_WINDOW_KEY_BYTES).then_some(key))
}

fn estimate_quota_runout(points: &[QuotaSnapshotPoint], remaining: f64) -> QuotaRunout {
    let sample_span_ms = points
        .first()
        .zip(points.last())
        .map(|(first, last)| last.observed_at_ms.saturating_sub(first.observed_at_ms))
        .filter(|span| *span > 0);
    let sample_count = points.len();
    let result = |estimate: &str| QuotaRunout {
        estimate: estimate.to_owned(),
        sample_span_ms,
        sample_count,
    };
    if !remaining.is_finite() {
        return result("unavailable");
    }
    if remaining <= 0.0 {
        return result("already depleted");
    }
    if points.len() < 3 {
        return result("collecting samples");
    }
    let Some(first) = points.first() else {
        return result("collecting samples");
    };
    let Some(last) = points.last() else {
        return result("collecting samples");
    };
    let elapsed_ms = last.observed_at_ms.saturating_sub(first.observed_at_ms);
    if elapsed_ms < QUOTA_RUNOUT_MIN_SPAN_MS {
        return result("collecting samples");
    }
    let decline = first.remaining - last.remaining;
    if decline <= 0.0 {
        return result("no drawdown");
    }
    let seconds = remaining * (elapsed_ms as f64 / 1000.0) / decline;
    if !seconds.is_finite() || seconds > 10.0 * 365.0 * 24.0 * 60.0 * 60.0 {
        return result(">10y");
    }
    let minutes = (seconds / 60.0).ceil() as u64;
    let estimate = if minutes == 0 {
        "<1m".into()
    } else if minutes < 60 {
        format!("~{minutes}m")
    } else if minutes < 24 * 60 {
        format!("~{}h {}m", minutes / 60, minutes % 60)
    } else {
        format!("~{}d {}h", minutes / (24 * 60), (minutes / 60) % 24)
    };
    QuotaRunout {
        estimate,
        sample_span_ms,
        sample_count,
    }
}

impl UsageStore {
    /// Open a Rust-owned DB. A nonempty foreign DB or unknown schema is rejected.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).context("creating usage database directory")?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let created = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path);
            if let Err(e) = created
                && e.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(e).context("creating usage database");
            }
        }
        let db = Connection::open(path).context("opening usage database")?;
        Self::initialize(db)
    }

    #[cfg(test)]
    pub(crate) fn in_memory() -> Result<Self> {
        Self::initialize(Connection::open_in_memory()?)
    }

    fn initialize(mut db: Connection) -> Result<Self> {
        db.busy_timeout(Duration::from_secs(5))?;
        let app_id: i64 = db.pragma_query_value(None, "application_id", |row| row.get(0))?;
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let existing: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
            [],
            |r| r.get(0),
        )?;
        if existing == 0 && app_id == 0 && version == 0 {
            let tx = db.transaction()?;
            tx.execute_batch("CREATE TABLE rust_usage_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT, created_at_ms INTEGER NOT NULL,
                trace_id TEXT NOT NULL, session_id TEXT NOT NULL, request_id TEXT,
                user_agent TEXT NOT NULL, endpoint TEXT NOT NULL, model TEXT NOT NULL,
                input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
                cache_read_input_tokens INTEGER NOT NULL, cache_creation_input_tokens INTEGER NOT NULL,
                total_tokens INTEGER NOT NULL, total_nano_aiu INTEGER,
                duration_ms INTEGER, first_token_ms INTEGER, request_outcome TEXT,
                token_details TEXT, error_code TEXT, error_message TEXT
            );
            CREATE INDEX rust_usage_time ON rust_usage_events(created_at_ms, id);
            CREATE INDEX rust_usage_request ON rust_usage_events(request_id);
            PRAGMA application_id=1129337429; PRAGMA user_version=1;")?;
            tx.commit()?;
        } else if app_id != APPLICATION_ID || version != SCHEMA_VERSION {
            bail!("usage database is not a supported Rust usage database; refusing to modify it");
        }
        // Validate expected columns before accepting a purportedly compatible DB.
        db.prepare("SELECT id, created_at_ms, trace_id, session_id, request_id, user_agent, endpoint, model, input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens, total_tokens, total_nano_aiu, duration_ms, first_token_ms, request_outcome FROM rust_usage_events LIMIT 0")?;
        // Additive migration: retain the original app ID, version, rows and
        // columns so the previous binary can continue reading and writing.
        // Recheck the column under a write transaction to serialize migrations.
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let detail_column = {
            let mut columns = tx.prepare("PRAGMA table_info(rust_usage_events)")?;
            let names = columns.query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(5)?,
                ))
            })?;
            names
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .find(|(name, _, _, _)| name == "token_details")
        };
        match detail_column {
            None => {
                tx.execute_batch("ALTER TABLE rust_usage_events ADD COLUMN token_details TEXT")?
            }
            Some((_, column_type, not_null, primary_key))
                if column_type.eq_ignore_ascii_case("TEXT")
                    && not_null == 0
                    && primary_key == 0 => {}
            Some(_) => bail!("usage database token_details column has an unsupported schema"),
        }
        for (column, length) in [("error_code", 64i64), ("error_message", 1024i64)] {
            let existing = tx
                .prepare("PRAGMA table_info(rust_usage_events)")?
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            match existing.iter().find(|(name, _, _, _)| name == column) {
                None => tx.execute_batch(&format!(
                    "ALTER TABLE rust_usage_events ADD COLUMN {column} TEXT"
                ))?,
                Some((_, column_type, not_null, primary_key))
                    if column_type.eq_ignore_ascii_case("TEXT")
                        && *not_null == 0
                        && *primary_key == 0 => {}
                Some(_) => bail!("usage database {column} column has an unsupported schema"),
            }
            let _ = length;
        }
        // Quota snapshots are a separate additive table. Keeping the original
        // app ID and schema version lets older Rust binaries continue to use
        // the request-usage table without interpreting this new data.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS rust_quota_snapshots (
            window_key TEXT NOT NULL,
            bucket_start_ms INTEGER NOT NULL,
            observed_at_ms INTEGER NOT NULL,
            remaining REAL NOT NULL,
            PRIMARY KEY (window_key, bucket_start_ms)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS rust_quota_observed ON rust_quota_snapshots(observed_at_ms);
        CREATE TABLE IF NOT EXISTS rust_quota_periods (
            history_key TEXT NOT NULL,
            reset_at INTEGER NOT NULL,
            observed_at_ms INTEGER NOT NULL,
            unit TEXT,
            quota_limit REAL,
            remaining REAL,
            used REAL,
            used_percent REAL,
            unlimited INTEGER NOT NULL,
            PRIMARY KEY (history_key, reset_at)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS rust_quota_period_reset
            ON rust_quota_periods(history_key, reset_at DESC);",
        )?;
        let period_columns = {
            let mut columns = tx.prepare("PRAGMA table_info(rust_quota_periods)")?;
            let names = columns.query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(5)?,
                ))
            })?;
            names.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let expected_period_columns = [
            ("history_key", "TEXT", 1, 1),
            ("reset_at", "INTEGER", 1, 2),
            ("observed_at_ms", "INTEGER", 1, 0),
            ("unit", "TEXT", 0, 0),
            ("quota_limit", "REAL", 0, 0),
            ("remaining", "REAL", 0, 0),
            ("used", "REAL", 0, 0),
            ("used_percent", "REAL", 0, 0),
            ("unlimited", "INTEGER", 1, 0),
        ];
        if period_columns.len() != expected_period_columns.len()
            || period_columns.iter().zip(expected_period_columns).any(
                |(
                    (name, column_type, not_null, primary_key),
                    (expected_name, expected_type, expected_not_null, expected_primary_key),
                )| {
                    name != expected_name
                        || !column_type.eq_ignore_ascii_case(expected_type)
                        || *not_null != expected_not_null
                        || *primary_key != expected_primary_key
                },
            )
        {
            bail!("usage database quota period table has an unsupported schema");
        }
        let quota_columns = {
            let mut columns = tx.prepare("PRAGMA table_info(rust_quota_snapshots)")?;
            let names = columns.query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(5)?,
                ))
            })?;
            names.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let expected_quota_columns = [
            ("window_key", "TEXT", 1, 1),
            ("bucket_start_ms", "INTEGER", 1, 2),
            ("observed_at_ms", "INTEGER", 1, 0),
            ("remaining", "REAL", 1, 0),
        ];
        if quota_columns.len() != expected_quota_columns.len()
            || quota_columns.iter().zip(expected_quota_columns).any(
                |(
                    (name, column_type, not_null, primary_key),
                    (expected_name, expected_type, expected_not_null, expected_primary_key),
                )| {
                    name != expected_name
                        || !column_type.eq_ignore_ascii_case(expected_type)
                        || *not_null != expected_not_null
                        || *primary_key != expected_primary_key
                },
            )
        {
            bail!("usage database quota snapshots table has an unsupported schema");
        }
        tx.commit()?;
        Ok(Self { db: Mutex::new(db) })
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.db
            .lock()
            .map_err(|_| anyhow!("usage database lock poisoned"))
    }

    fn quota_window_unit(quota: &Value, index: usize) -> Option<&str> {
        quota
            .get("windows")?
            .as_array()?
            .get(index)?
            .get("unit")?
            .as_str()
    }

    /// Persist the current GitHub quota balances and attach multi-day runout estimates.
    /// Only numeric balances and quota-window identity are stored; no account or credential data.
    pub fn record_quota_snapshots(&self, quota: &mut Value) -> Result<()> {
        self.record_quota_snapshots_at(quota, Utc::now().timestamp_millis())
    }

    fn record_quota_snapshots_at(&self, quota: &mut Value, now_ms: i64) -> Result<()> {
        let Some(windows) = quota.get("windows").and_then(Value::as_array) else {
            return Ok(());
        };
        let plan = quota
            .get("planType")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let token_based = quota.get("tokenBasedBilling").and_then(Value::as_bool);
        let snapshots: Vec<_> = windows
            .iter()
            .enumerate()
            .map(|(index, window)| {
                let unlimited = window
                    .get("unlimited")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let remaining = window
                    .get("reportedQuotaRemaining")
                    .and_then(Value::as_f64)
                    .filter(|value| value.is_finite())
                    .or_else(|| {
                        window
                            .get("remaining")
                            .and_then(Value::as_f64)
                            .filter(|value| value.is_finite())
                    });
                let key = quota_snapshot_key(plan.as_deref(), token_based, window, index)?;
                Ok(QuotaWindowSnapshot {
                    index,
                    key,
                    history_key: quota_history_key(plan.as_deref(), token_based, window, index)?,
                    remaining,
                    unlimited,
                    reset_at: window.get("resetAt").and_then(Value::as_i64),
                    limit: window.get("limit").and_then(Value::as_f64),
                    used: window.get("used").and_then(Value::as_f64),
                    used_percent: window.get("usedPercent").and_then(Value::as_f64),
                })
            })
            .collect::<Result<_>>()?;
        if snapshots.is_empty() {
            return Ok(());
        }

        let cutoff_ms = now_ms.saturating_sub(QUOTA_RUNOUT_LOOKBACK_MS);
        let bucket_start_ms = now_ms.div_euclid(QUOTA_SAMPLE_BUCKET_MS) * QUOTA_SAMPLE_BUCKET_MS;
        let mut estimates = Vec::with_capacity(snapshots.len());
        let mut db = self.lock()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM rust_quota_snapshots WHERE observed_at_ms < ?",
            [cutoff_ms],
        )?;

        for snapshot in snapshots {
            if let (Some(history_key), Some(reset_at)) =
                (snapshot.history_key.as_deref(), snapshot.reset_at)
            {
                tx.execute(
                    "INSERT INTO rust_quota_periods
                     (history_key, reset_at, observed_at_ms, unit, quota_limit, remaining, used, used_percent, unlimited)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                     ON CONFLICT(history_key, reset_at) DO UPDATE SET
                       observed_at_ms = excluded.observed_at_ms,
                       unit = excluded.unit,
                       quota_limit = excluded.quota_limit,
                       remaining = excluded.remaining,
                       used = excluded.used,
                       used_percent = excluded.used_percent,
                       unlimited = excluded.unlimited",
                    params![
                        history_key,
                        reset_at,
                        now_ms,
                        Self::quota_window_unit(quota, snapshot.index),
                        snapshot.limit,
                        snapshot.remaining,
                        snapshot.used,
                        snapshot.used_percent,
                        i64::from(snapshot.unlimited),
                    ],
                )?;
                tx.execute(
                    "DELETE FROM rust_quota_periods
                     WHERE history_key = ? AND reset_at NOT IN (
                       SELECT reset_at FROM rust_quota_periods
                       WHERE history_key = ? ORDER BY reset_at DESC LIMIT ?
                     )",
                    params![history_key, history_key, MAX_QUOTA_HISTORY_PERIODS as i64],
                )?;
            }
            let estimate = if snapshot.unlimited {
                if let Some(key) = snapshot.key {
                    tx.execute(
                        "DELETE FROM rust_quota_snapshots WHERE window_key = ?",
                        [key],
                    )?;
                }
                QuotaRunout {
                    estimate: "unlimited".into(),
                    sample_span_ms: None,
                    sample_count: 0,
                }
            } else if let (Some(key), Some(remaining)) = (snapshot.key, snapshot.remaining) {
                let previous: Option<f64> = tx
                    .query_row(
                        "SELECT remaining FROM rust_quota_snapshots
                         WHERE window_key = ? AND observed_at_ms <= ?
                         ORDER BY observed_at_ms DESC, bucket_start_ms DESC LIMIT 1",
                        params![key, now_ms],
                        |row| row.get(0),
                    )
                    .optional()?;
                if previous.is_some_and(|previous| remaining > previous) {
                    // A top-up or reset invalidates the previous drawdown trend.
                    tx.execute(
                        "DELETE FROM rust_quota_snapshots WHERE window_key = ?",
                        [&key],
                    )?;
                }
                tx.execute(
                    "INSERT INTO rust_quota_snapshots
                     (window_key, bucket_start_ms, observed_at_ms, remaining)
                     VALUES (?, ?, ?, ?)
                     ON CONFLICT(window_key, bucket_start_ms) DO UPDATE SET
                       observed_at_ms = excluded.observed_at_ms,
                       remaining = excluded.remaining",
                    params![key, bucket_start_ms, now_ms, remaining],
                )?;
                let points = {
                    let mut statement = tx.prepare(
                        "SELECT observed_at_ms, remaining FROM rust_quota_snapshots
                         WHERE window_key = ? AND observed_at_ms >= ? AND observed_at_ms <= ?
                         ORDER BY bucket_start_ms, observed_at_ms",
                    )?;
                    statement
                        .query_map(params![key, cutoff_ms, now_ms], |row| {
                            Ok(QuotaSnapshotPoint {
                                observed_at_ms: row.get(0)?,
                                remaining: row.get(1)?,
                            })
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?
                };
                estimate_quota_runout(&points, remaining)
            } else {
                QuotaRunout {
                    estimate: "unavailable".into(),
                    sample_span_ms: None,
                    sample_count: 0,
                }
            };
            estimates.push((snapshot.index, estimate));
        }
        tx.commit()?;
        drop(db);

        if let Some(windows) = quota.get_mut("windows").and_then(Value::as_array_mut) {
            for (index, estimate) in estimates {
                if let Some(object) = windows.get_mut(index).and_then(Value::as_object_mut) {
                    object.insert("runoutEstimate".into(), Value::String(estimate.estimate));
                    if let Some(span_ms) = estimate.sample_span_ms {
                        object.insert("runoutEstimateSampleSpanMs".into(), json!(span_ms));
                    } else {
                        object.remove("runoutEstimateSampleSpanMs");
                    }
                    if estimate.sample_count > 0 {
                        object.insert(
                            "runoutEstimateSampleCount".into(),
                            json!(estimate.sample_count),
                        );
                    } else {
                        object.remove("runoutEstimateSampleCount");
                    }
                }
            }
        }
        let history_requests: Vec<_> = quota
            .get("windows")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(index, window)| {
                let reset_at = window.get("resetAt").and_then(Value::as_i64)?;
                let key = quota_history_key(plan.as_deref(), token_based, window, index)
                    .ok()
                    .flatten()?;
                Some((index, key, reset_at))
            })
            .collect();
        let db = self.lock()?;
        for (index, history_key, reset_at) in history_requests {
            let rows = {
                let mut statement = db.prepare(
                    "SELECT reset_at, observed_at_ms, unit, quota_limit, remaining, used, used_percent, unlimited
                     FROM rust_quota_periods
                     WHERE history_key = ? AND reset_at < ?
                     ORDER BY reset_at DESC LIMIT ?",
                )?;
                statement
                    .query_map(
                        params![history_key, reset_at, MAX_QUOTA_HISTORY_PERIODS as i64],
                        |row| {
                            let mut value = json!({
                                "resetAt": row.get::<_, i64>(0)?,
                                "recordedAtMs": row.get::<_, i64>(1)?,
                                "unlimited": row.get::<_, i64>(7)? != 0,
                            });
                            let object = value.as_object_mut().expect("constructed object");
                            for (name, column) in [
                                ("unit", 2),
                                ("limit", 3),
                                ("remaining", 4),
                                ("used", 5),
                                ("usedPercent", 6),
                            ] {
                                if name == "unit" {
                                    if let Some(item) = row.get::<_, Option<String>>(column)? {
                                        object.insert(name.into(), json!(item));
                                    }
                                } else if let Some(item) = row.get::<_, Option<f64>>(column)?
                                    && item.is_finite()
                                {
                                    object.insert(name.into(), json!(item));
                                }
                            }
                            Ok(value)
                        },
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            if !rows.is_empty()
                && let Some(window) = quota
                    .get_mut("windows")
                    .and_then(Value::as_array_mut)
                    .and_then(|windows| windows.get_mut(index))
                    .and_then(Value::as_object_mut)
            {
                window.insert("previousPeriods".into(), Value::Array(rows));
            }
        }
        Ok(())
    }

    /// Persist one observation; a DB error is returned rather than silently dropping usage.
    pub fn record(&self, mut event: UsageEvent) -> Result<()> {
        let numbers = [
            event.input_tokens,
            event.output_tokens,
            event.cache_read_input_tokens,
            event.cache_creation_input_tokens,
            event.total_tokens,
        ];
        if numbers.iter().any(|&n| n < 0)
            || event.total_nano_aiu.is_some_and(|n| n < 0)
            || event.duration_ms.is_some_and(|n| n < 0)
            || event.first_token_ms.is_some_and(|n| n < 0)
        {
            bail!("usage values must be nonnegative");
        }
        let details = event
            .token_details
            .as_ref()
            .map(|details| {
                if !valid_token_details(details) {
                    bail!("invalid token detail counters");
                }
                let json = serde_json::to_string(details)?;
                if json.len() > MAX_TOKEN_DETAILS_JSON_BYTES {
                    bail!("token detail counters exceed size limit");
                }
                Ok(json)
            })
            .transpose()?;
        if numbers.iter().all(|&n| n == 0)
            && event.total_nano_aiu.is_none()
            && event.request_outcome.as_deref() != Some("error")
        {
            return Ok(());
        }
        if event.created_at_ms == 0 {
            event.created_at_ms = Utc::now().timestamp_millis();
        }
        iso(event.created_at_ms)?;
        if event.model.trim().is_empty() {
            event.model = "unknown".into();
        }
        event.user_agent = event.user_agent.chars().take(64).collect();
        let db = self.lock()?;
        let error_code = event
            .error_code
            .as_deref()
            .map(|value| value.chars().take(64).collect::<String>());
        let error_message = event
            .error_message
            .as_deref()
            .map(|value| value.chars().take(1024).collect::<String>());
        db.execute("INSERT INTO rust_usage_events (created_at_ms,trace_id,session_id,request_id,user_agent,endpoint,model,input_tokens,output_tokens,cache_read_input_tokens,cache_creation_input_tokens,total_tokens,total_nano_aiu,duration_ms,first_token_ms,request_outcome,token_details,error_code,error_message) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![event.created_at_ms,event.trace_id,event.session_id,event.request_id,event.user_agent,event.endpoint,event.model,event.input_tokens,event.output_tokens,event.cache_read_input_tokens,event.cache_creation_input_tokens,event.total_tokens,event.total_nano_aiu,event.duration_ms,event.first_token_ms,event.request_outcome,details,error_code,error_message])?;
        Ok(())
    }

    pub fn summary(&self, period: &str) -> Result<Value> {
        let db = self.lock()?;
        let (period, start, end) = range(&db, period)?;
        Ok(
            json!({"period":period,"range":range_json(start,end)?,"totals":totals(&db,start,end)?,"byModel":models(&db,start,end)?}),
        )
    }

    pub fn daily(&self, period: &str) -> Result<Value> {
        let db = self.lock()?;
        let (period, start, end) = range(&db, period)?;
        let mut days = Vec::new();
        if start < end {
            let mut date = Local
                .timestamp_millis_opt(start)
                .single()
                .ok_or_else(|| anyhow!("invalid range"))?
                .date_naive();
            loop {
                let day_start = midnight(date)?;
                if day_start >= end {
                    break;
                }
                if days.len() >= MAX_DAILY_BUCKETS {
                    bail!("daily range exceeds 3660 days; request a shorter period");
                }
                let next_date = date
                    .checked_add_days(Days::new(1))
                    .ok_or_else(|| anyhow!("date overflow"))?;
                let day_end = midnight(next_date)?;
                let first = day_start.max(start);
                let last = day_end.min(end);
                if first < last {
                    days.push(json!({"date":date.format("%Y-%m-%d").to_string(),"start_ms":first,"end_ms":last,"totals":totals(&db,first,last)?,"byModel":models(&db,first,last)?}));
                }
                date = next_date;
            }
        }
        Ok(
            json!({"period":period,"range":range_json(start,end)?,"totals":totals(&db,start,end)?,"byModel":models(&db,start,end)?,"days":days}),
        )
    }

    /// Rolling, fixed-duration windows of persisted, provider-reported events.
    /// A session filter is exact; None means all sessions. The result shares a
    /// single timestamp and snapshot so windows cannot disagree across writes.
    pub fn rates(&self, session_id: Option<&str>) -> Result<Value> {
        self.rates_at(session_id, Utc::now().timestamp_millis())
    }

    fn rates_at(&self, session_id: Option<&str>, as_of_ms: i64) -> Result<Value> {
        if session_id.is_some_and(|id| {
            id.len() > MAX_RATE_SESSION_ID_BYTES || id.chars().any(char::is_control)
        }) {
            bail!("invalid usage session identifier");
        }
        let db = self.lock()?;
        let tx = db.unchecked_transaction()?;
        let sql = format!(
            "SELECT {} FROM rust_usage_events WHERE created_at_ms>=? AND created_at_ms<=? AND (? IS NULL OR session_id=?)",
            totals_sql()
        );
        let mut windows = Vec::with_capacity(6);
        let all_time = tx.query_row(
            &sql,
            params![i64::MIN, as_of_ms, session_id, session_id],
            |row| totals_from_row(row, 0),
        )?;
        windows.push(json!({"id":"all","duration_seconds":null,"totals":all_time}));
        for (id, seconds) in [
            ("minute", 60_i64),
            ("hour", 3_600),
            ("day", 86_400),
            ("week", 7 * 86_400),
            ("month", 30 * 86_400),
        ] {
            let start_ms = as_of_ms.saturating_sub(seconds * 1000);
            let totals = tx.query_row(
                &sql,
                params![start_ms, as_of_ms, session_id, session_id],
                |row| totals_from_row(row, 0),
            )?;
            windows.push(json!({"id":id,"duration_seconds":seconds,"totals":totals}));
        }
        tx.commit()?;
        Ok(json!({"as_of_ms":as_of_ms,"session_id":session_id,"windows":windows}))
    }

    pub fn events(&self, period: &str, page: usize, page_size: usize) -> Result<Value> {
        let db = self.lock()?;
        let (period, start, end) = range(&db, period)?;
        let (page, size, offset) = page_args(page, page_size);
        let total: i64 = db.query_row(
            "SELECT count(*) FROM rust_usage_events WHERE created_at_ms>=? AND created_at_ms<?",
            params![start, end],
            |r| r.get(0),
        )?;
        let mut stmt = db.prepare("SELECT id,created_at_ms,trace_id,session_id,request_id,user_agent,endpoint,model,input_tokens,output_tokens,cache_read_input_tokens,cache_creation_input_tokens,total_tokens,total_nano_aiu,duration_ms,first_token_ms,request_outcome,(SELECT count(*) FROM rust_usage_events AS siblings WHERE siblings.request_id=rust_usage_events.request_id),CASE WHEN typeof(token_details)='text' AND length(token_details)<=8192 THEN token_details ELSE NULL END,CASE WHEN typeof(error_code)='text' AND length(error_code)<=64 THEN error_code ELSE NULL END,CASE WHEN typeof(error_message)='text' AND length(error_message)<=1024 THEN error_message ELSE NULL END FROM rust_usage_events WHERE created_at_ms>=? AND created_at_ms<? ORDER BY created_at_ms DESC,id DESC LIMIT ? OFFSET ?")?;
        let rows = stmt.query_map(params![start,end,size,offset], |r| {
            let created_at_ms: i64=r.get(1)?;
            let output: i64=r.get(9)?;
            let duration: Option<i64>=r.get(14)?;
            let first: Option<i64>=r.get(15)?;
            let outcome: Option<String>=r.get(16)?;
            let siblings: i64=r.get(17)?;
            let aiu: Option<i64> = r.get(13)?;
            let token_details = parse_token_details(r.get(18)?);
            let cost = aiu.map(|n| {
                let nanos = n / 100 + i64::from(n % 100 >= 50);
                json!({"currency":"USD", "source":"copilot_aiu", "total_cost_nanos":nanos, "amount":nanos as f64 / 1_000_000_000.0})
            });
            let speed=if outcome.as_deref()==Some("completed") && siblings==1 && output>0 {
                duration.zip(first).and_then(|(d,f)| if d>f {Some(output as f64*1000.0/(d-f) as f64)} else {None})
            } else {None};
            Ok(json!({"id":r.get::<_,i64>(0)?,"created_at_ms":created_at_ms,"created_at_utc":iso(created_at_ms).ok(),"trace_id":r.get::<_,String>(2)?,"session_id":r.get::<_,String>(3)?,"request_id":r.get::<_,Option<String>>(4)?,"user_agent":r.get::<_,String>(5)?,"endpoint":r.get::<_,String>(6)?,"model":r.get::<_,String>(7)?,"input_tokens":r.get::<_,i64>(8)?,"output_tokens":output,"cache_read_input_tokens":r.get::<_,i64>(10)?,"cache_creation_input_tokens":r.get::<_,i64>(11)?,"total_tokens":r.get::<_,i64>(12)?,"total_nano_aiu":aiu,"duration_ms":duration,"first_token_ms":first,"request_outcome":outcome,"output_tokens_per_second":speed,"api_key_id":null,"api_key_name":null,"source":"copilot","provider_name":null,"user_id":"","cost":cost,"token_details":token_details,"error_code":r.get::<_,Option<String>>(19)?,"error_message":r.get::<_,Option<String>>(20)?}))
        })?;
        let items: Vec<Value> = rows.collect::<rusqlite::Result<_>>()?;
        page_json(items, page, size, total, period, start, end)
    }

    pub fn sessions(&self, period: &str, page: usize, page_size: usize) -> Result<Value> {
        let db = self.lock()?;
        let (period, start, end) = range(&db, period)?;
        let (page, size, offset) = page_args(page, page_size);
        let total: i64 = db.query_row("SELECT count(DISTINCT session_id) FROM rust_usage_events WHERE created_at_ms>=? AND created_at_ms<?",params![start,end],|r|r.get(0))?;
        let sql = format!(
            "SELECT session_id,{}, SUM(CASE WHEN request_id IS NOT NULL AND session_id=request_id THEN 1 ELSE 0 END) FROM rust_usage_events WHERE created_at_ms>=? AND created_at_ms<? GROUP BY session_id ORDER BY sum(total_tokens) DESC,session_id ASC LIMIT ? OFFSET ?",
            totals_sql()
        );
        let mut stmt = db.prepare(&sql)?;
        let items = stmt
            .query_map(params![start, end, size, offset], |r| {
                let session_id: String = r.get(0)?;
                let mut item = totals_from_row(r, 1)?;
                item["session_id"] = json!(session_id);
                // This indicates the gateway's request-ID fallback, not an
                // independently observed conversation/session identifier.
                item["request_scoped_fallbacks"] = json!(r.get::<_, i64>(9)?);
                Ok(item)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        page_json(items, page, size, total, period, start, end)
    }
}

fn parse_period(period: &str) -> &'static str {
    match period {
        "today" | "day" => "today",
        "this_week" => "this_week",
        "last_7_days" | "week" => "last_7_days",
        "this_month" => "this_month",
        "last_30_days" | "month" => "last_30_days",
        "lifetime" => "lifetime",
        _ => "today",
    }
}

fn midnight(date: NaiveDate) -> Result<i64> {
    let naive = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| anyhow!("invalid local date"))?;
    // Some zones historically skip midnight. Find the first valid instant of that date.
    for minute in 0..=180 {
        let candidate = naive + chrono::Duration::minutes(minute);
        if let Some(dt) = Local.from_local_datetime(&candidate).earliest() {
            return Ok(dt.timestamp_millis());
        }
    }
    bail!("cannot resolve local date")
}

fn range(db: &Connection, value: &str) -> Result<(&'static str, i64, i64)> {
    let period = parse_period(value);
    let now = Local::now();
    let end = now
        .timestamp_millis()
        .checked_add(1)
        .ok_or_else(|| anyhow!("timestamp overflow"))?;
    if period == "lifetime" {
        let start: Option<i64> = db.query_row(
            "SELECT min(created_at_ms) FROM rust_usage_events WHERE created_at_ms<?",
            [end],
            |r| r.get(0),
        )?;
        return Ok((period, start.unwrap_or(end), end));
    }
    let date = now.date_naive();
    let start_date = match period {
        "this_week" => {
            date.checked_sub_days(Days::new(date.weekday().num_days_from_monday() as u64))
        }
        "last_7_days" => date.checked_sub_days(Days::new(6)),
        "this_month" => date.with_day(1),
        "last_30_days" => date.checked_sub_days(Days::new(29)),
        _ => Some(date),
    }
    .ok_or_else(|| anyhow!("invalid date"))?;
    Ok((period, midnight(start_date)?, end))
}

fn range_json(start: i64, end: i64) -> Result<Value> {
    Ok(json!({"start_ms":start,"end_ms":end,"start_utc":iso(start)?,"end_utc":iso(end)?}))
}

fn totals_sql() -> &'static str {
    "COALESCE(sum(input_tokens),0),COALESCE(sum(output_tokens),0),COALESCE(sum(cache_read_input_tokens),0),COALESCE(sum(cache_creation_input_tokens),0),COALESCE(sum(total_tokens),0),sum(total_nano_aiu),count(*),sum(total_nano_aiu / 100 + CASE WHEN total_nano_aiu % 100 >= 50 THEN 1 ELSE 0 END)"
}

fn totals_from_row(r: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<Value> {
    let cost: Option<i64> = r.get(offset + 7)?;
    let costs = cost.map(|nanos| vec![json!({"currency":"USD", "total_cost_nanos":nanos, "amount":nanos as f64 / 1_000_000_000.0})]).unwrap_or_default();
    Ok(
        json!({"input_tokens":r.get::<_,i64>(offset)?,"output_tokens":r.get::<_,i64>(offset+1)?,"cache_read_input_tokens":r.get::<_,i64>(offset+2)?,"cache_creation_input_tokens":r.get::<_,i64>(offset+3)?,"total_tokens":r.get::<_,i64>(offset+4)?,"total_nano_aiu":r.get::<_,Option<i64>>(offset+5)?,"request_count":r.get::<_,i64>(offset+6)?,"costs":costs}),
    )
}

fn totals(db: &Connection, start: i64, end: i64) -> Result<Value> {
    let sql = format!(
        "SELECT {} FROM rust_usage_events WHERE created_at_ms>=? AND created_at_ms<?",
        totals_sql()
    );
    Ok(db.query_row(&sql, params![start, end], |r| totals_from_row(r, 0))?)
}

fn models(db: &Connection, start: i64, end: i64) -> Result<Vec<Value>> {
    // Restrict timing to single-row request IDs; otherwise time cannot be attributed safely.
    let sql = format!(
        "SELECT model,{}, avg(CASE WHEN request_outcome='completed' AND request_id IS NOT NULL AND first_token_ms IS NOT NULL AND (SELECT count(*) FROM rust_usage_events s WHERE s.request_id=rust_usage_events.request_id)=1 THEN first_token_ms END), sum(CASE WHEN request_outcome='completed' AND request_id IS NOT NULL AND first_token_ms IS NOT NULL AND duration_ms>first_token_ms AND output_tokens>0 AND (SELECT count(*) FROM rust_usage_events s WHERE s.request_id=rust_usage_events.request_id)=1 THEN output_tokens ELSE 0 END), sum(CASE WHEN request_outcome='completed' AND request_id IS NOT NULL AND first_token_ms IS NOT NULL AND duration_ms>first_token_ms AND output_tokens>0 AND (SELECT count(*) FROM rust_usage_events s WHERE s.request_id=rust_usage_events.request_id)=1 THEN duration_ms-first_token_ms ELSE 0 END) FROM rust_usage_events WHERE created_at_ms>=? AND created_at_ms<? GROUP BY model ORDER BY sum(total_tokens) DESC,model ASC",
        totals_sql()
    );
    let mut stmt = db.prepare(&sql)?;
    let items = stmt
        .query_map(params![start, end], |r| {
            let mut value = totals_from_row(r, 1)?;
            let output: i64 = r.get(10)?;
            let duration: i64 = r.get(11)?;
            value["model"] = json!(r.get::<_, String>(0)?);
            value["average_first_token_ms"] = json!(r.get::<_, Option<f64>>(9)?);
            value["output_tokens_per_second"] = json!(if duration > 0 {
                Some(output as f64 * 1000.0 / duration as f64)
            } else {
                None
            });
            Ok(value)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(items)
}

fn page_args(page: usize, size: usize) -> (i64, i64, i64) {
    let page = page.max(1).min(i32::MAX as usize) as i64;
    let size = size.clamp(1, 100) as i64;
    (page, size, (page - 1) * size)
}

fn page_json(
    items: Vec<Value>,
    page: i64,
    size: i64,
    total: i64,
    period: &str,
    start: i64,
    end: i64,
) -> Result<Value> {
    Ok(
        json!({"items":items,"page":page,"page_size":size,"total":total,"total_pages":((total+size-1)/size).max(1),"period":period,"range":range_json(start,end)?}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(model: &str, session: &str, n: i64) -> UsageEvent {
        UsageEvent {
            model: model.into(),
            endpoint: "chat_completions".into(),
            session_id: session.into(),
            trace_id: "trace".into(),
            request_id: Some(format!("request-{n}")),
            input_tokens: n,
            output_tokens: 2,
            total_tokens: n + 2,
            duration_ms: Some(1100),
            first_token_ms: Some(100),
            request_outcome: Some("completed".into()),
            ..Default::default()
        }
    }

    fn quota_value(remaining: f64) -> Value {
        json!({
            "planType":"individual",
            "tokenBasedBilling":false,
            "windows":[{
                "id":"copilot:premium_interactions",
                "name":"Premium",
                "unit":"requests",
                "limit":1000,
                "remaining":remaining,
                "resetDate":"2026-12-01"
            }]
        })
    }

    #[test]
    fn quota_runout_uses_multi_day_samples_persisted_across_reopen() -> Result<()> {
        const DAY_MS: i64 = 24 * 60 * 60 * 1000;
        let dir = std::env::temp_dir().join(format!(
            "copilot-rust-quota-samples-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&dir)?;
        let path = dir.join("usage.sqlite");
        let start_ms = 1_800_000_000_000_i64;
        {
            let store = UsageStore::open(&path)?;
            for (day, remaining) in [(0, 1000.0), (1, 900.0), (2, 800.0)] {
                let mut quota = quota_value(remaining);
                store.record_quota_snapshots_at(&mut quota, start_ms + day * DAY_MS)?;
                let expected = if day < 2 {
                    "collecting samples"
                } else {
                    "~8d 0h"
                };
                assert_eq!(quota["windows"][0]["runoutEstimate"], expected);
                if day == 2 {
                    assert_eq!(
                        quota["windows"][0]["runoutEstimateSampleSpanMs"],
                        2 * DAY_MS
                    );
                    assert_eq!(quota["windows"][0]["runoutEstimateSampleCount"], 3);
                }
            }
        }
        {
            let store = UsageStore::open(&path)?;
            let mut quota = quota_value(700.0);
            store.record_quota_snapshots_at(&mut quota, start_ms + 3 * DAY_MS)?;
            assert_eq!(quota["windows"][0]["runoutEstimate"], "~7d 0h");
            assert_eq!(
                quota["windows"][0]["runoutEstimateSampleSpanMs"],
                3 * DAY_MS
            );
            assert_eq!(quota["windows"][0]["runoutEstimateSampleCount"], 4);

            // Samples older than the seven-day lookback are discarded when
            // the next quota reading arrives.
            let mut aged = quota_value(600.0);
            store.record_quota_snapshots_at(&mut aged, start_ms + 10 * DAY_MS)?;
            assert_eq!(aged["windows"][0]["runoutEstimate"], "collecting samples");
            let db = store.lock()?;
            let count: i64 =
                db.query_row("SELECT count(*) FROM rust_quota_snapshots", [], |row| {
                    row.get(0)
                })?;
            assert_eq!(count, 2);
            drop(db);

            // A top-up clears the previous trend instead of treating it as
            // a negative drawdown or carrying its stale ETA forward.
            let mut topped_up = quota_value(900.0);
            store.record_quota_snapshots_at(
                &mut topped_up,
                start_ms + 10 * DAY_MS + QUOTA_SAMPLE_BUCKET_MS,
            )?;
            assert_eq!(
                topped_up["windows"][0]["runoutEstimate"],
                "collecting samples"
            );
            let db = store.lock()?;
            let count: i64 =
                db.query_row("SELECT count(*) FROM rust_quota_snapshots", [], |row| {
                    row.get(0)
                })?;
            assert_eq!(count, 1);
        }
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn quota_history_attaches_previous_completed_periods() -> Result<()> {
        let store = UsageStore::in_memory()?;
        let november = 1_795_708_800_i64;
        let december = 1_796_313_600_i64;
        let mut previous = quota_value(20.0);
        previous["windows"][0]["resetAt"] = json!(november);
        previous["windows"][0]["used"] = json!(180000.0);
        previous["windows"][0]["usedPercent"] = json!(90.0);
        previous["windows"][0]["limit"] = json!(200000.0);
        store.record_quota_snapshots_at(&mut previous, 1_790_000_000_000)?;

        let mut current = quota_value(950.0);
        current["windows"][0]["resetAt"] = json!(december);
        store.record_quota_snapshots_at(&mut current, 1_795_000_000_000)?;
        assert_eq!(
            current["windows"][0]["previousPeriods"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            current["windows"][0]["previousPeriods"][0]["used"],
            180000.0
        );
        assert_eq!(
            current["windows"][0]["previousPeriods"][0]["usedPercent"],
            90.0
        );
        assert_eq!(
            current["windows"][0]["previousPeriods"][0]["limit"],
            200000.0
        );
        Ok(())
    }

    #[test]
    fn quota_samples_replace_each_five_minute_bucket_and_handle_special_windows() -> Result<()> {
        let store = UsageStore::in_memory()?;
        let start_ms = 1_800_000_000_000_i64;
        let mut first = quota_value(100.0);
        store.record_quota_snapshots_at(&mut first, start_ms)?;
        let mut same_bucket = quota_value(95.0);
        store.record_quota_snapshots_at(&mut same_bucket, start_ms + 60_000)?;
        let db = store.lock()?;
        let count: i64 = db.query_row("SELECT count(*) FROM rust_quota_snapshots", [], |row| {
            row.get(0)
        })?;
        assert_eq!(count, 1);
        drop(db);

        let mut special = json!({"windows":[
            {"id":"unlimited","unlimited":true},
            {"id":"unknown"}
        ]});
        store.record_quota_snapshots_at(&mut special, start_ms + 5 * 60 * 1000)?;
        assert_eq!(special["windows"][0]["runoutEstimate"], "unlimited");
        assert_eq!(special["windows"][1]["runoutEstimate"], "unavailable");
        Ok(())
    }

    #[test]
    fn aggregates_models_sessions_and_times() -> Result<()> {
        let store = UsageStore::in_memory()?;
        store.record(event("a", "one", 3))?;
        store.record(event("b", "two", 8))?;
        let summary = store.summary("today")?;
        assert_eq!(summary["period"], "today");
        assert_eq!(summary["totals"]["input_tokens"], 11);
        assert_eq!(summary["totals"]["output_tokens"], 4);
        assert_eq!(summary["totals"]["request_count"], 2);
        assert_eq!(summary["totals"]["total_nano_aiu"], Value::Null);
        assert_eq!(summary["totals"]["costs"], json!([]));
        assert_eq!(summary["byModel"][0]["model"], "b");
        assert_eq!(summary["byModel"][0]["average_first_token_ms"], 100.0);
        assert_eq!(summary["byModel"][0]["output_tokens_per_second"], 2.0);
        let sessions = store.sessions("day", 1, 20)?;
        assert_eq!(sessions["total"], 2);
        assert_eq!(sessions["items"][0]["session_id"], "two");
        let daily = store.daily("today")?;
        assert_eq!(daily["days"].as_array().unwrap().len(), 1);
        assert_eq!(daily["days"][0]["totals"]["total_tokens"], 15);
        Ok(())
    }

    #[test]
    fn session_totals_label_request_id_fallbacks() -> Result<()> {
        let store = UsageStore::in_memory()?;
        let mut fallback = event("model", "request-id", 3);
        fallback.request_id = Some("request-id".into());
        store.record(fallback)?;
        let mut grouped = event("model", "client-session", 4);
        grouped.request_id = Some("different-request-id".into());
        store.record(grouped)?;
        let sessions = store.sessions("lifetime", 1, 20)?;
        let rows = sessions["items"].as_array().unwrap();
        let fallback = rows
            .iter()
            .find(|row| row["session_id"] == "request-id")
            .unwrap();
        let grouped = rows
            .iter()
            .find(|row| row["session_id"] == "client-session")
            .unwrap();
        assert_eq!(fallback["request_scoped_fallbacks"], 1);
        assert_eq!(grouped["request_scoped_fallbacks"], 0);
        Ok(())
    }

    #[test]
    fn rolling_rates_are_inclusive_bounded_and_session_filtered() -> Result<()> {
        let store = UsageStore::in_memory()?;
        let now = 1_800_000_000_000_i64;
        for (elapsed_ms, session, amount, aiu) in [
            (0, "one", 10, Some(100)),
            (60_000, "one", 20, None),
            (60_001, "two", 30, None),
            (3_600_000, "two", 40, None),
            (86_400_000, "one", 50, None),
            (86_400_001, "one", 60, None),
            (-1, "one", 70, None),
        ] {
            let mut item = event("m", session, amount);
            item.created_at_ms = now - elapsed_ms;
            item.total_nano_aiu = aiu;
            store.record(item)?;
        }
        let all = store.rates_at(None, now)?;
        assert_eq!(all["as_of_ms"], now);
        assert_eq!(all["session_id"], Value::Null);
        assert_eq!(all["windows"][0]["id"], "all");
        assert_eq!(all["windows"][0]["totals"]["request_count"], 6);
        assert_eq!(all["windows"][1]["id"], "minute");
        assert_eq!(all["windows"][1]["duration_seconds"], 60);
        assert_eq!(all["windows"][1]["totals"]["request_count"], 2);
        assert_eq!(all["windows"][1]["totals"]["total_tokens"], 34);
        assert_eq!(
            all["windows"][1]["totals"]["costs"][0]["total_cost_nanos"],
            1
        );
        assert_eq!(all["windows"][2]["totals"]["request_count"], 4);
        assert_eq!(all["windows"][3]["totals"]["request_count"], 5);
        let session = store.rates_at(Some("one"), now)?;
        assert_eq!(session["session_id"], "one");
        assert_eq!(session["windows"][3]["totals"]["request_count"], 3);
        assert_eq!(session["windows"][3]["totals"]["total_tokens"], 86);
        let unpriced = store.rates_at(Some("two"), now)?;
        assert_eq!(unpriced["windows"][2]["totals"]["request_count"], 2);
        assert_eq!(unpriced["windows"][2]["totals"]["costs"], json!([]));
        assert_eq!(
            store.rates_at(Some("not-found"), now)?["windows"][0]["totals"]["request_count"],
            0
        );
        assert_eq!(
            store.rates_at(Some("one' OR 1=1 --"), now)?["windows"][0]["totals"]["request_count"],
            0
        );
        assert!(
            store
                .rates_at(Some(&"x".repeat(MAX_RATE_SESSION_ID_BYTES + 1)), now)
                .is_err()
        );
        assert!(store.rates_at(Some("x\ny"), now).is_err());
        Ok(())
    }

    #[test]
    fn rolling_week_and_month_are_bounded_and_session_filtered() -> Result<()> {
        let store = UsageStore::in_memory()?;
        let now = 1_800_000_000_000_i64;
        let day_ms = 86_400_000_i64;
        for (elapsed_ms, session, amount, aiu) in [
            (7 * day_ms, "one", 10, Some(100)),
            (7 * day_ms + 1, "two", 20, None),
            (30 * day_ms, "two", 30, None),
            (30 * day_ms + 1, "one", 40, Some(100)),
            (-1, "one", 50, Some(100)),
        ] {
            let mut item = event("m", session, amount);
            item.created_at_ms = now - elapsed_ms;
            item.total_nano_aiu = aiu;
            store.record(item)?;
        }

        let all = store.rates_at(None, now)?;
        let week = &all["windows"][4];
        assert_eq!(week["id"], "week");
        assert_eq!(week["duration_seconds"], 7 * 86_400);
        assert_eq!(week["totals"]["request_count"], 1);
        assert_eq!(week["totals"]["total_tokens"], 12);
        assert_eq!(week["totals"]["costs"][0]["total_cost_nanos"], 1);
        let month = &all["windows"][5];
        assert_eq!(month["id"], "month");
        assert_eq!(month["duration_seconds"], 30 * 86_400);
        assert_eq!(month["totals"]["request_count"], 3);
        assert_eq!(month["totals"]["total_tokens"], 66);
        assert_eq!(month["totals"]["costs"][0]["total_cost_nanos"], 1);

        let one = store.rates_at(Some("one"), now)?;
        assert_eq!(one["windows"][4]["totals"]["request_count"], 1);
        assert_eq!(one["windows"][5]["totals"]["request_count"], 1);
        let two = store.rates_at(Some("two"), now)?;
        assert_eq!(two["windows"][4]["totals"]["request_count"], 0);
        assert_eq!(two["windows"][5]["totals"]["request_count"], 2);
        assert_eq!(two["windows"][5]["totals"]["total_tokens"], 54);
        assert_eq!(two["windows"][5]["totals"]["costs"], json!([]));
        Ok(())
    }

    #[test]
    fn rolling_rates_persist_and_reopen() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("copilot-rust-rates-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("usage.sqlite");
        {
            let store = UsageStore::open(&path)?;
            store.record(event("model", "session", 12))?;
        }
        {
            let store = UsageStore::open(&path)?;
            let rate = store.rates(Some("session"))?;
            for window in rate["windows"].as_array().unwrap() {
                assert_eq!(window["totals"]["request_count"], 1);
                assert_eq!(window["totals"]["total_tokens"], 14);
                assert_eq!(window["totals"]["costs"], json!([]));
            }
        }
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn events_are_paginated_capped_sorted_and_have_nullable_timing() -> Result<()> {
        let store = UsageStore::in_memory()?;
        let mut first = event("a", "s", 1);
        first.created_at_ms = Utc::now().timestamp_millis() - 5000;
        first.user_agent = "x".repeat(80);
        first.cache_read_input_tokens = 5;
        first.total_nano_aiu = Some(200);
        store.record(first)?;
        let mut second = event("b", "s", 2);
        second.created_at_ms = Utc::now().timestamp_millis() - 1000;
        second.request_outcome = Some("cancelled".into());
        store.record(second)?;
        let p = store.events("week", 1, 1)?;
        assert_eq!(p["total"], 2);
        assert_eq!(p["total_pages"], 2);
        assert_eq!(p["items"][0]["model"], "b");
        assert_eq!(p["items"][0]["output_tokens_per_second"], Value::Null);
        let p = store.events("week", 2, 1)?;
        assert_eq!(p["items"][0]["model"], "a");
        assert_eq!(p["items"][0]["total_nano_aiu"], 200);
        assert_eq!(p["items"][0]["user_agent"].as_str().unwrap().len(), 64);
        assert_eq!(store.events("week", 0, 999)?["page_size"], 100);
        assert_eq!(store.summary("week")?["totals"]["total_nano_aiu"], 200);
        assert_eq!(
            store.summary("week")?["totals"]["costs"][0]["total_cost_nanos"],
            2
        );
        assert_eq!(p["items"][0]["cost"]["source"], "copilot_aiu");
        Ok(())
    }

    #[test]
    fn unknown_and_empty_are_not_fabricated() -> Result<()> {
        let store = UsageStore::in_memory()?;
        store.record(UsageEvent::default())?;
        assert_eq!(store.summary("unknown")?["period"], "today");
        assert_eq!(store.summary("lifetime")?["totals"]["request_count"], 0);
        assert_eq!(store.daily("lifetime")?["days"], json!([]));
        assert_eq!(store.events("lifetime", 1, 20)?["total_pages"], 1);
        let bad = UsageEvent {
            input_tokens: -1,
            ..Default::default()
        };
        assert!(store.record(bad).is_err());
        store.record(UsageEvent {
            total_nano_aiu: Some(0),
            ..Default::default()
        })?;
        assert_eq!(
            store.summary("lifetime")?["totals"]["costs"][0]["total_cost_nanos"],
            0
        );
        Ok(())
    }

    #[test]
    fn failed_requests_are_recorded_without_inventing_usage() -> Result<()> {
        let store = UsageStore::in_memory()?;
        store.record(UsageEvent {
            endpoint: "responses".into(),
            model: "test-model".into(),
            request_id: Some("failed-request".into()),
            request_outcome: Some("error".into()),
            ..Default::default()
        })?;
        let events = store.events("lifetime", 1, 10)?;
        assert_eq!(events["total"], 1);
        assert_eq!(events["items"][0]["request_outcome"], "error");
        assert_eq!(events["items"][0]["total_tokens"], 0);
        assert_eq!(store.summary("lifetime")?["totals"]["request_count"], 1);
        assert_eq!(store.summary("lifetime")?["totals"]["total_tokens"], 0);
        Ok(())
    }

    #[test]
    fn token_details_roundtrip_validate_and_ignore_malformed_storage() -> Result<()> {
        let store = UsageStore::in_memory()?;
        let mut sample = event("a", "s", 3);
        sample.token_details = Some(BTreeMap::from([
            ("output_tokens_details.reasoning_tokens".into(), 5),
            ("cache_creation.ephemeral_5m_input_tokens".into(), 0),
        ]));
        store.record(sample.clone())?;
        let events = store.events("lifetime", 1, 20)?;
        assert_eq!(
            events["items"][0]["token_details"]["output_tokens_details.reasoning_tokens"],
            5
        );
        assert_eq!(
            events["items"][0]["token_details"]["cache_creation.ephemeral_5m_input_tokens"],
            0
        );
        assert_eq!(store.summary("lifetime")?["totals"]["total_tokens"], 5);

        sample.token_details = Some(BTreeMap::from([("bad".into(), -1)]));
        assert!(store.record(sample.clone()).is_err());
        sample.token_details = Some(
            (0..=MAX_DETAIL_FIELDS)
                .map(|i| (format!("k{i}"), 1))
                .collect(),
        );
        assert!(store.record(sample.clone()).is_err());
        sample.token_details = Some(BTreeMap::from([("x".repeat(MAX_DETAIL_KEY_LEN + 1), 1)]));
        assert!(store.record(sample).is_err());

        // A malformed or hostile optional detail column must not hide otherwise
        // valid historical usage rows or turn missing into zero.
        for raw in [
            "{not json".to_owned(),
            "{\"x\":-1}".to_owned(),
            "x".repeat(MAX_TOKEN_DETAILS_JSON_BYTES + 1),
        ] {
            store
                .lock()?
                .execute("UPDATE rust_usage_events SET token_details=?", [raw])?;
            assert_eq!(
                store.events("lifetime", 1, 20)?["items"][0]["token_details"],
                Value::Null
            );
        }
        Ok(())
    }

    #[test]
    fn request_errors_roundtrip_through_bounded_storage() -> Result<()> {
        let store = UsageStore::in_memory()?;
        let mut sample = event("model", "session", 1);
        sample.request_outcome = Some("error".into());
        sample.error_code = Some("invalid_request_body".into());
        sample.error_message = Some("Missing required field: encrypted_content".into());
        store.record(sample)?;
        let item = &store.events("lifetime", 1, 20)?["items"][0];
        assert_eq!(item["error_code"], "invalid_request_body");
        assert_eq!(
            item["error_message"],
            "Missing required field: encrypted_content"
        );
        Ok(())
    }

    #[test]
    fn additive_v1_migration_preserves_rows_and_old_writes() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("copilot-rust-v1-migrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("usage.sqlite");
        let now = Utc::now().timestamp_millis();
        {
            let db = Connection::open(&path)?;
            db.execute_batch("CREATE TABLE rust_usage_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT, created_at_ms INTEGER NOT NULL,
                trace_id TEXT NOT NULL, session_id TEXT NOT NULL, request_id TEXT,
                user_agent TEXT NOT NULL, endpoint TEXT NOT NULL, model TEXT NOT NULL,
                input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
                cache_read_input_tokens INTEGER NOT NULL, cache_creation_input_tokens INTEGER NOT NULL,
                total_tokens INTEGER NOT NULL, total_nano_aiu INTEGER,
                duration_ms INTEGER, first_token_ms INTEGER, request_outcome TEXT
            );
            CREATE INDEX rust_usage_time ON rust_usage_events(created_at_ms, id);
            CREATE INDEX rust_usage_request ON rust_usage_events(request_id);
            PRAGMA application_id=1129337429; PRAGMA user_version=1;")?;
            db.execute("INSERT INTO rust_usage_events(created_at_ms,trace_id,session_id,user_agent,endpoint,model,input_tokens,output_tokens,cache_read_input_tokens,cache_creation_input_tokens,total_tokens) VALUES (?, 'old-trace', 'old-session', '', 'responses', 'old-model', 4, 2, 1, 0, 7)", [now])?;
        }
        {
            let store = UsageStore::open(&path)?;
            let db = store.lock()?;
            let table_count: i64 = db.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='rust_quota_snapshots'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(table_count, 1);
            drop(db);
            let old = store.events("lifetime", 1, 20)?;
            assert_eq!(old["items"][0]["model"], "old-model");
            assert_eq!(old["items"][0]["token_details"], Value::Null);
            let mut sample = event("new-model", "new-session", 3);
            sample.token_details = Some(BTreeMap::from([(
                "output_tokens_details.reasoning_tokens".into(),
                2,
            )]));
            store.record(sample)?;
        }
        // Simulate the original binary's INSERT with no new column; SQLite
        // must continue to accept it with the original user_version and app ID.
        {
            let db = Connection::open(&path)?;
            assert_eq!(
                db.pragma_query_value(None, "application_id", |row| row.get::<_, i64>(0))?,
                APPLICATION_ID
            );
            assert_eq!(
                db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
                SCHEMA_VERSION
            );
            db.execute("INSERT INTO rust_usage_events(created_at_ms,trace_id,session_id,user_agent,endpoint,model,input_tokens,output_tokens,cache_read_input_tokens,cache_creation_input_tokens,total_tokens) VALUES (?, 'old-writer', '', '', 'responses', 'later-old', 2, 1, 0, 0, 3)", [now])?;
        }
        {
            let store = UsageStore::open(&path)?;
            let events = store.events("lifetime", 1, 20)?;
            assert_eq!(events["total"], 3);
            let rows = events["items"].as_array().unwrap();
            let old = rows.iter().find(|row| row["model"] == "old-model").unwrap();
            assert_eq!(old["input_tokens"], 4);
            assert_eq!(old["token_details"], Value::Null);
            let later = rows.iter().find(|row| row["model"] == "later-old").unwrap();
            assert_eq!(later["token_details"], Value::Null);
            let new = rows.iter().find(|row| row["model"] == "new-model").unwrap();
            assert_eq!(
                new["token_details"]["output_tokens_details.reasoning_tokens"],
                2
            );
        }
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn refuses_incompatible_detail_column_without_mutating_database() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "copilot-rust-v1-incompatible-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&dir)?;
        let path = dir.join("usage.sqlite");
        let db = Connection::open(&path)?;
        db.execute_batch(
            "CREATE TABLE rust_usage_events (
            id INTEGER PRIMARY KEY, created_at_ms INTEGER NOT NULL,
            trace_id TEXT NOT NULL, session_id TEXT NOT NULL, request_id TEXT,
            user_agent TEXT NOT NULL, endpoint TEXT NOT NULL, model TEXT NOT NULL,
            input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL,
            cache_read_input_tokens INTEGER NOT NULL, cache_creation_input_tokens INTEGER NOT NULL,
            total_tokens INTEGER NOT NULL, total_nano_aiu INTEGER,
            duration_ms INTEGER, first_token_ms INTEGER, request_outcome TEXT,
            token_details INTEGER NOT NULL
        );
        INSERT INTO rust_usage_events(created_at_ms,trace_id,session_id,user_agent,endpoint,model,input_tokens,output_tokens,cache_read_input_tokens,cache_creation_input_tokens,total_tokens,token_details) VALUES (10,'t','s','','responses','m',1,2,0,0,3,99);
        PRAGMA application_id=1129337429; PRAGMA user_version=1;",
        )?;
        drop(db);
        assert!(UsageStore::open(&path).is_err());
        let db = Connection::open(&path)?;
        assert_eq!(
            db.query_row("SELECT token_details FROM rust_usage_events", [], |row| row
                .get::<_, i64>(0))?,
            99
        );
        assert_eq!(
            db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            SCHEMA_VERSION
        );
        assert_eq!(
            db.pragma_query_value(None, "application_id", |row| row.get::<_, i64>(0))?,
            APPLICATION_ID
        );
        drop(db);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn reopen_persists_and_foreign_databases_are_untouched() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("copilot-rust-usage-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("rust.db");
        {
            let store = UsageStore::open(&path)?;
            store.record(event("a", "s", 42))?;
        }
        {
            let store = UsageStore::open(&path)?;
            assert_eq!(store.summary("lifetime")?["totals"]["input_tokens"], 42);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path)?.permissions().mode() & 0o777,
                0o600
            );
        }
        let foreign = dir.join("upstream.db");
        {
            let db = Connection::open(&foreign)?;
            db.execute_batch("CREATE TABLE token_usage_events(id INTEGER PRIMARY KEY); INSERT INTO token_usage_events VALUES (123)")?;
        }
        assert!(UsageStore::open(&foreign).is_err());
        let db = Connection::open(&foreign)?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM token_usage_events", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            db.pragma_query_value(None, "application_id", |r| r.get::<_, i64>(0))?,
            0
        );
        drop(db);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn duplicate_request_timing_is_not_falsely_attributed() -> Result<()> {
        let store = UsageStore::in_memory()?;
        let mut one = event("a", "s", 3);
        let mut two = event("b", "s", 7);
        one.request_id = Some("same".into());
        two.request_id = Some("same".into());
        store.record(one)?;
        store.record(two)?;
        let summary = store.summary("today")?;
        assert!(
            summary["byModel"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v["average_first_token_ms"].is_null()
                    && v["output_tokens_per_second"].is_null())
        );
        assert!(
            store.events("today", 1, 20)?["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|v| v["output_tokens_per_second"].is_null())
        );
        Ok(())
    }
}
