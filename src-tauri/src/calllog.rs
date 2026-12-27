//! Persistent call log (SQLite). One row per call: who talked on which
//! frequency and protocol, for how long, and how clean the decode was.

use crate::aprs::AprsPacket;
use crate::decoder::{CallInfo, QualityInfo};
use rusqlite::{params, params_from_iter, Connection};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Log directory: `SDR_PLAY_LOG_DIR`, else `logs/` next to the project (kept off C:).
pub fn log_dir() -> PathBuf {
    std::env::var("SDR_PLAY_LOG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("logs")
        })
}

/// One logged call, as sent to the UI.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CallRow {
    pub id: i64,
    /// Unix time, ms.
    pub start_ms: i64,
    pub duration_ms: i64,
    pub freq_hz: u32,
    pub protocol: String,
    pub talkgroup: String,
    pub source: String,
    /// "CC 1", "NAC 293", ...
    pub access: String,
    pub slot: u8,
    pub encrypted: bool,
    pub emergency: bool,
    /// Average voice BER over the call, percent (when measured).
    pub ber_pct: Option<f64>,
    /// Call still on air.
    pub active: bool,
    /// Transmissions merged into this row (see [`Filter::group`]).
    pub count: u32,
    /// Start of the newest merged transmission, unix ms.
    pub last_ms: i64,
    /// Recordings of this call, oldest first.
    pub audio: Vec<i64>,
}

/// A finished recording to store.
pub struct NewRecording {
    pub start_ms: i64,
    pub end_ms: i64,
    pub duration_ms: i64,
    pub freq_hz: u32,
    pub protocol: String,
    pub talkgroup: String,
    pub source: String,
    /// Relative to the recordings folder.
    pub path: String,
}

/// One recorded transmission, as sent to the UI.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecordingRow {
    pub id: i64,
    pub start_ms: i64,
    pub duration_ms: i64,
    pub freq_hz: u32,
    pub protocol: String,
    pub talkgroup: String,
    pub source: String,
}

/// Decoded audio lags the call events by up to this much.
const AUDIO_LAG_MS: i64 = 1_500;

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Filter {
    /// Unix ms; 0 = no bound.
    pub from_ms: i64,
    pub to_ms: i64,
    /// "DMR", "P25", ... ("" = all). Matched as a prefix.
    pub protocol: String,
    /// Free text matched against talkgroup, source and frequency (MHz).
    pub text: String,
    pub limit: u32,
    /// Merge back-to-back transmissions of the same talker, frequency and access code.
    pub group: bool,
}

/// Everything heard on one frequency, from scanner activity and decoded calls.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FreqRow {
    pub freq_hz: u32,
    /// Times the scanner found it on air.
    pub count: u32,
    /// Listened time while on air, ms.
    pub on_air_ms: i64,
    pub first_ms: i64,
    pub last_ms: i64,
    /// Strongest level above the noise floor, dB.
    pub max_db: Option<f64>,
    /// Most frequent signal identification ("Analog FM", ...).
    pub label: String,
    /// Decoded digital calls.
    pub calls: u32,
    pub protocols: String,
    pub talkgroups: String,
    pub encrypted: bool,
}

/// The scanner seeing a channel again within this time is the same transmission.
const ACTIVITY_GAP_MS: i64 = 10_000;

/// A transmission found by the scanner that may still be going on.
struct OpenActivity {
    id: i64,
    last: i64,
    level: f32,
}

/// Transmissions further apart than this are not merged.
const GROUP_GAP_MS: i64 = 15 * 60 * 1000;

struct OpenCall {
    id: i64,
    start: i64,
    talkgroup: String,
    source: String,
    ber_sum: f64,
    ber_n: u32,
    encrypted: bool,
}

pub struct CallLog {
    conn: Mutex<Connection>,
    /// Calls on air, by (slot, protocol).
    open: Mutex<HashMap<(u8, String), OpenCall>>,
    /// Recent scanner activity, by frequency.
    activity: Mutex<HashMap<u32, OpenActivity>>,
}

