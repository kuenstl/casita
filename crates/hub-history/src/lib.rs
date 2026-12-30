//! SQLite history of state changes, plus the last known state of every
//! entity so the hub has something to show right after a restart, and the
//! audit log of command attempts.

use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use hub_core::command::{Command, CommandRecord};
use hub_core::entity::{Entity, EntityId, EntityInfo, EntityState, Timestamp};
use hub_core::notify::{Notification, PushSubscription};
use hub_core::shutdown::Shutdown;
use hub_core::status::Reporter;
use hub_core::store::{Change, Event, StateStore};
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

/// Rows are written at most this long after the change happened.
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);
const MAX_BATCH: usize = 500;
const PURGE_INTERVAL: Duration = Duration::from_secs(3600);
/// How often the hub notes that it is running: how exactly the time of a
/// crash or power cut is known afterwards. Also finds out about a database
/// that cannot be written while no device reports anything.
const ALIVE_INTERVAL: Duration = Duration::from_secs(60);
pub const DEFAULT_LIMIT: u32 = 1000;
pub const MAX_LIMIT: u32 = 10_000;

const SCHEMA: &[&str] = &[
    // Latest info and state per entity; what the hub restores from.
    "CREATE TABLE IF NOT EXISTS entities (
        id           TEXT PRIMARY KEY,
        info         TEXT NOT NULL,
        state        TEXT,
        last_changed INTEGER,
        last_seen    INTEGER
    ) WITHOUT ROWID",
    // One row per change of state or availability.
    "CREATE TABLE IF NOT EXISTS history (
        entity_id TEXT    NOT NULL,
        ts        INTEGER NOT NULL,
        state     TEXT,
        available INTEGER NOT NULL,
        PRIMARY KEY (entity_id, ts)
    ) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS history_ts ON history (ts)",
    // Audit log: one row per command attempt, sent or not.
    "CREATE TABLE IF NOT EXISTS commands (
        seq       INTEGER PRIMARY KEY AUTOINCREMENT,
        ts        INTEGER NOT NULL,
        source    TEXT    NOT NULL,
        entity_id TEXT    NOT NULL,
        action    TEXT    NOT NULL,
        result    TEXT    NOT NULL,
        detail    TEXT
    )",
    "CREATE INDEX IF NOT EXISTS commands_ts ON commands (ts)",
    "CREATE TABLE IF NOT EXISTS notifications (
        seq    INTEGER PRIMARY KEY AUTOINCREMENT,
        ts     INTEGER NOT NULL,
        source TEXT    NOT NULL,
        title  TEXT    NOT NULL,
        body   TEXT    NOT NULL
    )",
    // Pictures that came with a notification (camera snapshots).
    "CREATE TABLE IF NOT EXISTS pictures (
        id   TEXT PRIMARY KEY,
        ts   INTEGER NOT NULL,
        jpeg BLOB    NOT NULL
    ) WITHOUT ROWID",
    // Browsers that asked for Web Push.
    "CREATE TABLE IF NOT EXISTS push_subscriptions (
        endpoint TEXT PRIMARY KEY,
        p256dh   TEXT    NOT NULL,
        auth     TEXT    NOT NULL,
        created  INTEGER NOT NULL
    ) WITHOUT ROWID",
    // One row per start of the hub. Without `ended` it did not get to say
    // goodbye.
    "CREATE TABLE IF NOT EXISTS runs (
        seq        INTEGER PRIMARY KEY AUTOINCREMENT,
        version    TEXT    NOT NULL,
        started    INTEGER NOT NULL,
        last_alive INTEGER NOT NULL,
        ended      INTEGER,
        failure    TEXT
    )",
];

/// How many pictures are kept; the oldest go first.
pub const MAX_PICTURES: u32 = 50;

/// More browsers than any household has; a bound on what a stolen token
/// could make the hub store and send.
pub const MAX_PUSH_SUBSCRIPTIONS: u32 = 50;

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("history database: {0}")]
    Database(#[from] sqlx::Error),
}

/// One point in an entity's history.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoryPoint {
    pub ts: Timestamp,
    pub state: Option<EntityState>,
    pub available: bool,
}

/// Selects part of an entity's history. Bounds are inclusive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryQuery {
    pub from: Option<Timestamp>,
    pub to: Option<Timestamp>,
    /// Maximum number of points; the most recent ones win. Defaults to
    /// [`DEFAULT_LIMIT`] and is capped at [`MAX_LIMIT`].
    pub limit: Option<u32>,
}

/// How one run of the hub ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The run that is asking.
    Running,
    /// Stopped on request.
    Stopped,
    /// Gave up because of an error it could still record.
    Failed,
    /// Just gone: killed, crashed, or the power went.
    Lost,
}

/// From one start of the hub to its end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Run {
    pub version: String,
    pub started: Timestamp,
    /// The end, or for a lost run the last sign of life.
    pub last_alive: Timestamp,
    pub outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

#[derive(Debug, Clone)]
pub struct History {
    pool: SqlitePool,
    /// The row of this run in `runs`.
    run: Arc<OnceLock<i64>>,
    status: Reporter,
}

fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

