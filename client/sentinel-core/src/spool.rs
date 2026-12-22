//! Disk spool for captured audio (spec section 6.5).
//!
//! A SQLCipher database at `%PROGRAMDATA%\MagickVoice\Sentinel\spool.db`. The key is
//! generated per machine at enrollment and wrapped with DPAPI at **machine** scope:
//! the service and the agent run as different principals, so user scope would leave
//! one of them unable to open the file.
//!
//! Two invariants this module exists to hold:
//!
//! * **A segment is deleted only after the server acks it.** Never before, never on
//!   `call.end`, never on shutdown.
//! * **Eviction is never silent.** Hitting a cap emits a `spool_eviction` event
//!   carrying the count of lost segments. A compliance product that quietly drops
//!   audio is worse than one that admits it did.

use crate::config::SpoolLimits;
use crate::events::{ClientEvent, EventKind};
use crate::protocol::{Channel, MediaFlags, MediaRecord};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

// A release build must not ship an unencrypted spool. The `sqlcipher` feature is off
// by default so CI on Linux can run the spool tests without the SQLCipher toolchain,
// and that convenience is exactly how an unencrypted build reaches a customer
// desktop holding borrower audio. Failing the compile is the only check that cannot
// be forgotten; `allow-unencrypted-spool` exists for the rare release-mode benchmark
// and has to be typed deliberately.
#[cfg(all(
    not(debug_assertions),
    not(feature = "sqlcipher"),
    not(feature = "allow-unencrypted-spool")
))]
compile_error!(
    "release builds must enable the `sqlcipher` feature: the spool holds borrower \
     audio at rest. Build with --features sqlcipher, or --features \
     allow-unencrypted-spool if you genuinely intend an unencrypted database."
);

#[derive(Debug, thiserror::Error)]
pub enum SpoolError {
    #[error("spool database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("spool is sealed after a fatal server error for call {0}")]
    Sealed(String),
    #[error("no spool encryption key was supplied")]
    MissingKey,
    #[error("the spool key did not open the database")]
    WrongKey,
}

/// A spooled segment, as handed back for upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentRow {
    pub call_id: String,
    pub channel: Channel,
    pub seq: u32,
    pub timestamp_ms: u64,
    pub flags: MediaFlags,
    pub payload: Vec<u8>,
    /// When it was captured, Unix milliseconds. Used for age-based eviction.
    pub created_ms: u64,
}

impl SegmentRow {
    pub fn to_record(&self, call_id_bin: [u8; 16]) -> MediaRecord {
        MediaRecord {
            channel: self.channel,
            flags: self.flags,
            seq: self.seq,
            timestamp_ms: self.timestamp_ms,
            call_id: call_id_bin,
            payload: self.payload.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SpoolStats {
    pub segments: u64,
    pub bytes: u64,
    pub oldest_created_ms: Option<u64>,
}

/// Everything one call adds to the spool at one moment, written in one transaction.
#[derive(Debug, Clone, Copy, Default)]
pub struct CallBatch<'a> {
    pub call_id: &'a str,
    /// `call.start`, until it has been stored once.
    pub start: Option<&'a str>,
    pub segments: &'a [SegmentRow],
    pub end: Option<&'a str>,
}

/// A call the uplink has something to do for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingCall {
    pub call_id: String,
    /// `call.start` has been put on a socket before, by this process or an earlier one.
    pub started: bool,
    /// `call.end` is stored.
    pub ended: bool,
}

/// A call whose process died before it could write `call.end`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanCall {
    pub call_id: String,
    /// When its last segment was stored, Unix milliseconds.
    pub last_ms: u64,
    pub last_seq: BTreeMap<Channel, u32>,
}

/// The agent's database. One connection, shared behind a mutex by the capture thread,
/// which writes, and the network thread, which reads and deletes.
///
/// Several processes may have the same file open: each signed-in Windows session runs its
/// own agent. One file for the machine is deliberate. Its size and age caps then hold for
/// the machine, whoever is signed in, and someone who moves to another Windows account
/// still finds their backlog. SQLite keeps the processes apart; what it cannot do is stop
/// two of them uploading the same person's calls, and [`Spool::claim_upload`] does that.
///
/// `created_ms` is always **Unix time**. A process-relative clock restarts at zero with
/// the process, and the age cap would then compare two unrelated clocks and either
/// never evict or evict a floor's whole backlog at logon.
pub struct Spool {
    conn: Connection,
    limits: SpoolLimits,
}

/// Bumped when a statement in [`SCHEMA`] changes shape; see [`Spool::migrate`].
const SCHEMA_VERSION: i64 = 2;

/// Free pages that must accumulate before any are handed back to the disk (1 MB).
const VACUUM_MIN_FREE_PAGES: i64 = 256;
/// Pages handed back per [`Spool::maintain`], so a drained backlog does not turn into
/// one long stall.
const VACUUM_PAGES_PER_PASS: i64 = 512;

/// How long the right to upload somebody's calls outlives its last renewal. Long enough for
/// a network thread that is stuck in a request.
pub const UPLOAD_LEASE_MS: u64 = 60_000;

/// How long to wait for another agent that is creating or converting the file.
const OPEN_PATIENCE: Duration = Duration::from_secs(10);

const PRAGMAS: &str = r#"
PRAGMA auto_vacuum = INCREMENTAL;   -- only takes on a new file; see `migrate`
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;          -- a torn write here is lost evidence
PRAGMA cache_size = -512;           -- 512 KB; the default is 2 MB, for reads we never repeat
PRAGMA mmap_size = 0;
PRAGMA wal_autocheckpoint = 256;    -- 1 MB of log, and never left larger than that on disk
PRAGMA journal_size_limit = 1048576;
"#;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS segments (
  call_id      TEXT    NOT NULL,
  channel      INTEGER NOT NULL,
  seq          INTEGER NOT NULL,
  timestamp_ms INTEGER NOT NULL,
  flags        INTEGER NOT NULL,
  payload      BLOB    NOT NULL,
  created_ms   INTEGER NOT NULL,
  PRIMARY KEY (call_id, channel, seq)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS segments_by_age ON segments (created_ms);

-- One row per call, holding the control frames verbatim so a reconnect can replay
-- call.start and call.end exactly as first sent. The row outlives the last segment: it
-- goes when the server has confirmed call.end, not before.
CREATE TABLE IF NOT EXISTS calls (
  call_id    TEXT PRIMARY KEY,
  start_json TEXT NOT NULL,
  end_json   TEXT,
  sealed     INTEGER NOT NULL DEFAULT 0,
  created_ms INTEGER NOT NULL,
  user_uid   TEXT,
  start_sent INTEGER NOT NULL DEFAULT 0,
  last_ms    INTEGER NOT NULL DEFAULT 0,
  last_far   INTEGER,
  last_near  INTEGER
);