impl CallLog {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let conn = Connection::open(path).map_err(|e| format!("cannot open call log: {e}"))?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub(crate) fn in_memory() -> Self {
        Self::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn init(conn: Connection) -> Result<Self, String> {
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS calls (
                 id INTEGER PRIMARY KEY,
                 start_ms INTEGER NOT NULL,
                 end_ms INTEGER,
                 freq_hz INTEGER NOT NULL,
                 protocol TEXT NOT NULL,
                 talkgroup TEXT NOT NULL,
                 source TEXT NOT NULL,
                 access TEXT NOT NULL,
                 slot INTEGER NOT NULL,
                 encrypted INTEGER NOT NULL,
                 emergency INTEGER NOT NULL,
                 ber_pct REAL
             );
             CREATE INDEX IF NOT EXISTS calls_start ON calls(start_ms);
             CREATE TABLE IF NOT EXISTS aprs (
                 id INTEGER PRIMARY KEY,
                 time_ms INTEGER NOT NULL,
                 freq_hz INTEGER NOT NULL,
                 source TEXT NOT NULL,
                 dest TEXT NOT NULL,
                 path TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 lat REAL,
                 lon REAL,
                 symbol TEXT NOT NULL,
                 name TEXT NOT NULL,
                 text TEXT NOT NULL,
                 raw TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS aprs_time ON aprs(time_ms);
             CREATE TABLE IF NOT EXISTS activity (
                 id INTEGER PRIMARY KEY,
                 start_ms INTEGER NOT NULL,
                 end_ms INTEGER NOT NULL,
                 on_air_ms INTEGER NOT NULL,
                 freq_hz INTEGER NOT NULL,
                 level_db REAL NOT NULL,
                 label TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS activity_end ON activity(end_ms);
             CREATE TABLE IF NOT EXISTS recordings (
                 id INTEGER PRIMARY KEY,
                 start_ms INTEGER NOT NULL,
                 end_ms INTEGER NOT NULL,
                 duration_ms INTEGER NOT NULL,
                 freq_hz INTEGER NOT NULL,
                 protocol TEXT NOT NULL,
                 talkgroup TEXT NOT NULL,
                 source TEXT NOT NULL,
                 path TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS recordings_freq ON recordings(freq_hz, start_ms);
             -- Calls left open by a crash or a power cut are closed at their start.
             UPDATE calls SET end_ms = start_ms WHERE end_ms IS NULL;",
        )
        .map_err(|e| format!("call log setup failed: {e}"))?;
        // Older rows stored the NAC as bare hex ("NAC 126"): rewrite as "NAC #126 / 294".
        let old: Vec<(i64, String)> = conn
            .prepare("SELECT id, access FROM calls WHERE access LIKE 'NAC %' AND access NOT LIKE 'NAC #%'")
            .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .unwrap_or_default();
        for (id, access) in old {
            if let Ok(v) = u64::from_str_radix(access.trim_start_matches("NAC ").trim(), 16) {
                let _ = conn.execute(
                    "UPDATE calls SET access = ?1 WHERE id = ?2",
                    params![format!("NAC #{v:03X} / {v}"), id],
                );
            }
        }
        Ok(Self {
            conn: Mutex::new(conn),
            open: Mutex::new(HashMap::new()),
            activity: Mutex::new(HashMap::new()),
        })
    }

    /// Feeds the decoder's current call list; opens and closes rows as calls start and end.
    pub fn on_calls(&self, calls: &[CallInfo], freq_hz: u32) {
        let now = now_ms();
        let conn = self.conn.lock().unwrap();
        let mut open = self.open.lock().unwrap();
        let mut seen = Vec::new();
        for c in calls
            .iter()
            .filter(|c| c.active && !(c.talkgroup.is_empty() && c.source.is_empty()))
        {
            let key = (c.slot, c.protocol.clone());
            seen.push(key.clone());
            let changed = open.get(&key).is_some_and(|o| {
                (!o.talkgroup.is_empty() && !c.talkgroup.is_empty() && o.talkgroup != c.talkgroup)
                    || (!o.source.is_empty() && !c.source.is_empty() && o.source != c.source)
            });
            if changed {
                if let Some(o) = open.remove(&key) {
                    close(&conn, &o, now);
                }
            }
            match open.get_mut(&key) {
                Some(o) => {
                    // Fill in details that arrive after the call started.
                    if (o.talkgroup.is_empty() && !c.talkgroup.is_empty())
                        || (o.source.is_empty() && !c.source.is_empty())
                        || (c.encrypted && !o.encrypted)
                    {
                        if o.talkgroup.is_empty() {
                            o.talkgroup = c.talkgroup.clone();
                        }
                        if o.source.is_empty() {
                            o.source = c.source.clone();
                        }
                        o.encrypted |= c.encrypted;
                        let _ = conn.execute(
                            "UPDATE calls SET talkgroup = ?1, source = ?2, encrypted = ?3 WHERE id = ?4",
                            params![o.talkgroup, o.source, o.encrypted, o.id],
                        );
                    }
                }
                None => {
                    let access = if c.access_kind.is_empty() {
                        String::new()
                    } else {
                        format!("{} {}", c.access_kind, c.access_value)
                    };
                    let res = conn.execute(
                        "INSERT INTO calls (start_ms, freq_hz, protocol, talkgroup, source, access, slot, encrypted, emergency)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        params![now, freq_hz, c.protocol, c.talkgroup, c.source, access, c.slot, c.encrypted, c.emergency],
                    );
                    if res.is_ok() {
                        open.insert(
                            key,
                            OpenCall {
                                id: conn.last_insert_rowid(),
                                start: now,
                                talkgroup: c.talkgroup.clone(),
                                source: c.source.clone(),
                                ber_sum: 0.0,
                                ber_n: 0,
                                encrypted: c.encrypted,
                            },
                        );
                    }
                }
            }
        }
        let ended: Vec<_> = open.keys().filter(|k| !seen.contains(k)).cloned().collect();
        for k in ended {
            if let Some(o) = open.remove(&k) {
                close(&conn, &o, now);
            }
        }
    }

    pub fn add_recording(&self, r: &NewRecording) -> Result<(), String> {
        self.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO recordings (start_ms, end_ms, duration_ms, freq_hz, protocol, talkgroup, source, path)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![r.start_ms, r.end_ms, r.duration_ms, r.freq_hz, r.protocol, r.talkgroup, r.source, r.path],
            )
            .map(|_| ())
            .map_err(|e| format!("cannot log recording: {e}"))
    }

    /// (protocol, talkgroup, source) of the newest call on `freq` during the given time.
    pub fn call_at(&self, freq: u32, start: i64, end: i64) -> Option<(String, String, String)> {
        self.conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT protocol, talkgroup, source FROM calls
                 WHERE freq_hz = ?1 AND start_ms <= ?3 AND COALESCE(end_ms, ?3) >= ?2 - ?4
                 ORDER BY start_ms DESC LIMIT 1",
                params![freq, start, end, AUDIO_LAG_MS],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok()
    }

    /// File of a recording, relative to the recordings folder.
    pub fn recording_path(&self, id: i64) -> Result<String, String> {
        self.conn
            .lock()
            .unwrap()
            .query_row("SELECT path FROM recordings WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .map_err(|_| "Ses kaydı bulunamadı".to_string())
    }

    /// Recorded transmissions, newest first.
    pub fn recordings(&self, f: &Filter) -> Result<Vec<RecordingRow>, String> {
        let (sql, args) = where_clause(f);
        let limit = if f.limit == 0 {
            500
        } else {
            f.limit.min(10_000)
        };
        let conn = self.conn.lock().unwrap();
        let mut st = conn
            .prepare(&format!(
                "SELECT id, start_ms, duration_ms, freq_hz, protocol, talkgroup, source
                 FROM recordings {sql} ORDER BY start_ms DESC LIMIT {limit}"
            ))
            .map_err(|e| e.to_string())?;
        let rows = st
            .query_map(params_from_iter(args.iter()), |r| {
                Ok(RecordingRow {
                    id: r.get(0)?,
                    start_ms: r.get(1)?,
                    duration_ms: r.get(2)?,
                    freq_hz: r.get(3)?,
                    protocol: r.get(4)?,
                    talkgroup: r.get(5)?,
                    source: r.get(6)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
    }

    /// Channels the scanner just saw on air: (frequency, dB above the noise floor).
    pub fn on_hits(&self, hits: &[(u32, f32)]) {
        self.hits_at(hits, now_ms());
    }

    fn hits_at(&self, hits: &[(u32, f32)], now: i64) {
        let conn = self.conn.lock().unwrap();
        let mut act = self.activity.lock().unwrap();
        act.retain(|_, a| now - a.last <= ACTIVITY_GAP_MS);
        for &(freq, level) in hits {
            if let Some(a) = act.get_mut(&freq) {
                a.last = now;
                a.level = a.level.max(level);
                let _ = conn.execute(
                    "UPDATE activity SET end_ms = ?1, level_db = ?2 WHERE id = ?3",
                    params![now, a.level, a.id],
                );
            } else if conn
                .execute(
                    "INSERT INTO activity (start_ms, end_ms, on_air_ms, freq_hz, level_db, label)
                     VALUES (?1, ?1, 0, ?2, ?3, '')",
                    params![now, freq, level],
                )
                .is_ok()
            {
                act.insert(
                    freq,
                    OpenActivity {
                        id: conn.last_insert_rowid(),
                        last: now,
                        level,
                    },
                );
            }
        }
    }

    /// The scanner left a channel after listening to it for `on_air_ms`.
    pub fn on_held(&self, freq: u32, on_air_ms: u32) {
        self.held_at(freq, on_air_ms, now_ms());
    }

    fn held_at(&self, freq: u32, on_air_ms: u32, now: i64) {
        let conn = self.conn.lock().unwrap();
        if let Some(a) = self.activity.lock().unwrap().get_mut(&freq) {
            a.last = now;
            let _ = conn.execute(
                "UPDATE activity SET end_ms = ?1, on_air_ms = on_air_ms + ?2 WHERE id = ?3",
                params![now, on_air_ms, a.id],
            );
        }
    }

    /// Signal identification of the channel the scanner is holding.
    pub fn on_label(&self, freq: u32, label: &str) {
        let conn = self.conn.lock().unwrap();
        if let Some(a) = self.activity.lock().unwrap().get(&freq) {
            let _ = conn.execute(
                "UPDATE activity SET label = ?1 WHERE id = ?2",
                params![label, a.id],
            );
        }
    }

    /// Per-frequency totals, most active first. Uses the time range and, as a
    /// frequency search, the text of the filter.
    pub fn summary(&self, f: &Filter) -> Result<Vec<FreqRow>, String> {
        let now = now_ms();
        let to = if f.to_ms > 0 { f.to_ms } else { i64::MAX };
        let pat = format!("%{}%", f.text.trim());
        let args = params![f.from_ms, to, pat];
        let err = |e: rusqlite::Error| e.to_string();
        const FREQ: &str = "printf('%.5f', freq_hz / 1e6) LIKE ?3";
        let mut map: HashMap<u32, FreqRow> = HashMap::new();
        let conn = self.conn.lock().unwrap();

        let mut st = conn
            .prepare(&format!(
                "SELECT freq_hz, COUNT(*), SUM(on_air_ms), MIN(start_ms), MAX(end_ms), MAX(level_db)
                 FROM activity WHERE end_ms >= ?1 AND start_ms <= ?2 AND {FREQ} GROUP BY freq_hz"
            ))
            .map_err(err)?;
        let mut rows = st.query(args).map_err(err)?;
        while let Some(r) = rows.next().map_err(err)? {
            let row = FreqRow {
                freq_hz: r.get(0).map_err(err)?,
                count: r.get(1).map_err(err)?,
                on_air_ms: r.get(2).map_err(err)?,
                first_ms: r.get(3).map_err(err)?,
                last_ms: r.get(4).map_err(err)?,
                max_db: r.get(5).map_err(err)?,
                ..Default::default()
            };
            map.insert(row.freq_hz, row);
        }

        let mut st = conn
            .prepare(&format!(
                "SELECT freq_hz, label FROM activity
                 WHERE label <> '' AND end_ms >= ?1 AND start_ms <= ?2 AND {FREQ}
                 GROUP BY freq_hz, label ORDER BY COUNT(*) DESC"
            ))
            .map_err(err)?;
        let mut rows = st.query(args).map_err(err)?;
        while let Some(r) = rows.next().map_err(err)? {
            if let Some(row) = map.get_mut(&r.get(0).map_err(err)?) {
                if row.label.is_empty() {
                    row.label = r.get(1).map_err(err)?;
                }
            }
        }

        let mut st = conn
            .prepare(&format!(
                "SELECT freq_hz, COUNT(*), SUM(COALESCE(end_ms, ?4) - start_ms), MIN(start_ms),
                        MAX(COALESCE(end_ms, ?4)), GROUP_CONCAT(DISTINCT protocol),
                        GROUP_CONCAT(DISTINCT NULLIF(talkgroup, '')), MAX(encrypted)
                 FROM calls WHERE COALESCE(end_ms, ?4) >= ?1 AND start_ms <= ?2 AND {FREQ}
                 GROUP BY freq_hz"
            ))
            .map_err(err)?;
        let mut rows = st.query(params![f.from_ms, to, pat, now]).map_err(err)?;
        while let Some(r) = rows.next().map_err(err)? {
            let freq: u32 = r.get(0).map_err(err)?;
            let on_air: i64 = r.get(2).map_err(err)?;
            let first: i64 = r.get(3).map_err(err)?;
            let last: i64 = r.get(4).map_err(err)?;
            let list = |i: usize| -> Result<String, String> {
                Ok(r.get::<_, Option<String>>(i)
                    .map_err(err)?
                    .unwrap_or_default()
                    .replace(',', ", "))
            };
            let row = map.entry(freq).or_insert_with(|| FreqRow {
                freq_hz: freq,
                first_ms: first,
                last_ms: last,
                ..Default::default()
            });
            row.calls = r.get(1).map_err(err)?;
            row.on_air_ms = row.on_air_ms.max(on_air);
            row.first_ms = row.first_ms.min(first);
            row.last_ms = row.last_ms.max(last);
            row.protocols = list(5)?;
            row.talkgroups = list(6)?;
            row.encrypted = r.get(7).map_err(err)?;
        }

        let mut out: Vec<FreqRow> = map.into_values().collect();
        out.sort_by_key(|r| (std::cmp::Reverse(r.count.max(r.calls)), r.freq_hz));
        Ok(out)
    }

    /// Writes the per-frequency summary as CSV.
    pub fn export_summary_csv(&self, f: &Filter, path: &Path) -> Result<usize, String> {
        let rows = self.summary(f)?;
        let mut out = String::from(
            "\u{feff}Frekans (MHz);Kaç defa;Çağrı;Tür;TG;Yayın süresi (sn);İlk;Son;En güçlü (dB);Şifreli\r\n",
        );
        for r in &rows {
            let kind = if r.protocols.is_empty() {
                &r.label
            } else {
                &r.protocols
            };
            out.push_str(&format!(
                "{};{};{};{};{};{};{};{};{};{}\r\n",
                text_cell(&format!("{:.5}", r.freq_hz as f64 / 1e6)),
                r.count,
                r.calls,
                csv(kind),
                csv(&r.talkgroups),
                r.on_air_ms / 1000,
                local_time(r.first_ms),
                local_time(r.last_ms),
                r.max_db.map(|d| format!("{d:.0}")).unwrap_or_default(),
                if r.encrypted { "evet" } else { "" },
            ));
        }
        std::fs::write(path, out).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(rows.len())
    }

    pub fn on_aprs(&self, p: &AprsPacket) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO aprs (time_ms, freq_hz, source, dest, path, kind, lat, lon, symbol, name, text, raw)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![p.time_ms, p.freq_hz, p.source, p.dest, p.path, p.kind, p.lat, p.lon, p.symbol, p.name, p.text, p.raw],
        );
    }

    /// APRS packets, newest first. `text` matches station, name and text.
    pub fn aprs_query(&self, f: &Filter) -> Result<Vec<AprsPacket>, String> {
        use rusqlite::types::Value;
        let mut conds = Vec::new();
        let mut args: Vec<Value> = Vec::new();
        if f.from_ms > 0 {
            conds.push("time_ms >= ?");
            args.push(Value::Integer(f.from_ms));
        }
        if !f.protocol.is_empty() {
            conds.push("kind = ?");
            args.push(Value::Text(f.protocol.clone()));
        }
        let text = f.text.trim();
        if !text.is_empty() {
            conds.push("(source LIKE ? OR name LIKE ? OR text LIKE ?)");
            for _ in 0..3 {
                args.push(Value::Text(format!("%{text}%")));
            }
        }
        let sql = if conds.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conds.join(" AND "))
        };
        let limit = if f.limit == 0 {
            500
        } else {
            f.limit.min(10_000)
        };
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT time_ms, freq_hz, source, dest, path, kind, lat, lon, symbol, name, text, raw
                 FROM aprs {sql} ORDER BY time_ms DESC LIMIT {limit}"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params_from_iter(args.iter()), |r| {
                Ok(AprsPacket {
                    time_ms: r.get(0)?,
                    freq_hz: r.get(1)?,
                    source: r.get(2)?,
                    dest: r.get(3)?,
                    path: r.get(4)?,
                    kind: r.get(5)?,
                    lat: r.get(6)?,
                    lon: r.get(7)?,
                    symbol: r.get(8)?,
                    name: r.get(9)?,
                    text: r.get(10)?,
                    raw: r.get(11)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
    }

    /// Adds a BER sample to every call on air.
    pub fn on_quality(&self, q: &QualityInfo) {
        if let Some(b) = q.ber_pct {
            for o in self.open.lock().unwrap().values_mut() {
                o.ber_sum += b as f64;
                o.ber_n += 1;
            }
        }
    }

    /// Closes every call on air (receiver stopped).
    pub fn close_all(&self) {
        let now = now_ms();
        let conn = self.conn.lock().unwrap();
        for (_, o) in self.open.lock().unwrap().drain() {
            close(&conn, &o, now);
        }
    }

    pub fn query(&self, f: &Filter) -> Result<Vec<CallRow>, String> {
        let (sql, args) = where_clause(f);
        let limit = if f.limit == 0 {
            500
        } else {
            f.limit.min(10_000)
        };
        let now = now_ms();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id, start_ms, end_ms, freq_hz, protocol, talkgroup, source, access, slot, encrypted, emergency, ber_pct
                 FROM calls {sql} ORDER BY start_ms DESC LIMIT {limit}"
            ))
            .map_err(|e| e.to_string())?;
        let open = self.open.lock().unwrap();
        let rows = stmt
            .query_map(params_from_iter(args.iter()), |r| {
                let id: i64 = r.get(0)?;
                let start: i64 = r.get(1)?;
                let end: Option<i64> = r.get(2)?;
                let live = open.values().find(|o| o.id == id);
                let ber = r.get::<_, Option<f64>>(11)?.or_else(|| {
                    live.filter(|o| o.ber_n > 0)
                        .map(|o| o.ber_sum / o.ber_n as f64)
                });
                Ok(CallRow {
                    id,
                    start_ms: start,
                    duration_ms: end.unwrap_or(now) - start,
                    freq_hz: r.get(3)?,
                    protocol: r.get(4)?,
                    talkgroup: r.get(5)?,
                    source: r.get(6)?,
                    access: r.get(7)?,
                    slot: r.get(8)?,
                    encrypted: r.get(9)?,
                    emergency: r.get(10)?,
                    ber_pct: ber,
                    active: end.is_none(),
                    count: 1,
                    last_ms: start,
                    audio: Vec::new(),
                })
            })
            .map_err(|e| e.to_string())?;
        let mut rows: Vec<CallRow> = rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?;
        // Digital recordings that overlap each call (the audio trails the call a little).
        let mut st = conn
            .prepare(
                "SELECT id FROM recordings
                 WHERE freq_hz = ?1 AND start_ms BETWEEN ?2 - ?5 AND ?3 + ?4 AND end_ms >= ?2
                   AND protocol NOT IN ('FM', 'AM')
                 ORDER BY start_ms",
            )
            .map_err(|e| e.to_string())?;
        let longest = (crate::recorder::MAX_SECONDS as i64 + 60) * 1000;
        for r in &mut rows {
            let end = r.start_ms + r.duration_ms;
            r.audio = st
                .query_map(
                    params![r.freq_hz, r.start_ms, end, AUDIO_LAG_MS, longest],
                    |x| x.get(0),
                )
                .and_then(|ids| ids.collect())
                .map_err(|e| e.to_string())?;
        }
        Ok(if f.group { group(rows) } else { rows })
    }

    /// Writes the filtered log as CSV (UTF-8 with BOM so Excel shows Turkish letters).
    pub fn export_csv(&self, f: &Filter, path: &Path) -> Result<usize, String> {
        let rows = self.query(&Filter {
            limit: 10_000,
            ..f.clone()
        })?;
        let mut out = String::from(
            "\u{feff}Zaman;İlk;Adet;Frekans (MHz);Protokol;TG;ID;Erişim;Slot;Süre (sn);BER %;Şifreli;Acil\r\n",
        );
        for r in &rows {
            out.push_str(&format!(
                "{};{};{};{};{};{};{};{};{};{};{};{};{}\r\n",
                local_time(r.last_ms),
                local_time(r.start_ms),
                r.count,
                text_cell(&format!("{:.5}", r.freq_hz as f64 / 1e6)),
                csv(&r.protocol),
                csv(&r.talkgroup),
                csv(&r.source),
                csv(&r.access),
                r.slot,
                text_cell(&format!("{:.1}", r.duration_ms as f64 / 1000.0)),
                r.ber_pct
                    .map(|b| text_cell(&format!("{b:.1}")))
                    .unwrap_or_default(),
                if r.encrypted { "evet" } else { "" },
                if r.emergency { "evet" } else { "" },
            ));
        }
        std::fs::write(path, out).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(rows.len())
    }
}

fn close(conn: &Connection, o: &OpenCall, now: i64) {
    let ber = (o.ber_n > 0).then(|| o.ber_sum / o.ber_n as f64);
    let _ = conn.execute(
        "UPDATE calls SET end_ms = ?1, ber_pct = ?2 WHERE id = ?3",
        params![now.max(o.start), ber, o.id],
    );
}

fn where_clause(f: &Filter) -> (String, Vec<rusqlite::types::Value>) {
    use rusqlite::types::Value;
    let mut conds = Vec::new();
    let mut args: Vec<Value> = Vec::new();
    if f.from_ms > 0 {
        conds.push("start_ms >= ?");
        args.push(Value::Integer(f.from_ms));
    }
    if f.to_ms > 0 {
        conds.push("start_ms <= ?");
        args.push(Value::Integer(f.to_ms));
    }
    if !f.protocol.is_empty() {
        conds.push("protocol LIKE ?");
        args.push(Value::Text(format!("{}%", f.protocol)));
    }
    let text = f.text.trim();
    if !text.is_empty() {
        conds.push("(talkgroup LIKE ? OR source LIKE ? OR printf('%.4f', freq_hz / 1e6) LIKE ?)");
        let pat = format!("%{text}%");
        for _ in 0..3 {
            args.push(Value::Text(pat.clone()));
        }
    }
    let sql = if conds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conds.join(" AND "))
    };
    (sql, args)
}

/// Merges back-to-back rows (newest first) of the same talker on the same channel.
fn group(rows: Vec<CallRow>) -> Vec<CallRow> {
    let mut out: Vec<CallRow> = Vec::new();
    for r in rows {
        if let Some(g) = out.last_mut() {
            let same = g.freq_hz == r.freq_hz
                && g.protocol == r.protocol
                && g.talkgroup == r.talkgroup
                && g.source == r.source
                && g.access == r.access;
            if same && g.start_ms - (r.start_ms + r.duration_ms) <= GROUP_GAP_MS {
                let ber = match (g.ber_pct, r.ber_pct) {
                    (Some(a), Some(b)) => {
                        let (wa, wb) = (g.duration_ms.max(1) as f64, r.duration_ms.max(1) as f64);
                        Some((a * wa + b * wb) / (wa + wb))
                    }
                    (a, b) => a.or(b),
                };
                g.start_ms = r.start_ms;
                g.duration_ms += r.duration_ms;
                g.count += r.count;
                // Older audio goes first; overs close together can share a file.
                let mut audio = r.audio;
                audio.extend(
                    g.audio
                        .iter()
                        .filter(|i| !audio.contains(i))
                        .copied()
                        .collect::<Vec<_>>(),
                );
                g.audio = audio;
                g.ber_pct = ber;
                g.encrypted |= r.encrypted;
                g.emergency |= r.emergency;
                continue;
            }
        }
        out.push(r);
    }
    out
}

/// A cell Excel keeps exactly as written (no "433.5", no locale reinterpretation).
fn text_cell(s: &str) -> String {
    format!("=\"{s}\"")
}

fn csv(s: &str) -> String {
    if s.contains([';', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// "2026-11-30 22:41:05" in local time (via SQLite, which knows the time zone).
pub fn local_time(ms: i64) -> String {
    Connection::open_in_memory()
        .and_then(|c| {
            c.query_row(
                "SELECT datetime(?1 / 1000, 'unixepoch', 'localtime')",
                [ms],
                |r| r.get::<_, String>(0),
            )
        })
        .unwrap_or_else(|_| ms.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(slot: u8, tg: &str, src: &str, active: bool) -> CallInfo {
        CallInfo {
            slot,
            active,
            protocol: "DMR".into(),
            talkgroup: tg.into(),
            source: src.into(),
            access_kind: "CC".into(),
            access_value: "1".into(),
            encrypted: false,
            emergency: false,
            elapsed_ms: 0,
        }
    }

    #[test]
    fn logs_one_row_per_call() {
        let log = CallLog::in_memory();
        log.on_calls(&[call(1, "1", "", true)], 433_500_000);
        // Source shows up later: same call, filled in.
        log.on_calls(&[call(1, "1", "2001", true)], 433_500_000);
        log.on_quality(&QualityInfo {
            voice_ok_pct: None,
            ber_pct: Some(2.0),
        });
        log.on_quality(&QualityInfo {
            voice_ok_pct: None,
            ber_pct: Some(4.0),
        });
        let live = log.query(&Filter::default()).unwrap();
        assert_eq!(live.len(), 1);
        assert!(live[0].active);
        log.on_calls(&[call(1, "1", "2001", false)], 433_500_000);
        // A different talker on the same slot is a new call.
        log.on_calls(&[call(1, "9", "3105", true)], 433_500_000);
        log.close_all();

        let rows = log.query(&Filter::default()).unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        let first = rows.iter().find(|r| r.talkgroup == "1").unwrap();
        assert_eq!(first.source, "2001");
        assert_eq!(first.access, "CC 1");
        assert_eq!(first.ber_pct, Some(3.0));
        assert!(!first.active);

        let found = log
            .query(&Filter {
                text: "3105".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(found.len(), 1);
        let by_freq = log
            .query(&Filter {
                text: "433.5".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(by_freq.len(), 2);
        let p25 = log
            .query(&Filter {
                protocol: "P25".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(p25.is_empty());
    }

    #[test]
    fn calls_carry_their_recordings() {
        let log = CallLog::in_memory();
        log.on_calls(&[call(1, "1", "2001", true)], 433_500_000);
        log.close_all();
        let start = log.query(&Filter::default()).unwrap()[0].start_ms;
        let rec = |freq_hz, start_ms, protocol: &str| NewRecording {
            start_ms,
            end_ms: start_ms + 4_000,
            duration_ms: 4_000,
            freq_hz,
            protocol: protocol.into(),
            talkgroup: "1".into(),
            source: "2001".into(),
            path: "x.wav".into(),
        };
        for r in [
            rec(433_500_000, start + 600, "DMR"),
            rec(433_500_000, start + 60_000, "DMR"),
            rec(433_500_000, start, "FM"),
            rec(446_000_000, start, "DMR"),
        ] {
            log.add_recording(&r).unwrap();
        }
        assert_eq!(log.query(&Filter::default()).unwrap()[0].audio, vec![1]);
        assert_eq!(
            log.call_at(433_500_000, start + 600, start + 4_600)
                .unwrap()
                .1,
            "1"
        );
        assert_eq!(log.recordings(&Filter::default()).unwrap().len(), 4);
    }

    #[test]
    fn summarises_activity_per_frequency() {
        let log = CallLog::in_memory();
        let fm = 433_500_000;
        // Two sweeps 3 s apart see one transmission; an hour later there is another.
        log.hits_at(&[(fm, 12.0), (446_006_250, 8.0)], 1_000_000);
        log.held_at(fm, 2_000, 1_002_000);
        log.on_label(fm, "Analog FM");
        log.hits_at(&[(fm, 20.0)], 1_005_000);
        log.held_at(fm, 1_000, 1_006_000);
        log.hits_at(&[(fm, 15.0)], 4_600_000);
        // A decoded call on a third channel, never seen by the scanner.
        log.on_calls(&[call(1, "9", "3105", true)], 439_000_000);
        log.close_all();

        let rows = log.summary(&Filter::default()).unwrap();
        assert_eq!(rows.len(), 3, "{rows:?}");
        let r = &rows[0];
        assert_eq!((r.freq_hz, r.count, r.on_air_ms), (fm, 2, 3_000));
        assert_eq!((r.first_ms, r.last_ms), (1_000_000, 4_600_000));
        assert_eq!((r.max_db, r.label.as_str()), (Some(20.0), "Analog FM"));
        let d = rows.iter().find(|r| r.freq_hz == 439_000_000).unwrap();
        assert_eq!((d.count, d.calls), (0, 1));
        assert_eq!((d.protocols.as_str(), d.talkgroups.as_str()), ("DMR", "9"));

        let late = log
            .summary(&Filter {
                from_ms: 4_000_000,
                text: "433.5".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!((late.len(), late[0].count), (1, 1));
    }

    #[test]
    fn groups_back_to_back_transmissions() {
        let log = CallLog::in_memory();
        for _ in 0..3 {
            log.on_calls(&[call(1, "1", "2001", true)], 433_500_000);
            log.on_calls(&[], 433_500_000);
        }
        log.on_calls(&[call(1, "1", "3105", true)], 433_500_000);
        log.close_all();
        assert_eq!(log.query(&Filter::default()).unwrap().len(), 4);
        let g = log
            .query(&Filter {
                group: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(g.len(), 2, "{g:?}");
        assert_eq!((g[0].source.as_str(), g[0].count), ("3105", 1));
        assert_eq!((g[1].source.as_str(), g[1].count), ("2001", 3));
        assert!(g[1].last_ms >= g[1].start_ms);
    }
}