impl History {
    /// Opens (creating if needed) the database in WAL mode.
    pub async fn open(path: &Path) -> Result<Self, HistoryError> {
        let options = SqliteConnectOptions::from_str("sqlite:")?
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            // Safe with WAL: a power cut can lose the last moments but
            // never corrupts the file.
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        for statement in SCHEMA {
            sqlx::query(*statement).execute(&pool).await?;
        }
        // Databases from before notifications could carry these.
        let columns = sqlx::query("SELECT name FROM pragma_table_info('notifications')")
            .fetch_all(&pool)
            .await?;
        for (column, add) in [
            (
                "picture",
                "ALTER TABLE notifications ADD COLUMN picture TEXT",
            ),
            (
                "recording",
                "ALTER TABLE notifications ADD COLUMN recording TEXT",
            ),
        ] {
            let there = columns.iter().any(|row| {
                row.try_get::<String, _>("name")
                    .is_ok_and(|name| name == column)
            });
            if !there {
                sqlx::query(add).execute(&pool).await?;
            }
        }
        Ok(Self {
            pool,
            run: Arc::default(),
            status: Reporter::default(),
        })
    }

    /// Copies the database at `from`, also while a hub is writing to it.
    /// `to` must not exist yet.
    pub async fn copy(from: &Path, to: &Path) -> Result<(), HistoryError> {
        let options = SqliteConnectOptions::from_str("sqlite:")?
            .filename(from)
            .read_only(true)
            .busy_timeout(Duration::from_secs(30));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        sqlx::query("VACUUM INTO ?")
            .bind(to.to_string_lossy().into_owned())
            .execute(&pool)
            .await?;
        pool.close().await;
        Ok(())
    }

    /// Reports whether the database can be written, and what was lost when
    /// it could not.
    pub fn with_status(mut self, status: Reporter) -> Self {
        self.status = status;
        self
    }

    /// Notes that the hub has started. From here on [`Self::runs`] knows
    /// which run is the current one.
    pub async fn begin_run(&self, version: &str) -> Result<(), HistoryError> {
        let now = Timestamp::now().millis();
        let done = sqlx::query("INSERT INTO runs (version, started, last_alive) VALUES (?, ?, ?)")
            .bind(version)
            .bind(now)
            .bind(now)
            .execute(&self.pool)
            .await?;
        let _ = self.run.set(done.last_insert_rowid());
        Ok(())
    }

    async fn note_alive(&self) {
        let Some(run) = self.run.get() else {
            return;
        };
        let done = sqlx::query("UPDATE runs SET last_alive = ? WHERE seq = ?")
            .bind(Timestamp::now().millis())
            .bind(run)
            .execute(&self.pool)
            .await;
        match done {
            Ok(_) => self.status.up(),
            Err(err) => {
                error!("history: cannot be written: {err}");
                self.status.down(err.to_string());
            }
        }
    }

    /// Notes that the hub is about to stop, and why if not on request.
    pub async fn end_run(&self, failure: Option<&str>) -> Result<(), HistoryError> {
        let now = Timestamp::now().millis();
        sqlx::query("UPDATE runs SET last_alive = ?, ended = ?, failure = ? WHERE seq = ?")
            .bind(now)
            .bind(now)
            .bind(failure)
            .bind(self.run.get())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The latest runs, newest first.
    pub async fn runs(&self, limit: u32) -> Result<Vec<Run>, HistoryError> {
        let rows = sqlx::query(
            "SELECT seq, version, started, last_alive, ended, failure FROM runs
             ORDER BY seq DESC LIMIT ?",
        )
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let seq: i64 = row.try_get("seq")?;
                let ended: Option<i64> = row.try_get("ended")?;
                let failure: Option<String> = row.try_get("failure")?;
                Ok(Run {
                    version: row.try_get("version")?,
                    started: Timestamp(row.try_get("started")?),
                    last_alive: Timestamp(row.try_get("last_alive")?),
                    outcome: match (ended, &failure) {
                        (Some(_), Some(_)) => Outcome::Failed,
                        (Some(_), None) => Outcome::Stopped,
                        (None, _) if self.run.get() == Some(&seq) => Outcome::Running,
                        (None, _) => Outcome::Lost,
                    },
                    failure,
                })
            })
            .collect()
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    /// Loads every known entity into the store with its last state. They
    /// stay unavailable until an adapter confirms them. Returns the count.
    pub async fn restore_into(&self, store: &StateStore) -> Result<usize, HistoryError> {
        let rows = sqlx::query("SELECT id, info, state, last_changed, last_seen FROM entities")
            .fetch_all(&self.pool)
            .await?;
        let mut restored = 0;
        for row in rows {
            let id: String = row.try_get("id")?;
            let info: String = row.try_get("info")?;
            let Ok(info) = serde_json::from_str::<EntityInfo>(&info) else {
                warn!(entity = %id, "skipping unreadable entity in history database");
                continue;
            };
            let state: Option<String> = row.try_get("state")?;
            store.restore(Entity {
                info,
                state: state.and_then(|s| serde_json::from_str(&s).ok()),
                available: false,
                last_changed: row
                    .try_get::<Option<i64>, _>("last_changed")?
                    .map(Timestamp),
                last_seen: row.try_get::<Option<i64>, _>("last_seen")?.map(Timestamp),
            });
            restored += 1;
        }
        Ok(restored)
    }