-- Cumulative ack watermark, mirroring the server's.
CREATE TABLE IF NOT EXISTS acks (
  call_id     TEXT    NOT NULL,
  channel     INTEGER NOT NULL,
  through_seq INTEGER NOT NULL,
  PRIMARY KEY (call_id, channel)
);

-- Running totals, kept by triggers. Depth is asked for on every heartbeat and the size
-- cap is checked on every write; counting the segments each time reads the whole
-- backlog, which is when a weak machine can least afford it.
CREATE TABLE IF NOT EXISTS totals (
  id       INTEGER PRIMARY KEY CHECK (id = 0),
  segments INTEGER NOT NULL,
  bytes    INTEGER NOT NULL
);

-- Who is uploading a person's calls; see `Spool::claim_upload`.
CREATE TABLE IF NOT EXISTS uploaders (
  user_uid TEXT PRIMARY KEY,
  owner    INTEGER NOT NULL,
  until_ms INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS segments_added AFTER INSERT ON segments BEGIN
  UPDATE totals SET segments = segments + 1, bytes = bytes + length(NEW.payload);
END;
CREATE TRIGGER IF NOT EXISTS segments_removed AFTER DELETE ON segments BEGIN
  UPDATE totals SET segments = segments - 1, bytes = bytes - length(OLD.payload);
END;
"#;

const SQL_DEPTH: &str = "SELECT segments, bytes FROM totals WHERE id = 0";
const SQL_OLDEST: &str = "SELECT min(created_ms) FROM segments";
const SQL_EXPIRE: &str = "DELETE FROM segments WHERE (call_id, channel, seq) IN (
       SELECT call_id, channel, seq FROM segments WHERE created_ms < ?1
       ORDER BY created_ms, call_id, channel, seq LIMIT 2000) RETURNING call_id";
const SQL_EVICT: &str = "DELETE FROM segments WHERE (call_id, channel, seq) IN (
       SELECT call_id, channel, seq FROM segments
       ORDER BY created_ms, call_id, channel, seq LIMIT ?1) RETURNING call_id";
const SQL_NEXT_SEGMENTS: &str =
    "SELECT call_id, channel, seq, timestamp_ms, flags, payload, created_ms
     FROM segments WHERE call_id = ?1 AND channel = ?2 AND seq >= ?3
     ORDER BY seq LIMIT ?4";
/// The live call first, so a backlog does not hold up what is being said now.
const SQL_WORK: &str = "SELECT call_id, start_sent, end_json IS NOT NULL FROM calls
     WHERE sealed = 0 AND (?1 IS NULL OR user_uid IS NULL OR user_uid = ?1)
     ORDER BY end_json IS NOT NULL, created_ms LIMIT ?2";