    /// History of one entity, oldest first.
    pub async fn query(
        &self,
        id: &EntityId,
        query: HistoryQuery,
    ) -> Result<Vec<HistoryPoint>, HistoryError> {
        let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let rows = sqlx::query(
            "SELECT ts, state, available FROM history
             WHERE entity_id = ? AND ts >= ? AND ts <= ?
             ORDER BY ts DESC LIMIT ?",
        )
        .bind(id.as_str())
        .bind(query.from.map_or(i64::MIN, Timestamp::millis))
        .bind(query.to.map_or(i64::MAX, Timestamp::millis))
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;
        let mut points = Vec::with_capacity(rows.len());
        for row in rows.into_iter().rev() {
            let state: Option<String> = row.try_get("state")?;
            points.push(HistoryPoint {
                ts: Timestamp(row.try_get("ts")?),
                state: state.and_then(|s| serde_json::from_str(&s).ok()),
                available: row.try_get::<i64, _>("available")? != 0,
            });
        }
        Ok(points)
    }

    /// Deletes history and audit rows older than `cutoff`. Returns the
    /// number of rows.
    pub async fn purge_before(&self, cutoff: Timestamp) -> Result<u64, HistoryError> {
        let mut rows = 0;
        for statement in [
            "DELETE FROM history WHERE ts < ?",
            "DELETE FROM commands WHERE ts < ?",
            "DELETE FROM pictures WHERE ts < ?",
            "DELETE FROM notifications WHERE ts < ?",
            "DELETE FROM runs WHERE last_alive < ?",
        ] {
            let done = sqlx::query(statement)
                .bind(cutoff.millis())
                .execute(&self.pool)
                .await?;
            rows += done.rows_affected();
        }
        Ok(rows)
    }