impl Spool {
    /// Open (or create) the spool.
    ///
    /// `key` is the DPAPI-unwrapped SQLCipher key. Under the `sqlcipher` feature it
    /// is applied with `PRAGMA key`; without it — CI on Linux — the database is plain
    /// SQLite and the key is ignored, so the logic below is exercised without needing
    /// the SQLCipher toolchain. Production builds MUST enable the feature.
    ///
    /// `now_ms` is Unix time.
    pub fn open(
        path: &Path,
        key: &str,
        limits: SpoolLimits,
        now_ms: u64,
    ) -> Result<Self, SpoolError> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let conn = Connection::open(path)?;
        Self::from_connection(conn, key, limits, now_ms)
    }

    /// In-memory spool, for tests and for an agent whose spool key is unavailable.
    pub fn open_in_memory(limits: SpoolLimits) -> Result<Self, SpoolError> {
        Self::from_connection(Connection::open_in_memory()?, "test", limits, 0)
    }

    fn from_connection(
        conn: Connection,
        key: &str,
        limits: SpoolLimits,
        now_ms: u64,
    ) -> Result<Self, SpoolError> {
        #[cfg(feature = "sqlcipher")]
        {
            if key.is_empty() {
                return Err(SpoolError::MissingKey);
            }
            conn.pragma_update(None, "key", key)?;
            // Prove the key worked before handing the caller a Spool. Without this a
            // wrong key surfaces as a corrupt-database error on the first write,
            // mid-call, rather than at open time where it can be reported.
            conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
                .map_err(|_| SpoolError::WrongKey)?;
        }
        #[cfg(not(feature = "sqlcipher"))]
        {
            let _ = key;
        }
        conn.set_prepared_statement_cache_capacity(24);
        // Changing to WAL does not wait for a lock however long the busy timeout is, so an
        // agent starting in another session at the same moment would fail this one, and an
        // agent without a spool cannot record.
        let deadline = Instant::now() + OPEN_PATIENCE;
        loop {
            let prepared = conn
                .execute_batch(PRAGMAS)
                .map_err(SpoolError::from)
                .and_then(|()| Self::migrate(&conn, now_ms));
            match prepared {
                Ok(()) => return Ok(Spool { conn, limits }),
                Err(SpoolError::Db(e)) if is_busy(&e) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn migrate(conn: &Connection, now_ms: u64) -> Result<(), SpoolError> {
        let version = |conn: &Connection| -> rusqlite::Result<i64> {
            conn.query_row("PRAGMA user_version", [], |r| r.get(0))
        };
        if version(conn)? >= SCHEMA_VERSION {
            return Ok(());
        }
        // Holds the write lock from here, and looks again: another agent may just have
        // done it.
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        if version(&tx)? >= SCHEMA_VERSION {
            return Ok(());
        }
        let had_calls: bool = tx.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'calls'",
            [],
            |r| r.get::<_, i64>(0).map(|n| n > 0),
        )?;
        if had_calls {
            tx.execute_batch(
                "ALTER TABLE calls ADD COLUMN user_uid TEXT;
                 ALTER TABLE calls ADD COLUMN start_sent INTEGER NOT NULL DEFAULT 1;
                 ALTER TABLE calls ADD COLUMN last_ms INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE calls ADD COLUMN last_far INTEGER;
                 ALTER TABLE calls ADD COLUMN last_near INTEGER;
                 UPDATE calls SET
                   user_uid  = json_extract(start_json, '$.user_uid'),
                   last_far  = (SELECT max(seq) FROM segments s WHERE s.call_id = calls.call_id AND channel = 0),
                   last_near = (SELECT max(seq) FROM segments s WHERE s.call_id = calls.call_id AND channel = 1);",
            )?;
            // Version 1 stamped rows with milliseconds since its own process started.
            // Their true age is unknown; treating them as new keeps them.
            for table in ["segments", "calls"] {
                tx.execute(&format!("UPDATE {table} SET created_ms = ?1"), params![now_ms as i64])?;
            }
            tx.execute("UPDATE calls SET last_ms = ?1", params![now_ms as i64])?;
        }
        tx.execute_batch(SCHEMA)?;
        tx.execute(
            "INSERT OR REPLACE INTO totals (id, segments, bytes)
             SELECT 0, count(*), COALESCE(sum(length(payload)), 0) FROM segments",
            [],
        )?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        if had_calls {
            // The only way to turn on incremental vacuum in an existing file.
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ calls

    /// Record the `call.start` frame for a call. Idempotent: a reconnect replays the
    /// original frame rather than minting a new one.
    pub fn begin_call(&self, call_id: &str, start_json: &str, now_ms: u64) -> Result<(), SpoolError> {
        self.conn
            .prepare_cached(
                "INSERT INTO calls (call_id, start_json, created_ms, last_ms, user_uid)
                 VALUES (?1, ?2, ?3, ?3, json_extract(?2, '$.user_uid'))
                 ON CONFLICT(call_id) DO NOTHING",
            )?
            .execute(params![call_id, start_json, now_ms as i64])?;
        Ok(())
    }

    /// Record `call.end`. Deletes nothing, except the marker of a call the server has
    /// already rejected.
    pub fn end_call(&self, call_id: &str, end_json: &str) -> Result<(), SpoolError> {
        self.conn
            .prepare_cached("UPDATE calls SET end_json = ?2 WHERE call_id = ?1")?
            .execute(params![call_id, end_json])?;
        self.conn
            .prepare_cached("DELETE FROM calls WHERE call_id = ?1 AND sealed = 1")?
            .execute(params![call_id])?;
        Ok(())
    }

    pub fn call_start_json(&self, call_id: &str) -> Result<Option<String>, SpoolError> {
        Ok(self
            .conn
            .prepare_cached("SELECT start_json FROM calls WHERE call_id = ?1")?
            .query_row(params![call_id], |r| r.get(0))
            .optional()?)
    }

    pub fn call_end_json(&self, call_id: &str) -> Result<Option<String>, SpoolError> {
        Ok(self
            .conn
            .prepare_cached("SELECT end_json FROM calls WHERE call_id = ?1")?
            .query_row(params![call_id], |r| r.get::<_, Option<String>>(0))
            .optional()?
            .flatten())
    }

    /// Calls the uplink still owes the server something for: audio, or a `call.end` it
    /// has not confirmed.
    ///
    /// `user` restricts the list to one agent's calls. The gateway fatally rejects a
    /// call whose `user_uid` is not the bearer token's, and a fatal rejection deletes
    /// the audio, so the last shift's backlog has to wait for its own agent to sign in.
    pub fn pending_work(&self, user: Option<&str>, limit: usize) -> Result<Vec<PendingCall>, SpoolError> {
        let mut stmt = self.conn.prepare_cached(SQL_WORK)?;
        let rows = stmt.query_map(params![user, limit as i64], |r| {
            Ok(PendingCall { call_id: r.get(0)?, started: r.get(1)?, ended: r.get(2)? })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// [`Spool::pending_work`] for every user, ids only.
    pub fn pending_calls(&self) -> Result<Vec<String>, SpoolError> {
        Ok(self.pending_work(None, i32::MAX as usize)?.into_iter().map(|c| c.call_id).collect())
    }

    /// Claim, or go on having, the right to upload this person's calls. False if another
    /// agent on this machine has it: the same person signed in in two Windows sessions.
    ///
    /// `owner` is the Windows session, not the process, so that an agent started again
    /// after a crash carries on at once. The claim lapses after [`UPLOAD_LEASE_MS`].
    pub fn claim_upload(&self, user: &str, owner: u32, now_ms: u64) -> Result<bool, SpoolError> {
        // A claim from further ahead than a claim can be made is from before the clock was
        // put back.
        let n = self
            .conn
            .prepare_cached(
                "INSERT INTO uploaders (user_uid, owner, until_ms) VALUES (?1, ?2, ?3 + ?4)
                 ON CONFLICT(user_uid) DO UPDATE
                 SET owner = excluded.owner, until_ms = excluded.until_ms
                 WHERE owner = excluded.owner OR until_ms <= ?3 OR until_ms > ?3 + ?4",
            )?
            .execute(params![user, owner, now_ms as i64, UPLOAD_LEASE_MS as i64])?;
        Ok(n > 0)
    }

    /// Let another agent have it.
    pub fn release_upload(&self, owner: u32) -> Result<(), SpoolError> {
        self.conn
            .prepare_cached("DELETE FROM uploaders WHERE owner = ?1")?
            .execute(params![owner])?;
        Ok(())
    }

    /// Remember that the server has been told about this call, so that the next
    /// connection waits for its `resume`.
    pub fn mark_started(&self, call_id: &str) -> Result<(), SpoolError> {
        self.conn
            .prepare_cached("UPDATE calls SET start_sent = 1 WHERE call_id = ?1")?
            .execute(params![call_id])?;
        Ok(())
    }

    /// Forget a call once the server has confirmed its `call.end`. Does nothing, and
    /// returns false, while any of its audio is unacked.
    pub fn finish_call(&mut self, call_id: &str) -> Result<bool, SpoolError> {
        let tx = self.conn.transaction()?;
        let n = tx
            .prepare_cached(
                "DELETE FROM calls WHERE call_id = ?1 AND end_json IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM segments WHERE call_id = ?1)",
            )?
            .execute(params![call_id])?;
        if n > 0 {
            tx.prepare_cached("DELETE FROM acks WHERE call_id = ?1")?.execute(params![call_id])?;
        }
        tx.commit()?;
        Ok(n > 0)
    }

    /// Calls with no `call.end` that nothing has written to since `before_ms`, other
    /// than `live`. Their process died mid-call.
    pub fn orphans(&self, live: Option<&str>, before_ms: u64) -> Result<Vec<OrphanCall>, SpoolError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT call_id, last_ms, last_far, last_near FROM calls
             WHERE end_json IS NULL AND sealed = 0 AND last_ms < ?1 AND call_id IS NOT ?2",
        )?;
        let rows = stmt.query_map(params![before_ms as i64, live], |r| {
            let mut last_seq = BTreeMap::new();
            for (col, ch) in [(2, Channel::Far), (3, Channel::Near)] {
                if let Some(seq) = r.get::<_, Option<u32>>(col)? {
                    last_seq.insert(ch, seq);
                }
            }
            Ok(OrphanCall { call_id: r.get(0)?, last_ms: r.get::<_, i64>(1)? as u64, last_seq })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // --------------------------------------------------------------- segments

    /// Append one segment. Returns any eviction event the write triggered.
    pub fn push(&mut self, seg: &SegmentRow) -> Result<Option<ClientEvent>, SpoolError> {
        self.store(
            &CallBatch { call_id: &seg.call_id, segments: std::slice::from_ref(seg), ..Default::default() },
            seg.created_ms,
        )
    }

    /// Write everything in `batch`, or nothing. One transaction, so one disk flush, for
    /// both channels of a second of audio.
    ///
    /// Eviction happens on write rather than on a timer so the caps are honoured
    /// exactly, and so the event is emitted at the moment audio is actually lost.
    pub fn store(&mut self, batch: &CallBatch<'_>, now_ms: u64) -> Result<Option<ClientEvent>, SpoolError> {
        if !batch.segments.is_empty() && self.is_sealed(batch.call_id)? {
            return Err(SpoolError::Sealed(batch.call_id.into()));
        }
        // Rolls back on drop, so a failure part-way leaves the caller holding the whole
        // batch to retry.
        let tx = self.conn.unchecked_transaction()?;
        if let Some(json) = batch.start {
            self.begin_call(batch.call_id, json, now_ms)?;
        }
        let mut last: [Option<u32>; 2] = [None, None];
        for seg in batch.segments {
            tx.prepare_cached(
                "INSERT INTO segments (call_id, channel, seq, timestamp_ms, flags, payload, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(call_id, channel, seq) DO NOTHING",
            )?
            .execute(params![
                batch.call_id,
                seg.channel.as_u8(),
                seg.seq,
                seg.timestamp_ms as i64,
                seg.flags.to_bits(),
                seg.payload,
                seg.created_ms as i64,
            ])?;
            let slot = &mut last[seg.channel.as_u8() as usize];
            *slot = (*slot).max(Some(seg.seq));
        }
        if !batch.segments.is_empty() {
            tx.prepare_cached(
                "UPDATE calls SET last_ms = ?2,
                   last_far  = max(COALESCE(last_far,  ?3), COALESCE(?3, last_far)),
                   last_near = max(COALESCE(last_near, ?4), COALESCE(?4, last_near))
                 WHERE call_id = ?1",
            )?
            .execute(params![batch.call_id, now_ms as i64, last[0], last[1]])?;
        }
        if let Some(json) = batch.end {
            self.end_call(batch.call_id, json)?;
        }
        let evicted = if batch.segments.is_empty() { 0 } else { self.enforce_limits(now_ms)? };
        tx.commit()?;
        Ok(eviction_event(evicted, now_ms))
    }

    /// Unacked segments for a call, in `(channel, seq)` order, up to `limit`.
    pub fn take_pending(&self, call_id: &str, limit: usize) -> Result<Vec<SegmentRow>, SpoolError> {
        let mut out = Vec::new();
        for ch in Channel::ALL {
            out.extend(self.next_segments(call_id, ch, 0, limit - out.len())?);
        }
        Ok(out)
    }

    /// The next segments of one channel, from `from_seq` on.
    ///
    /// Per channel, because reading both with one limit lets a channel the server has
    /// stopped acking fill the page and starve the other for ever.
    pub fn next_segments(
        &self,
        call_id: &str,
        channel: Channel,
        from_seq: u32,
        limit: usize,
    ) -> Result<Vec<SegmentRow>, SpoolError> {
        let mut stmt = self.conn.prepare_cached(SQL_NEXT_SEGMENTS)?;
        let rows = stmt.query_map(
            params![call_id, channel.as_u8(), from_seq, limit as i64],
            Self::map_row,
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    fn map_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SegmentRow> {
        Ok(SegmentRow {
            call_id: r.get(0)?,
            channel: Channel::from_u8(r.get::<_, u8>(1)?).unwrap_or(Channel::Far),
            seq: r.get(2)?,
            timestamp_ms: r.get::<_, i64>(3)? as u64,
            flags: MediaFlags::from_bits(r.get::<_, u8>(4)?).unwrap_or_default(),
            payload: r.get(5)?,
            created_ms: r.get::<_, i64>(6)? as u64,
        })
    }

    /// Apply a cumulative ack: every sequence at or below `through_seq` on this
    /// channel is durable server-side and may now be deleted locally.
    ///
    /// Acks never move backwards, so a stale ack arriving out of order after a
    /// reconnect cannot resurrect deleted rows or re-send acked audio.
    pub fn ack(&mut self, call_id: &str, channel: Channel, through_seq: u32) -> Result<usize, SpoolError> {
        self.ack_all(&[(call_id.to_string(), channel, through_seq)])
    }

    /// [`Spool::ack`] for several at once, in one transaction.
    pub fn ack_all(&mut self, acks: &[(String, Channel, u32)]) -> Result<usize, SpoolError> {
        if acks.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut deleted = 0;
        for (call_id, channel, through_seq) in acks {
            // Only for a call we still have: a late ack for a finished one would leave a
            // row nothing ever removes.
            tx.prepare_cached(
                "INSERT INTO acks (call_id, channel, through_seq)
                 SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM calls WHERE call_id = ?1)
                 ON CONFLICT(call_id, channel)
                 DO UPDATE SET through_seq = max(through_seq, excluded.through_seq)",
            )?
            .execute(params![call_id, channel.as_u8(), through_seq])?;
            deleted += tx
                .prepare_cached(
                    "DELETE FROM segments WHERE call_id = ?1 AND channel = ?2 AND seq <= ?3",
                )?
                .execute(params![call_id, channel.as_u8(), through_seq])?;
        }
        tx.commit()?;
        Ok(deleted)
    }

    pub fn acked_through(&self, call_id: &str) -> Result<BTreeMap<Channel, u32>, SpoolError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT channel, through_seq FROM acks WHERE call_id = ?1")?;
        let rows = stmt.query_map(params![call_id], |r| {
            Ok((Channel::from_u8(r.get::<_, u8>(0)?).unwrap_or(Channel::Far), r.get::<_, u32>(1)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Drop everything for a call the server has fatally rejected. The audio can
    /// never be accepted, so holding it just fills the disk — but the loss is
    /// reported, not swallowed.
    pub fn seal(&mut self, call_id: &str, reason: &str, now_ms: u64) -> Result<ClientEvent, SpoolError> {
        let tx = self.conn.transaction()?;
        let lost = tx.execute("DELETE FROM segments WHERE call_id = ?1", params![call_id])?;
        tx.execute("DELETE FROM acks WHERE call_id = ?1", params![call_id])?;
        // A call still being recorded keeps its row, so that its next segment is
        // refused; `end_call` removes it.
        tx.execute("DELETE FROM calls WHERE call_id = ?1 AND end_json IS NOT NULL", params![call_id])?;
        tx.execute("UPDATE calls SET sealed = 1 WHERE call_id = ?1", params![call_id])?;
        tx.commit()?;
        Ok(ClientEvent::new(EventKind::SpoolEviction, now_ms)
            .with_count(lost as u64)
            .with_detail(format!("call rejected: {reason}")))
    }

    pub fn is_sealed(&self, call_id: &str) -> Result<bool, SpoolError> {
        Ok(self
            .conn
            .prepare_cached("SELECT sealed FROM calls WHERE call_id = ?1")?
            .query_row(params![call_id], |r| r.get::<_, bool>(0))
            .optional()?
            .unwrap_or(false))
    }

    // ------------------------------------------------------------- housekeeping

    /// Work that need not happen on every write: apply the age cap while nothing is
    /// being recorded, and give the disk back what a drained backlog occupied. Call it
    /// every minute or so.
    pub fn maintain(&mut self, now_ms: u64) -> Result<Option<ClientEvent>, SpoolError> {
        let evicted = self.enforce_limits(now_ms)?;
        let free: i64 = self.conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        if free >= VACUUM_MIN_FREE_PAGES {
            // One row per page moved, and it stops when the rows are not read.
            let mut stmt =
                self.conn.prepare(&format!("PRAGMA incremental_vacuum({VACUUM_PAGES_PER_PASS})"))?;
            let mut rows = stmt.query([])?;
            while rows.next()?.is_some() {}
        }
        Ok(eviction_event(evicted, now_ms))
    }

    // ------------------------------------------------------------------ stats

    /// How much is waiting. Cheap at any depth.
    pub fn stats(&self) -> Result<SpoolStats, SpoolError> {
        let (segments, bytes) = self.depth()?;
        let oldest: Option<i64> =
            self.conn.prepare_cached(SQL_OLDEST)?.query_row([], |r| r.get(0))?;
        Ok(SpoolStats { segments, bytes, oldest_created_ms: oldest.map(|v| v as u64) })
    }

    fn depth(&self) -> Result<(u64, u64), SpoolError> {
        Ok(self
            .conn
            .prepare_cached(SQL_DEPTH)?
            .query_row([], |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)))?)
    }

    /// Evict oldest-first until both caps are satisfied. Returns how many were lost.
    fn enforce_limits(&self, now_ms: u64) -> Result<u64, SpoolError> {
        // Age cap first: old audio is both least useful and most likely already lost
        // to the server's own retention window. A limited number at a time: after an outage
        // a shift's worth expires at once, and the capture thread cannot write meanwhile.
        let age_cutoff = now_ms.saturating_sub(self.limits.max_age_ms);
        let mut evicted = self.evict(SQL_EXPIRE, age_cutoff as i64)?;

        // Size cap: delete oldest rows until we are back under the limit.
        loop {
            let (_, bytes) = self.depth()?;
            if bytes <= self.limits.max_bytes {
                break;
            }
            // Delete in batches proportional to the overshoot so a large burst does
            // not turn into thousands of single-row deletes.
            let batch = ((bytes - self.limits.max_bytes) / 3_000).clamp(1, 1_000) as i64;
            let n = self.evict(SQL_EVICT, batch)?;
            if n == 0 {
                break;
            }
            evicted += n;
        }
        Ok(evicted)
    }

    /// Run one of the two eviction statements, then drop what is left of any finished call
    /// it cut into. The server acks only up to the first hole, so the remainder could be
    /// sent for ever and never be acknowledged.
    fn evict(&self, sql: &str, arg: i64) -> Result<u64, SpoolError> {
        let mut evicted = 0;
        let mut calls = BTreeSet::new();
        {
            let mut stmt = self.conn.prepare_cached(sql)?;
            let mut rows = stmt.query(params![arg])?;
            while let Some(row) = rows.next()? {
                evicted += 1;
                let id = row.get_ref(0)?.as_str().unwrap_or_default();
                if !calls.contains(id) {
                    calls.insert(id.to_string());
                }
            }
        }
        for call_id in &calls {
            evicted += self
                .conn
                .prepare_cached(
                    "DELETE FROM segments WHERE call_id = ?1 AND EXISTS
                       (SELECT 1 FROM calls WHERE call_id = ?1 AND end_json IS NOT NULL)",
                )?
                .execute(params![call_id])? as u64;
        }
        Ok(evicted)
    }
}

fn is_busy(e: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    matches!(e.sqlite_error_code(), Some(DatabaseBusy | DatabaseLocked))
}

fn eviction_event(evicted: u64, now_ms: u64) -> Option<ClientEvent> {
    (evicted > 0).then(|| {
        ClientEvent::new(EventKind::SpoolEviction, now_ms)
            .with_count(evicted)
            .with_detail("spool cap reached".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(call: &str, ch: Channel, seq: u32, bytes: usize, created_ms: u64) -> SegmentRow {
        SegmentRow {
            call_id: call.into(),
            channel: ch,
            seq,
            timestamp_ms: seq as u64 * 1000,
            flags: MediaFlags::default(),
            payload: vec![0xAB; bytes],
            created_ms,
        }
    }

    fn spool(limits: SpoolLimits) -> Spool {
        let s = Spool::open_in_memory(limits).unwrap();
        s.begin_call("call-1", r#"{"t":"call.start","call_id":"call-1"}"#, 0).unwrap();
        s
    }

    #[test]
    fn segments_survive_until_acked_and_not_a_moment_sooner() {
        let mut s = spool(SpoolLimits::default());
        for i in 0..10 {
            s.push(&seg("call-1", Channel::Far, i, 100, i as u64 * 1000)).unwrap();
        }
        assert_eq!(s.stats().unwrap().segments, 10);

        // call.end must not delete anything.
        s.end_call("call-1", r#"{"t":"call.end"}"#).unwrap();
        assert_eq!(s.stats().unwrap().segments, 10);

        let deleted = s.ack("call-1", Channel::Far, 4).unwrap();
        assert_eq!(deleted, 5, "cumulative ack clears 0..=4");
        assert_eq!(s.stats().unwrap().segments, 5);
        assert_eq!(s.take_pending("call-1", 100).unwrap()[0].seq, 5);
    }

    #[test]
    fn acks_are_cumulative_and_never_move_backwards() {
        let mut s = spool(SpoolLimits::default());
        for i in 0..10 {
            s.push(&seg("call-1", Channel::Near, i, 50, 0)).unwrap();
        }
        s.ack("call-1", Channel::Near, 7).unwrap();
        assert_eq!(s.stats().unwrap().segments, 2);

        // A stale ack arriving after a reconnect must not resurrect or re-send.
        s.ack("call-1", Channel::Near, 3).unwrap();
        assert_eq!(s.acked_through("call-1").unwrap()[&Channel::Near], 7);
        assert_eq!(s.take_pending("call-1", 100).unwrap().len(), 2);
    }

    #[test]
    fn channels_ack_independently() {
        let mut s = spool(SpoolLimits::default());
        for i in 0..5 {
            s.push(&seg("call-1", Channel::Far, i, 50, 0)).unwrap();
            s.push(&seg("call-1", Channel::Near, i, 50, 0)).unwrap();
        }
        s.ack("call-1", Channel::Far, 4).unwrap();
        let pending = s.take_pending("call-1", 100).unwrap();
        assert_eq!(pending.len(), 5);
        assert!(pending.iter().all(|p| p.channel == Channel::Near));
    }

    #[test]
    fn duplicate_push_is_idempotent() {
        let mut s = spool(SpoolLimits::default());
        s.push(&seg("call-1", Channel::Far, 3, 100, 0)).unwrap();
        s.push(&seg("call-1", Channel::Far, 3, 100, 0)).unwrap();
        assert_eq!(s.stats().unwrap().segments, 1);
    }

    #[test]
    fn size_cap_evicts_oldest_first_and_reports_the_loss() {
        let limits = SpoolLimits { max_bytes: 1_000, max_age_ms: u64::MAX };
        let mut s = spool(limits);
        let mut last_event = None;
        for i in 0..30 {
            if let Some(ev) = s.push(&seg("call-1", Channel::Far, i, 100, i as u64)).unwrap() {
                last_event = Some(ev);
            }
        }
        let stats = s.stats().unwrap();
        assert!(stats.bytes <= 1_000, "cap not honoured: {stats:?}");

        let ev = last_event.expect("eviction must emit an event");
        assert_eq!(ev.kind, EventKind::SpoolEviction);
        assert!(ev.count.unwrap() > 0);

        // Oldest-first: the surviving sequences are the highest ones.
        let pending = s.take_pending("call-1", 100).unwrap();
        let seqs: Vec<u32> = pending.iter().map(|p| p.seq).collect();
        assert_eq!(seqs.last(), Some(&29));
        assert!(seqs[0] > 0, "the oldest segments should be the ones gone: {seqs:?}");
    }

    #[test]
    fn age_cap_evicts_and_reports() {
        let limits = SpoolLimits { max_bytes: u64::MAX, max_age_ms: 10_000 };
        let mut s = spool(limits);
        s.push(&seg("call-1", Channel::Far, 0, 10, 0)).unwrap();
        s.push(&seg("call-1", Channel::Far, 1, 10, 5_000)).unwrap();
        let ev = s.push(&seg("call-1", Channel::Far, 2, 10, 20_000)).unwrap();
        let ev = ev.expect("expired segments must emit an eviction event");
        assert_eq!(ev.count, Some(2));
        assert_eq!(s.stats().unwrap().segments, 1);
    }

    #[test]
    fn a_shift_that_expires_at_once_goes_a_piece_at_a_time() {
        let mut s = spool(SpoolLimits::default());
        let rows: Vec<_> =
            (0..5_000).map(|i| seg("call-1", Channel::Far, i, 1, u64::from(i))).collect();
        s.store(&CallBatch { call_id: "call-1", segments: &rows, ..Default::default() }, 0).unwrap();
        let later = SpoolLimits::default().max_age_ms + 10_000;
        let lost = |s: &mut Spool| s.maintain(later).unwrap().map(|e| e.count.unwrap());
        assert_eq!(lost(&mut s), Some(2_000));
        assert_eq!(s.take_pending("call-1", 1).unwrap()[0].seq, 2_000, "oldest first");
        assert_eq!([lost(&mut s), lost(&mut s), lost(&mut s)], [Some(2_000), Some(1_000), None]);
    }

    #[test]
    fn a_full_spool_still_accepts_the_newest_audio() {
        // The failure mode we must avoid is a full spool that silently stops
        // recording: eviction makes room for the call happening now.
        let limits = SpoolLimits { max_bytes: 500, max_age_ms: u64::MAX };
        let mut s = spool(limits);
        for i in 0..50 {
            s.push(&seg("call-1", Channel::Far, i, 100, i as u64)).unwrap();
        }
        let pending = s.take_pending("call-1", 100).unwrap();
        assert!(pending.iter().any(|p| p.seq == 49), "newest segment must be retained");
    }

    #[test]
    fn restart_recovers_pending_calls_in_age_order() {
        let mut s = Spool::open_in_memory(SpoolLimits::default()).unwrap();
        s.begin_call("call-old", "{}", 0).unwrap();
        s.begin_call("call-new", "{}", 100).unwrap();
        s.push(&seg("call-new", Channel::Far, 0, 10, 500)).unwrap();
        s.push(&seg("call-old", Channel::Far, 0, 10, 100)).unwrap();
        assert_eq!(s.pending_calls().unwrap(), vec!["call-old", "call-new"]);
    }

    #[test]
    fn sealing_a_rejected_call_reports_exactly_what_was_lost() {
        let mut s = spool(SpoolLimits::default());
        for i in 0..6 {
            s.push(&seg("call-1", Channel::Far, i, 10, 0)).unwrap();
        }
        let ev = s.seal("call-1", "tenant_mismatch", 12345).unwrap();
        assert_eq!(ev.count, Some(6));
        assert_eq!(s.stats().unwrap().segments, 0);
        assert!(s.is_sealed("call-1").unwrap());
        assert!(s.push(&seg("call-1", Channel::Far, 9, 10, 0)).is_err());
        assert!(s.pending_calls().unwrap().is_empty());
    }

    #[test]
    fn control_frames_replay_verbatim_after_a_reconnect() {
        let s = spool(SpoolLimits::default());
        let start = r#"{"t":"call.start","call_id":"call-1","started_at":"2026-09-01T10:14:02.113Z"}"#;
        s.begin_call("call-1", start, 0).unwrap();
        // A second begin_call (the reconnect path) must not overwrite the original.
        s.begin_call("call-1", r#"{"t":"call.start","started_at":"later"}"#, 999).unwrap();
        assert_eq!(s.call_start_json("call-1").unwrap().unwrap(), r#"{"t":"call.start","call_id":"call-1"}"#);
        let _ = start;
    }

    #[test]
    fn a_call_is_forgotten_only_once_its_audio_is_acked_and_its_end_is_confirmed() {
        let mut s = Spool::open_in_memory(SpoolLimits::default()).unwrap();
        s.begin_call("done", "{}", 0).unwrap();
        s.push(&seg("done", Channel::Far, 0, 10, 0)).unwrap();
        assert!(!s.finish_call("done").unwrap(), "still being recorded");
        s.end_call("done", "{}").unwrap();
        assert!(!s.finish_call("done").unwrap(), "its audio is unacked");
        s.ack("done", Channel::Far, 0).unwrap();
        assert_eq!(s.pending_calls().unwrap(), ["done"], "the server still needs its call.end");
        assert!(s.finish_call("done").unwrap());
        assert!(s.pending_calls().unwrap().is_empty());
        assert!(s.acked_through("done").unwrap().is_empty(), "no ack row is left behind");
        // An ack that arrives late does not bring one back.
        s.ack("done", Channel::Far, 0).unwrap();
        assert!(s.acked_through("done").unwrap().is_empty());
    }

    #[test]
    fn a_batch_is_stored_whole_or_not_at_all() {
        let mut s = Spool::open_in_memory(SpoolLimits::default()).unwrap();
        let rows = [seg("c", Channel::Far, 0, 10, 5), seg("c", Channel::Near, 0, 10, 5)];
        let batch = CallBatch {
            call_id: "c",
            start: Some(r#"{"user_uid":"a"}"#),
            segments: &rows,
            end: Some("{}"),
        };
        s.store(&batch, 5).unwrap();
        assert_eq!(s.stats().unwrap().segments, 2);
        assert!(s.call_end_json("c").unwrap().is_some());

        // `end` is NOT NULL-checked by nothing; force a failure with invalid start JSON.
        let bad = CallBatch { call_id: "d", start: Some("{not json"), ..batch };
        assert!(s.store(&bad, 6).is_err());
        assert!(s.call_start_json("d").unwrap().is_none());
        assert_eq!(s.stats().unwrap().segments, 2);
    }

    #[test]
    fn one_agents_backlog_is_not_offered_under_anothers_sign_in() {
        // The gateway answers a mismatched user with a fatal error, and a fatal error
        // deletes the audio.
        let s = Spool::open_in_memory(SpoolLimits::default()).unwrap();
        s.begin_call("morning", r#"{"user_uid":"a"}"#, 0).unwrap();
        s.begin_call("evening", r#"{"user_uid":"b"}"#, 1).unwrap();
        let ids = |u| {
            s.pending_work(Some(u), 10).unwrap().into_iter().map(|c| c.call_id).collect::<Vec<_>>()
        };
        assert_eq!(ids("b"), ["evening"]);
        assert_eq!(ids("a"), ["morning"]);
    }

    #[test]
    fn a_call_cut_off_by_a_crash_is_found_and_the_live_one_is_not() {
        let mut s = Spool::open_in_memory(SpoolLimits::default()).unwrap();
        for id in ["crashed", "live", "recent"] {
            s.begin_call(id, "{}", 0).unwrap();
        }
        for i in 0..3 {
            s.push(&seg("crashed", Channel::Far, i, 10, 1_000 + i as u64)).unwrap();
        }
        s.push(&seg("crashed", Channel::Near, 0, 10, 1_003)).unwrap();
        s.push(&seg("recent", Channel::Far, 0, 10, 90_000)).unwrap();
        // Acked audio still counts towards what the call produced.
        s.ack("crashed", Channel::Far, 2).unwrap();
        let found = s.orphans(Some("live"), 60_000).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].call_id, "crashed");
        assert_eq!(found[0].last_ms, 1_003);
        assert_eq!(found[0].last_seq, BTreeMap::from([(Channel::Far, 2), (Channel::Near, 0)]));
    }

    #[test]
    fn age_is_measured_across_a_restart() {
        const HOUR: u64 = 3_600_000;
        const T0: u64 = 1_790_000_000_000;
        let dir = std::env::temp_dir().join(format!("sentinel-spool-{}", uuid::Uuid::new_v4()));
        let path = dir.join("spool.db");
        let limits = SpoolLimits::default();
        {
            let mut s = Spool::open(&path, "k", limits, T0).unwrap();
            s.begin_call("friday", "{}", T0).unwrap();
            s.push(&seg("friday", Channel::Far, 0, 10, T0)).unwrap();
        }
        {
            // 71 hours later nothing is due, and new audio does not push it out.
            let now = T0 + 71 * HOUR;
            let mut s = Spool::open(&path, "k", limits, now).unwrap();
            s.begin_call("monday", "{}", now).unwrap();
            assert_eq!(s.push(&seg("monday", Channel::Far, 0, 10, now)).unwrap(), None);
            assert_eq!(s.maintain(now).unwrap(), None);
            assert_eq!(s.stats().unwrap().segments, 2);
        }
        let now = T0 + 73 * HOUR;
        let mut s = Spool::open(&path, "k", limits, now).unwrap();
        assert_eq!(s.maintain(now).unwrap().and_then(|e| e.count), Some(1));
        assert_eq!(s.take_pending("monday", 9).unwrap().len(), 1);
        drop(s);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_finished_call_is_evicted_whole() {
        let mut s = Spool::open_in_memory(SpoolLimits { max_bytes: 1_000, max_age_ms: u64::MAX }).unwrap();
        for id in ["old", "live"] {
            s.begin_call(id, "{}", 0).unwrap();
        }
        for i in 0..5 {
            s.push(&seg("old", Channel::Far, i, 100, u64::from(i))).unwrap();
        }
        s.end_call("old", "{}").unwrap();
        let mut lost = 0;
        for i in 0..6 {
            let ev = s.push(&seg("live", Channel::Far, i, 100, 10 + u64::from(i))).unwrap();
            lost += ev.and_then(|e| e.count).unwrap_or(0);
        }
        assert_eq!(lost, 5, "a call with its first second gone can never be acked");
        assert_eq!(s.stats().unwrap().segments, 6);
        assert!(s.pending_calls().unwrap().contains(&"old".to_string()), "its call.end is still owed");
    }

    #[test]
    fn a_version_1_spool_keeps_its_audio() {
        // It stamped rows with milliseconds since the process started, which against a
        // wall clock is 1970.
        let dir = std::env::temp_dir().join(format!("sentinel-spool-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("spool.db");
        let old = Connection::open(&path).unwrap();
        old.pragma_update(None, "key", "k").unwrap();
        old.execute_batch(
            r#"PRAGMA journal_mode = WAL;
             CREATE TABLE segments (call_id TEXT NOT NULL, channel INTEGER NOT NULL,
               seq INTEGER NOT NULL, timestamp_ms INTEGER NOT NULL, flags INTEGER NOT NULL,
               payload BLOB NOT NULL, created_ms INTEGER NOT NULL,
               PRIMARY KEY (call_id, channel, seq)) WITHOUT ROWID;
             CREATE TABLE calls (call_id TEXT PRIMARY KEY, start_json TEXT NOT NULL,
               end_json TEXT, sealed INTEGER NOT NULL DEFAULT 0, created_ms INTEGER NOT NULL);
             INSERT INTO calls VALUES ('c', '{"user_uid":"a"}', NULL, 0, 40);
             INSERT INTO segments VALUES ('c', 1, 7, 7000, 0, x'0102', 9000);"#,
        )
        .unwrap();
        drop(old);
        let now = 1_790_000_000_000;
        let mut s = Spool::open(&path, "k", SpoolLimits::default(), now).unwrap();
        assert_eq!(s.maintain(now).unwrap(), None, "not evicted");
        let st = s.stats().unwrap();
        assert_eq!((st.segments, st.bytes), (1, 2));
        assert_eq!(s.pending_work(Some("a"), 9).unwrap().len(), 1);
        assert_eq!(s.orphans(None, now + 1).unwrap()[0].last_seq[&Channel::Near], 7);
        let mode: i64 = s.conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, 2, "incremental");
        drop(s);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_hot_queries_never_read_the_whole_backlog() {
        let s = Spool::open_in_memory(SpoolLimits::default()).unwrap();
        for (sql, n) in [
            (SQL_DEPTH, 0),
            (SQL_OLDEST, 0),
            (SQL_EXPIRE, 1),
            (SQL_EVICT, 1),
            (SQL_NEXT_SEGMENTS, 4),
        ] {
            let mut stmt = s.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let args = vec![1i64; n];
            let plan: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(args), |r| r.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            for step in &plan {
                // `min()` walks an index from its end; `LIMIT` stops the eviction scan.
                let bounded = step.starts_with("SEARCH")
                    || step.contains("USING COVERING INDEX segments_by_age")
                    || !step.contains("segments");
                assert!(bounded, "{sql}: {step}");
            }
        }
    }

    #[test]
    fn a_drained_backlog_gives_its_disk_back_and_the_log_stays_small() {
        let dir = std::env::temp_dir().join(format!("sentinel-spool-{}", uuid::Uuid::new_v4()));
        let path = dir.join("spool.db");
        let mut s = Spool::open(&path, "k", SpoolLimits::default(), 0).unwrap();
        s.begin_call("c", "{}", 0).unwrap();
        let rows: Vec<_> = (0..4_000).map(|i| seg("c", Channel::Far, i, 3_000, 0)).collect();
        for chunk in rows.chunks(40) {
            s.store(&CallBatch { call_id: "c", segments: chunk, ..Default::default() }, 0).unwrap();
        }
        let len = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
        let full = len(&path);
        assert!(full > 10_000_000);
        assert!(len(&dir.join("spool.db-wal")) < 3_000_000, "the log is checkpointed as it grows");
        s.ack("c", Channel::Far, 3_999).unwrap();
        for _ in 0..10 {
            s.maintain(0).unwrap();
        }
        s.conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
        assert!(len(&path) < 1_500_000, "{} bytes left of {full}", len(&path));
        drop(s);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn agents_in_several_windows_sessions_can_start_and_write_at_once() {
        let dir = std::env::temp_dir().join(format!("sentinel-spool-{}", uuid::Uuid::new_v4()));
        let path = dir.join("spool.db");
        let start = std::sync::Barrier::new(6);
        std::thread::scope(|s| {
            for who in 0..6 {
                let (path, start) = (&path, &start);
                s.spawn(move || {
                    start.wait();
                    let mut spool = Spool::open(path, "k", SpoolLimits::default(), 1).unwrap();
                    let call = format!("call-{who}");
                    let json = format!(r#"{{"user_uid":"uid-{who}"}}"#);
                    spool.begin_call(&call, &json, 1).unwrap();
                    for seq in 0..20 {
                        spool.push(&seg(&call, Channel::Far, seq, 100, 1)).unwrap();
                        spool.claim_upload(&format!("uid-{who}"), who, 1).unwrap();
                        if seq % 5 == 4 {
                            spool.ack(&call, Channel::Far, seq - 2).unwrap();
                            spool.maintain(1).unwrap();
                        }
                    }
                });
            }
        });
        let spool = Spool::open(&path, "k", SpoolLimits::default(), 1).unwrap();
        assert_eq!(spool.stats().unwrap().segments, 6 * 2);
        for who in 0..6 {
            let work = spool.pending_work(Some(&format!("uid-{who}")), 9).unwrap();
            assert_eq!(work.len(), 1);
            assert_eq!(work[0].call_id, format!("call-{who}"));
        }
        drop(spool);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_agent_at_a_time_uploads_a_persons_calls() {
        let spool = Spool::open_in_memory(SpoolLimits::default()).unwrap();
        let t = 1_000_000;
        assert!(spool.claim_upload("uid-a", 1, t).unwrap());
        assert!(!spool.claim_upload("uid-a", 2, t + 1).unwrap());
        assert!(spool.claim_upload("uid-b", 2, t + 1).unwrap(), "another person's are free");
        assert!(spool.claim_upload("uid-a", 1, t + 50_000).unwrap(), "renewed");
        assert!(!spool.claim_upload("uid-a", 2, t + UPLOAD_LEASE_MS).unwrap());
        assert!(spool.claim_upload("uid-a", 2, t + 50_000 + UPLOAD_LEASE_MS).unwrap(), "lapsed");
        spool.release_upload(2).unwrap();
        assert!(spool.claim_upload("uid-a", 1, t).unwrap());
        assert!(spool.claim_upload("uid-a", 2, 5).unwrap(), "the clock was put back");
    }
}