    /// Appends one command attempt to the audit log.
    pub async fn write_command(&self, record: &CommandRecord) -> Result<(), HistoryError> {
        sqlx::query(
            "INSERT INTO commands (ts, source, entity_id, action, result, detail)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(record.at.millis())
        .bind(&record.source)
        .bind(record.command.entity.as_str())
        .bind(to_json(&record.command.action))
        .bind(&record.result)
        .bind(&record.detail)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The most recent command attempts, newest first.
    pub async fn commands(&self, limit: Option<u32>) -> Result<Vec<CommandRecord>, HistoryError> {
        let limit = limit.unwrap_or(100).clamp(1, MAX_LIMIT);
        let rows = sqlx::query(
            "SELECT ts, source, entity_id, action, result, detail FROM commands
             ORDER BY seq DESC LIMIT ?",
        )
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            let entity: String = row.try_get("entity_id")?;
            let action: String = row.try_get("action")?;
            let (Ok(entity), Ok(action)) =
                (EntityId::parse(&entity), serde_json::from_str(&action))
            else {
                continue;
            };
            records.push(CommandRecord {
                at: Timestamp(row.try_get("ts")?),
                source: row.try_get("source")?,
                command: Command { entity, action },
                result: row.try_get("result")?,
                detail: row.try_get("detail")?,
            });
        }
        Ok(records)
    }

    pub async fn write_notification(
        &self,
        notification: &Notification,
    ) -> Result<(), HistoryError> {
        sqlx::query(
            "INSERT INTO notifications (ts, source, title, body, picture, recording)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(notification.at.millis())
        .bind(&notification.source)
        .bind(&notification.title)
        .bind(&notification.body)
        .bind(&notification.picture)
        .bind(&notification.recording)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Stores a picture under `id` and drops the oldest beyond
    /// [`MAX_PICTURES`].
    pub async fn write_picture(
        &self,
        id: &str,
        at: Timestamp,
        jpeg: &[u8],
    ) -> Result<(), HistoryError> {
        sqlx::query("INSERT OR REPLACE INTO pictures (id, ts, jpeg) VALUES (?, ?, ?)")
            .bind(id)
            .bind(at.millis())
            .bind(jpeg)
            .execute(&self.pool)
            .await?;
        sqlx::query(
            "DELETE FROM pictures WHERE id NOT IN
                (SELECT id FROM pictures ORDER BY ts DESC, id LIMIT ?)",
        )
        .bind(i64::from(MAX_PICTURES))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn picture(&self, id: &str) -> Result<Option<Vec<u8>>, HistoryError> {
        let row = sqlx::query("SELECT jpeg FROM pictures WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(match row {
            Some(row) => Some(row.try_get("jpeg")?),
            None => None,
        })
    }

    /// The most recent notifications, newest first.
    pub async fn notifications(
        &self,
        limit: Option<u32>,
    ) -> Result<Vec<Notification>, HistoryError> {
        let limit = limit.unwrap_or(50).clamp(1, MAX_LIMIT);
        let rows = sqlx::query(
            // A picture that has been dropped since is not offered.
            "SELECT ts, source, title, body, recording,
                    (SELECT id FROM pictures WHERE id = notifications.picture) AS picture
             FROM notifications ORDER BY seq DESC LIMIT ?",
        )
        .bind(i64::from(limit))
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(Notification {
                    at: Timestamp(row.try_get("ts")?),
                    source: row.try_get("source")?,
                    title: row.try_get("title")?,
                    body: row.try_get("body")?,
                    picture: row.try_get("picture")?,
                    recording: row.try_get("recording")?,
                    picture_data: None,
                })
            })
            .collect()
    }

    /// Stores a browser's push subscription, replacing an older one for
    /// the same endpoint. Returns false when the table is full.
    pub async fn save_push_subscription(
        &self,
        subscription: &PushSubscription,
    ) -> Result<bool, HistoryError> {
        let done = sqlx::query(
            "INSERT INTO push_subscriptions (endpoint, p256dh, auth, created)
             SELECT ?1, ?2, ?3, ?4
             WHERE (SELECT COUNT(*) FROM push_subscriptions) < ?5
                OR EXISTS (SELECT 1 FROM push_subscriptions WHERE endpoint = ?1)
             ON CONFLICT (endpoint) DO UPDATE SET p256dh = ?2, auth = ?3",
        )
        .bind(&subscription.endpoint)
        .bind(&subscription.p256dh)
        .bind(&subscription.auth)
        .bind(Timestamp::now().millis())
        .bind(i64::from(MAX_PUSH_SUBSCRIPTIONS))
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Returns whether there was one to delete.
    pub async fn delete_push_subscription(&self, endpoint: &str) -> Result<bool, HistoryError> {
        let done = sqlx::query("DELETE FROM push_subscriptions WHERE endpoint = ?")
            .bind(endpoint)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    pub async fn push_subscriptions(&self) -> Result<Vec<PushSubscription>, HistoryError> {
        let rows = sqlx::query(
            "SELECT endpoint, p256dh, auth FROM push_subscriptions ORDER BY created, endpoint",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(PushSubscription {
                    endpoint: row.try_get("endpoint")?,
                    p256dh: row.try_get("p256dh")?,
                    auth: row.try_get("auth")?,
                })
            })
            .collect()
    }

    async fn audit(&self, record: &CommandRecord) {
        if let Err(err) = self.write_command(record).await {
            error!("audit log: write failed: {err}");
            self.status.down(err.to_string());
            self.status.lost(1);
        }
    }

    /// Writes a batch of events in one transaction.
    pub async fn write(&self, events: &[Event]) -> Result<(), HistoryError> {
        if events.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        for event in events {
            match event {
                Event::Removed { id } => {
                    // Its history stays until retention removes it.
                    sqlx::query("DELETE FROM entities WHERE id = ?")
                        .bind(id.as_str())
                        .execute(&mut *tx)
                        .await?;
                }
                Event::Changed { change, entity } => {
                    let state = entity.state.as_ref().map(to_json);
                    sqlx::query(
                        "INSERT INTO entities (id, info, state, last_changed, last_seen)
                         VALUES (?, ?, ?, ?, ?)
                         ON CONFLICT (id) DO UPDATE SET info = excluded.info,
                            state = excluded.state, last_changed = excluded.last_changed,
                            last_seen = excluded.last_seen",
                    )
                    .bind(entity.info.id.as_str())
                    .bind(to_json(&entity.info))
                    .bind(&state)
                    .bind(entity.last_changed.map(Timestamp::millis))
                    .bind(entity.last_seen.map(Timestamp::millis))
                    .execute(&mut *tx)
                    .await?;

                    let (Change::State | Change::Availability, Some(at)) =
                        (change, entity.last_changed)
                    else {
                        continue;
                    };
                    // Two changes in the same millisecond: the later wins.
                    sqlx::query(
                        "INSERT OR REPLACE INTO history (entity_id, ts, state, available)
                         VALUES (?, ?, ?, ?)",
                    )
                    .bind(entity.info.id.as_str())
                    .bind(at.millis())
                    .bind(&state)
                    .bind(entity.available)
                    .execute(&mut *tx)
                    .await?;
                }
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Starts the task that records every change on the store's bus and
    /// every command attempt on `audit`, notes that the hub is alive, and
    /// enforces retention. The subscription is taken before this returns,
    /// so nothing that happens afterwards is missed. On shutdown it writes
    /// what is still queued, then stops.
    pub fn spawn_writer(
        &self,
        store: &StateStore,
        audit: Option<broadcast::Receiver<CommandRecord>>,
        retention: Duration,
        shutdown: Shutdown,
    ) -> JoinHandle<()> {
        let history = self.clone();
        let store = store.clone();
        let mut events = store.subscribe();
        let mut audit = audit;
        tokio::spawn(async move {
            let mut batch: Vec<Event> = Vec::new();
            let mut flush = tokio::time::interval(FLUSH_INTERVAL);
            let mut purge = tokio::time::interval(PURGE_INTERVAL);
            let mut alive = tokio::time::interval(ALIVE_INTERVAL);
            loop {
                let mut stop = false;
                tokio::select! {
                    biased;
                    _ = shutdown.requested() => {
                        while let Ok(event) = events.try_recv() {
                            batch.push(event);
                        }
                        while let Some(Ok(record)) = audit.as_mut().map(|rx| rx.try_recv()) {
                            history.audit(&record).await;
                        }
                        stop = true;
                    }
                    record = async {
                        match audit.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        match record {
                            Ok(record) => history.audit(&record).await,
                            Err(RecvError::Lagged(missed)) => {
                                warn!(missed, "audit log fell behind");
                                history.status.lost(missed);
                            }
                            Err(RecvError::Closed) => audit = None,
                        }
                        continue;
                    }
                    event = events.recv() => match event {
                        Ok(event) => {
                            batch.push(event);
                            if batch.len() < MAX_BATCH {
                                continue;
                            }
                        }
                        Err(RecvError::Lagged(missed)) => {
                            // Fall back to what the store holds now; the
                            // intermediate changes are lost.
                            warn!(missed, "history writer fell behind");
                            history.status.lost(missed);
                            batch.extend(store.list().into_iter().map(|entity| Event::Changed {
                                change: Change::State,
                                entity,
                            }));
                        }
                        Err(RecvError::Closed) => stop = true,
                    },
                    _ = flush.tick() => {}
                    _ = alive.tick() => history.note_alive().await,
                    _ = purge.tick() => {
                        let cutoff = Timestamp(
                            Timestamp::now().millis() - retention.as_millis() as i64,
                        );
                        match history.purge_before(cutoff).await {
                            Ok(0) => {}
                            Ok(rows) => info!(rows, "history: purged old rows"),
                            Err(err) => error!("history: purge failed: {err}"),
                        }
                    }
                }
                if !batch.is_empty() {
                    match history.write(&batch).await {
                        Ok(()) => {
                            debug!(events = batch.len(), "history: written");
                            history.status.up();
                        }
                        // Dropping the batch beats growing without bound
                        // while the disk is full or the file is locked.
                        Err(err) => {
                            error!(lost = batch.len(), "history: write failed: {err}");
                            history.status.down(err.to_string());
                            history.status.lost(batch.len() as u64);
                        }
                    }
                    batch.clear();
                }
                if stop {
                    break;
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hub_core::entity::{DeviceInfo, EntityKind, SensorValue};
    use hub_core::shutdown;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDb(PathBuf);

    impl TempDb {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let name = format!(
                "casita-history-{}-{}.db",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            );
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    fn info(key: &str) -> EntityInfo {
        EntityInfo {
            id: EntityId::new("test", "dev", key),
            kind: EntityKind::Sensor,
            name: format!("Test {key}"),
            device: DeviceInfo {
                name: "Dev".into(),
                manufacturer: None,
                model: Some("M1".into()),
            },
            class: Some("humidity".into()),
            unit: Some("%".into()),
            commands: Vec::new(),
        }
    }

    fn number(value: f64) -> EntityState {
        EntityState::Sensor {
            value: SensorValue::Number(value),
        }
    }

    /// Applies changes to a store and returns the events they produced.
    fn record(store: &StateStore, changes: impl FnOnce(&StateStore)) -> Vec<Event> {
        let mut rx = store.subscribe();
        changes(store);
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn values(points: &[HistoryPoint]) -> Vec<(i64, Option<f64>, bool)> {
        points
            .iter()
            .map(|p| {
                let value = match &p.state {
                    Some(EntityState::Sensor {
                        value: SensorValue::Number(n),
                    }) => Some(*n),
                    _ => None,
                };
                (p.ts.millis(), value, p.available)
            })
            .collect()
    }

    #[tokio::test]
    async fn records_state_and_availability_changes() {
        let db = TempDb::new();
        let history = History::open(&db.0).await.unwrap();
        let store = StateStore::default();
        let humidity = info("humidity");
        let events = record(&store, |store| {
            store.upsert(humidity.clone());
            store
                .set_state(&humidity.id, number(50.0), Timestamp(100))
                .unwrap();
            store
                .set_state(&humidity.id, number(50.0), Timestamp(150))
                .unwrap();
            store
                .set_state(&humidity.id, number(52.5), Timestamp(200))
                .unwrap();
            store
                .set_available(&humidity.id, false, Timestamp(300))
                .unwrap();
        });
        history.write(&events).await.unwrap();

        let points = history
            .query(&humidity.id, HistoryQuery::default())
            .await
            .unwrap();
        assert_eq!(
            values(&points),
            [
                (100, Some(50.0), true),
                (200, Some(52.5), true),
                (300, Some(52.5), false)
            ],
            "the unchanged report at t=150 must not create a row"
        );
        let other = EntityId::new("test", "dev", "other");
        assert!(
            history
                .query(&other, HistoryQuery::default())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn query_range_and_limit() {
        let db = TempDb::new();
        let history = History::open(&db.0).await.unwrap();
        let store = StateStore::default();
        let humidity = info("humidity");
        let events = record(&store, |store| {
            store.upsert(humidity.clone());
            for i in 1..=10 {
                store
                    .set_state(
                        &humidity.id,
                        number(f64::from(i)),
                        Timestamp(i64::from(i) * 100),
                    )
                    .unwrap();
            }
        });
        history.write(&events).await.unwrap();
        let query = |from: Option<i64>, to: Option<i64>, limit: Option<u32>| {
            let history = history.clone();
            let id = humidity.id.clone();
            async move {
                let query = HistoryQuery {
                    from: from.map(Timestamp),
                    to: to.map(Timestamp),
                    limit,
                };
                let points = history.query(&id, query).await.unwrap();
                points.iter().map(|p| p.ts.millis()).collect::<Vec<_>>()
            }
        };
        assert_eq!(query(Some(300), Some(500), None).await, [300, 400, 500]);
        assert_eq!(query(Some(900), None, None).await, [900, 1000]);
        assert_eq!(query(None, Some(200), None).await, [100, 200]);
        assert_eq!(
            query(None, None, Some(3)).await,
            [800, 900, 1000],
            "limit keeps the newest"
        );
        assert_eq!(
            query(None, None, Some(0)).await,
            [1000],
            "limit is at least 1"
        );
        assert_eq!(query(Some(5000), None, None).await, Vec::<i64>::new());
    }

    #[tokio::test]
    async fn retention_purges_only_old_rows() {
        let db = TempDb::new();
        let history = History::open(&db.0).await.unwrap();
        let store = StateStore::default();
        let humidity = info("humidity");
        let events = record(&store, |store| {
            store.upsert(humidity.clone());
            for ts in [100, 200, 300] {
                store
                    .set_state(&humidity.id, number(ts as f64), Timestamp(ts))
                    .unwrap();
            }
        });
        history.write(&events).await.unwrap();

        assert_eq!(history.purge_before(Timestamp(250)).await.unwrap(), 2);
        let points = history
            .query(&humidity.id, HistoryQuery::default())
            .await
            .unwrap();
        assert_eq!(values(&points), [(300, Some(300.0), true)]);
        assert_eq!(history.purge_before(Timestamp(250)).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn last_state_survives_a_restart_even_after_purge() {
        let db = TempDb::new();
        let humidity = info("humidity");
        let gone = info("gone");
        {
            let history = History::open(&db.0).await.unwrap();
            let store = StateStore::default();
            let events = record(&store, |store| {
                store.upsert(humidity.clone());
                store.upsert(gone.clone());
                store
                    .set_state(&humidity.id, number(61.0), Timestamp(100))
                    .unwrap();
                store
                    .set_state(&humidity.id, number(61.0), Timestamp(180))
                    .unwrap();
                store.remove(&gone.id);
            });
            history.write(&events).await.unwrap();
            // An unchanged report is not an event; last_seen in the
            // database is from the last change that was.
            history.purge_before(Timestamp(i64::MAX)).await.unwrap();
            history.close().await;
        }

        let history = History::open(&db.0).await.unwrap();
        let store = StateStore::default();
        assert_eq!(history.restore_into(&store).await.unwrap(), 1);
        let entity = store.get(&humidity.id).unwrap();
        assert_eq!(entity.info, humidity);
        assert_eq!(entity.state, Some(number(61.0)));
        assert!(
            !entity.available,
            "restored entities wait for their adapter"
        );
        assert_eq!(entity.last_changed, Some(Timestamp(100)));
        assert!(store.get(&gone.id).is_none());
    }

    #[tokio::test]
    async fn writer_task_records_live_changes_and_flushes_on_shutdown() {
        let db = TempDb::new();
        let history = History::open(&db.0).await.unwrap();
        let store = StateStore::default();
        let (trigger, shutdown) = shutdown::channel();
        let writer = history.spawn_writer(&store, None, Duration::from_secs(86_400), shutdown);

        let humidity = info("humidity");
        store.upsert(humidity.clone());
        store
            .set_state(&humidity.id, number(40.0), Timestamp::now())
            .unwrap();

        // Shut down immediately: the queued change must still be written.
        trigger.trigger();
        tokio::time::timeout(Duration::from_secs(5), writer)
            .await
            .unwrap()
            .unwrap();
        let points = history
            .query(&humidity.id, HistoryQuery::default())
            .await
            .unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].state, Some(number(40.0)));
    }

    #[tokio::test]
    async fn writer_purges_rows_older_than_retention() {
        let db = TempDb::new();
        let history = History::open(&db.0).await.unwrap();
        let store = StateStore::default();
        let humidity = info("humidity");
        let now = Timestamp::now().millis();
        let events = record(&store, |store| {
            store.upsert(humidity.clone());
            store
                .set_state(&humidity.id, number(1.0), Timestamp(now - 3 * 86_400_000))
                .unwrap();
            store
                .set_state(&humidity.id, number(2.0), Timestamp(now - 3_600_000))
                .unwrap();
        });
        history.write(&events).await.unwrap();

        let (trigger, shutdown) = shutdown::channel();
        // The purge runs once right at start, then hourly.
        let writer = history.spawn_writer(&store, None, Duration::from_secs(86_400), shutdown);
        let purged = async {
            loop {
                let points = history
                    .query(&humidity.id, HistoryQuery::default())
                    .await
                    .unwrap();
                if points.len() == 1 {
                    return points;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let points = tokio::time::timeout(Duration::from_secs(5), purged)
            .await
            .unwrap();
        assert_eq!(points[0].state, Some(number(2.0)));
        trigger.trigger();
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn runs_remember_how_they_ended() {
        let db = TempDb::new();
        for failure in [None, Some(None), Some(Some("port in use"))] {
            let history = History::open(&db.0).await.unwrap();
            history.begin_run("0.1.0").await.unwrap();
            assert_eq!(history.runs(1).await.unwrap()[0].outcome, Outcome::Running);
            // `None`: the power goes before the hub can say anything.
            if let Some(failure) = failure {
                history.end_run(failure).await.unwrap();
            }
            history.close().await;
        }

        let history = History::open(&db.0).await.unwrap();
        history.begin_run("0.2.0").await.unwrap();
        let runs = history.runs(10).await.unwrap();
        let outcomes: Vec<_> = runs.iter().map(|run| run.outcome).collect();
        assert_eq!(
            outcomes,
            [
                Outcome::Running,
                Outcome::Failed,
                Outcome::Stopped,
                Outcome::Lost
            ]
        );
        assert_eq!(runs[1].failure.as_deref(), Some("port in use"));
        assert_eq!(runs[0].version, "0.2.0");

        // Old runs go with the retention, the current one stays.
        let cutoff = runs[0].started;
        tokio::time::sleep(Duration::from_millis(5)).await;
        history.note_alive().await;
        history
            .purge_before(Timestamp(cutoff.millis() + 1))
            .await
            .unwrap();
        assert_eq!(history.runs(10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_database_that_cannot_be_written_is_reported_with_what_was_lost() {
        use hub_core::status::{PartState, StatusBoard};
        let db = TempDb::new();
        let board = StatusBoard::default();
        let history = History::open(&db.0)
            .await
            .unwrap()
            .with_status(board.part("history"));
        let store = StateStore::default();
        let (trigger, shutdown) = shutdown::channel();
        let writer = history.spawn_writer(&store, None, Duration::from_secs(86_400), shutdown);
        // Stands in for a full disk: the table takes no more rows.
        let refuse = "CREATE TRIGGER full BEFORE INSERT ON entities
                      BEGIN SELECT RAISE(FAIL, 'disk is full'); END";
        sqlx::query(refuse).execute(&history.pool).await.unwrap();
        store.upsert(info("humidity"));

        let part = |want: PartState| {
            let board = board.clone();
            async move {
                let wait = async {
                    while board.list()[0].state != want {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(5), wait)
                    .await
                    .unwrap();
                board.list().remove(0)
            }
        };
        let down = part(PartState::Down).await;
        assert_eq!(down.lost, 1);
        assert!(down.last_problem.unwrap().message.contains("disk is full"));

        sqlx::query("DROP TRIGGER full")
            .execute(&history.pool)
            .await
            .unwrap();
        store.upsert(info("temperature"));
        assert_eq!(part(PartState::Up).await.lost, 1);
        trigger.trigger();
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn database_uses_wal() {
        let db = TempDb::new();
        let history = History::open(&db.0).await.unwrap();
        let mode: String = sqlx::query("PRAGMA journal_mode")
            .fetch_one(&history.pool)
            .await
            .unwrap()
            .get(0);
        assert_eq!(mode, "wal");
    }

    #[tokio::test]
    async fn command_attempts_are_logged_and_purged() {
        use hub_core::command::{Action, CommandGate, CommandRouter};
        let db = TempDb::new();
        let history = History::open(&db.0).await.unwrap();
        let store = StateStore::default();
        let router = CommandRouter::new(store.clone(), CommandGate::new(true));
        let (trigger, shutdown) = shutdown::channel();
        let writer = history.spawn_writer(
            &store,
            Some(router.audit()),
            Duration::from_secs(86_400),
            shutdown,
        );

        let command = |action| Command {
            entity: EntityId::new("test", "dev1", "blind"),
            action,
        };
        let _ = router.dry_run("automation:Night", command(Action::Close));
        let _ = router
            .send("api", command(Action::SetPosition { position: 40 }))
            .await;
        trigger.trigger();
        writer.await.unwrap();

        let records = history.commands(None).await.unwrap();
        assert_eq!(records.len(), 2);
        // Newest first; both failed because the entity does not exist.
        assert_eq!(records[0].source, "api");
        assert_eq!(
            records[0].command.action,
            Action::SetPosition { position: 40 }
        );
        assert_eq!(records[0].result, "unknown_entity");
        assert!(
            records[0]
                .detail
                .as_deref()
                .unwrap()
                .contains("unknown entity")
        );
        assert_eq!(records[1].source, "automation:Night");
        assert_eq!(history.commands(Some(1)).await.unwrap().len(), 1);

        let later = Timestamp(Timestamp::now().millis() + 1000);
        assert_eq!(history.purge_before(later).await.unwrap(), 2);
        assert!(history.commands(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn pictures_are_kept_up_to_a_limit_and_listed_while_they_exist() {
        let db = TempDb::new();
        let history = History::open(&db.0).await.unwrap();
        let note = |ts: i64, picture: Option<&str>| Notification {
            at: Timestamp(ts),
            source: "camera".into(),
            title: "Person erkannt".into(),
            body: "Einfahrt".into(),
            picture: picture.map(str::to_owned),
            recording: None,
            picture_data: None,
        };
        for n in 0..=MAX_PICTURES {
            let id = format!("{n:032x}");
            history
                .write_picture(&id, Timestamp(i64::from(n)), &[0xFF, 0xD8, n as u8])
                .await
                .unwrap();
            history
                .write_notification(&note(i64::from(n), Some(&id)))
                .await
                .unwrap();
        }
        history.write_notification(&note(999, None)).await.unwrap();

        let newest = format!("{:032x}", MAX_PICTURES);
        assert_eq!(
            history.picture(&newest).await.unwrap(),
            Some(vec![0xFF, 0xD8, MAX_PICTURES as u8])
        );
        // The oldest picture made room; its notification stays, without it.
        let oldest = format!("{:032x}", 0);
        assert_eq!(history.picture(&oldest).await.unwrap(), None);
        let listed = history.notifications(Some(MAX_PICTURES + 2)).await.unwrap();
        assert_eq!(listed[0].picture, None);
        assert_eq!(listed[1].picture.as_deref(), Some(newest.as_str()));
        assert_eq!(listed.last().unwrap().picture, None);
        assert_eq!(history.picture("nope").await.unwrap(), None);

        // Old pictures go with the retention purge.
        history
            .purge_before(Timestamp(i64::from(MAX_PICTURES)))
            .await
            .unwrap();
        assert!(
            history
                .picture(&format!("{:032x}", 5))
                .await
                .unwrap()
                .is_none()
        );
        assert!(history.picture(&newest).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn an_older_database_gains_the_columns_for_pictures_and_recordings() {
        let db = TempDb::new();
        {
            // The table as it was before pictures.
            let options = SqliteConnectOptions::from_str("sqlite:")
                .unwrap()
                .filename(&db.0)
                .create_if_missing(true);
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(options)
                .await
                .unwrap();
            for statement in [
                "CREATE TABLE notifications (
                    seq    INTEGER PRIMARY KEY AUTOINCREMENT,
                    ts     INTEGER NOT NULL,
                    source TEXT    NOT NULL,
                    title  TEXT    NOT NULL,
                    body   TEXT    NOT NULL
                )",
                "INSERT INTO notifications (ts, source, title, body) VALUES (1, 'a', 'b', 'c')",
            ] {
                sqlx::query(statement).execute(&pool).await.unwrap();
            }
            pool.close().await;
        }
        let history = History::open(&db.0).await.unwrap();
        let listed = history.notifications(None).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].picture, None);
        // And opening again does not try to add it twice.
        history.close().await;
        History::open(&db.0).await.unwrap();
    }

    #[tokio::test]
    async fn notifications_and_subscriptions_are_kept() {
        let db = TempDb::new();
        let history = History::open(&db.0).await.unwrap();
        for (ts, body) in [(100, "first"), (200, "second")] {
            history
                .write_notification(&Notification {
                    at: Timestamp(ts),
                    source: "test".into(),
                    title: "casita".into(),
                    body: body.into(),
                    picture: None,
                    recording: Some(body.repeat(2)),
                    picture_data: None,
                })
                .await
                .unwrap();
        }
        let listed = history.notifications(None).await.unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].body, "second");
        assert_eq!(listed[0].recording.as_deref(), Some("secondsecond"));
        assert_eq!(history.notifications(Some(1)).await.unwrap().len(), 1);
        assert_eq!(history.purge_before(Timestamp(150)).await.unwrap(), 1);
        assert_eq!(history.notifications(None).await.unwrap()[0].body, "second");

        let subscription = |n: u32, auth: &str| PushSubscription {
            endpoint: format!("https://push.example/{n}"),
            p256dh: "key".into(),
            auth: auth.into(),
        };
        for n in 0..MAX_PUSH_SUBSCRIPTIONS {
            assert!(
                history
                    .save_push_subscription(&subscription(n, "a"))
                    .await
                    .unwrap()
            );
        }
        // Full: a new one is refused, a known one can still be renewed.
        assert!(
            !history
                .save_push_subscription(&subscription(999, "a"))
                .await
                .unwrap()
        );
        assert!(
            history
                .save_push_subscription(&subscription(3, "renewed"))
                .await
                .unwrap()
        );
        let all = history.push_subscriptions().await.unwrap();
        assert_eq!(all.len(), MAX_PUSH_SUBSCRIPTIONS as usize);
        assert!(all.iter().any(|s| s.auth == "renewed"));
        assert!(
            history
                .delete_push_subscription("https://push.example/3")
                .await
                .unwrap()
        );
        assert!(
            !history
                .delete_push_subscription("https://push.example/3")
                .await
                .unwrap()
        );
        // Subscriptions are not history; retention leaves them alone.
        history.purge_before(Timestamp(i64::MAX)).await.unwrap();
        assert_eq!(
            history.push_subscriptions().await.unwrap().len(),
            MAX_PUSH_SUBSCRIPTIONS as usize - 1
        );
    }
}
