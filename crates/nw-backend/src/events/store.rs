//! The `events` table (schema v7, `kept` since v9, `detection` since v12, see [`crate::db::schema`]). Times are
//! milliseconds since the Unix epoch, like the recording index.

use nw_core::event::{EventKind, EventRecord, EventSource};
use rusqlite::{params, Connection, OptionalExtension, Row};

const COLUMNS: &str = "id, ts, end_ts, camera_id, event_type, source, topic, score, zones, \
                       bbox, thumbnail, detail, acknowledged, kept, detection";

/// Most events one query returns.
pub const MAX_LIST: u32 = 1000;

pub fn insert(conn: &Connection, record: &EventRecord, seen_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO events (id, ts, end_ts, last_ts, camera_id, event_type, source, \
         topic, score, zones, bbox, thumbnail, detail, acknowledged, kept, detection) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            record.id,
            record.start_ms,
            record.end_ms,
            seen_ms,
            record.camera_id,
            record.kind.as_str(),
            record.source.as_str(),
            record.topic,
            record.score.filter(|score| (0.0..=1.0).contains(score)),
            zones_json(record),
            bbox_json(record),
            record.thumbnail,
            record.detail,
            record.acknowledged,
            record.kept,
            record.detection,
        ],
    )
    .map(|_| ())
}

/// Store an event's new state. An event deleted meanwhile stays deleted.
pub fn update(conn: &Connection, record: &EventRecord, seen_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE events SET end_ts = ?2, last_ts = ?3, score = ?4, zones = ?5, bbox = ?6, \
         thumbnail = ?7, detail = ?8, detection = ?9 WHERE id = ?1",
        params![
            record.id,
            record.end_ms,
            seen_ms,
            record.score.filter(|score| (0.0..=1.0).contains(score)),
            zones_json(record),
            bbox_json(record),
            record.thumbnail,
            record.detail,
            record.detection,
        ],
    )
    .map(|_| ())
}

/// Change a bookmark's note (`Some(None)` clears it) or whether its footage
/// is kept. `None` when there is no bookmark with this id.
pub fn edit_bookmark(
    conn: &Connection,
    id: i64,
    note: Option<Option<&str>>,
    kept: Option<bool>,
) -> rusqlite::Result<Option<EventRecord>> {
    if let Some(note) = note {
        conn.execute(
            "UPDATE events SET detail = ?2 WHERE id = ?1 AND event_type = 'bookmark'",
            params![id, note],
        )?;
    }
    if let Some(kept) = kept {
        conn.execute(
            "UPDATE events SET kept = ?2 WHERE id = ?1 AND event_type = 'bookmark'",
            params![id, kept],
        )?;
    }
    Ok(get(conn, id)?.filter(|record| record.kind == EventKind::Bookmark))
}

pub fn touch(conn: &Connection, ids: &[i64], seen_ms: i64) -> rusqlite::Result<()> {
    let mut statement =
        conn.prepare_cached("UPDATE events SET last_ts = ?2 WHERE id = ?1 AND end_ts IS NULL")?;
    for id in ids {
        statement.execute(params![id, seen_ms])?;
    }
    Ok(())
}

/// Close events left open by a backend that stopped, at the last time they
/// were seen going on.
pub fn close_dangling(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE events SET end_ts = MAX(ts, COALESCE(last_ts, ts)) WHERE end_ts IS NULL",
        [],
    )
}

pub fn max_id(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COALESCE(MAX(id), 0) FROM events", [], |r| r.get(0))
}

pub fn get(conn: &Connection, id: i64) -> rusqlite::Result<Option<EventRecord>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM events WHERE id = ?1"),
        [id],
        from_row,
    )
    .optional()
}

/// Alerts (never detections) stored with an id above `after_id` that started
/// at or after `since_ms`, oldest first, at most `limit`: what a cloud notice
/// cursor has not yet covered. Events a plugin raised (source `plugin`) come
/// back when `plugins` is set; all others when their kind is one of `kinds`.
pub fn alerts_after(
    conn: &Connection,
    after_id: i64,
    since_ms: i64,
    kinds: &[EventKind],
    plugins: bool,
    limit: u32,
) -> rusqlite::Result<Vec<EventRecord>> {
    if kinds.is_empty() && !plugins {
        return Ok(Vec::new());
    }
    let mut alternatives = Vec::new();
    if !kinds.is_empty() {
        let marks = vec!["?"; kinds.len()].join(", ");
        alternatives.push(format!("(source <> 'plugin' AND event_type IN ({marks}))"));
    }
    if plugins {
        alternatives.push("(source = 'plugin' AND topic IS NOT NULL)".to_owned());
    }
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM events WHERE id > ?1 AND ts >= ?2 AND detection = 0 \
         AND ({}) ORDER BY id ASC LIMIT {}",
        alternatives.join(" OR "),
        limit.min(MAX_LIST * 4)
    ))?;
    let mut values: Vec<rusqlite::types::Value> = vec![after_id.into(), since_ms.into()];
    values.extend(kinds.iter().map(|k| k.as_str().to_owned().into()));
    let rows = statement.query_map(rusqlite::params_from_iter(values), from_row)?;
    rows.collect()
}

/// One entry of `events.list`'s `choices` (the same list of choices rules
/// use): a kind of event that is not a plugin's, or a plugin's events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// `kind:<kind>`: events of that kind that no plugin raised.
    Kind(EventKind),
    /// `plugin:<id>`: events the plugin raised; `plugin:*`: any plugin's.
    Plugin(String),
}

impl Choice {
    /// Parse `kind:<kind>`, `plugin:<id>` or `plugin:*`.
    pub fn parse(text: &str) -> Result<Self, String> {
        if let Some(name) = text.strip_prefix("kind:") {
            return EventKind::parse_any(name)
                .map(Self::Kind)
                .ok_or_else(|| format!("Unknown event kind '{name}'"));
        }
        match text.strip_prefix("plugin:") {
            Some(id) if id == "*" || valid_plugin_id(id) => Ok(Self::Plugin(id.to_owned())),
            _ => Err(format!(
                "A choice is 'kind:<kind>', 'plugin:<id>' or 'plugin:*', not '{text}'"
            )),
        }
    }
}

/// A plugin's id as rules, notices and the inventory carry it:
/// 1 to 64 of `a-z 0-9 . _ -`.
pub fn valid_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

/// The `events.list` filters beyond the first ones (camera, kind, status,
/// dates, text), as `events.sources` names them (`list_filters`): a client
/// offers them only to a recorder that says it has them, since an older one
/// ignores parameters it does not know.
pub const LIST_FILTERS: [&str; 5] = ["objects", "zones", "min_score", "time_of_day", "sort"];

/// Most object kinds or zones one `events.list` names.
pub const MAX_NAMED: usize = 64;

/// How `events.list` orders events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Order {
    /// Newest first.
    #[default]
    Time,
    /// Highest score first, then newest first; events without a score last.
    Score,
}

/// A clock-time window on the recorder's local clock, in minutes of the day
/// (0..1440), both ends included to the end of their minute. It wraps past
/// midnight when `from` is after `to` (22:00 to 06:00).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeOfDay {
    pub from: u16,
    pub to: u16,
}

impl TimeOfDay {
    /// `"HH:MM"` (00:00 to 23:59) as minutes of the day.
    pub fn parse_clock(text: &str) -> Option<u16> {
        let (hours, minutes) = text.split_once(':')?;
        let digits = |part: &str| part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit());
        if !digits(hours) || !digits(minutes) {
            return None;
        }
        let hours: u16 = hours.parse().ok().filter(|h| *h < 24)?;
        let minutes: u16 = minutes.parse().ok().filter(|m| *m < 60)?;
        Some(hours * 60 + minutes)
    }
}

// Historical or manually imported rows may have a score outside the unit
// interval. Treat them like an absent score for both paging and display.
const VALID_SCORE: &str = "(CASE WHEN score BETWEEN 0 AND 1 THEN score END)";

/// A score as the recorder stores it: every score is an `f32`, so a value a
/// client sends (0.7, read back from JSON) is compared as the same `f32`.
fn stored_score(score: f32) -> f64 {
    f64::from(score)
}

/// Which events `events.list` returns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Filter {
    pub cameras: Vec<String>,
    pub kinds: Vec<EventKind>,
    /// When not empty, replaces `kinds`: any of these (see [`Choice`]).
    pub choices: Vec<Choice>,
    /// Events going on at any time in `[from_ms, to_ms]`.
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    /// Paging: only events that sort after this one (newest first).
    pub before: Option<(i64, i64)>,
    pub unacknowledged_only: bool,
    pub ongoing: Option<bool>,
    /// Literal, case-insensitive phrase across event text and current camera names.
    pub search: Option<String>,
    pub search_cameras: Vec<String>,
    /// Only events from this source, and with this exact topic (an analytics
    /// plugin's events: source `plugin`, topic its id).
    pub source: Option<EventSource>,
    pub topic: Option<String>,
    /// Only what a plugin detected, by the plugin's name for the object
    /// ("Person", "Car"; ASCII case does not matter). Events an older
    /// recorder stored as person, vehicle or animal count as those names.
    pub objects: Vec<String>,
    /// Only events in one of these zones (zone ids).
    pub zones: Vec<String>,
    /// Only events with a score of at least this (0..1).
    pub min_score: Option<f32>,
    /// Only events that started in this window of each day.
    pub time_of_day: Option<TimeOfDay>,
    pub order: Order,
    /// Paging by score (`order` [`Order::Score`], with `before`): the score
    /// of the last event listed, `None` when it had none.
    pub before_score: Option<f32>,
    pub limit: u32,
}

/// The recorder's offset from UTC at `unix_s`, in seconds: its time zone
/// setting, else the system's (`crate::local_time`); UTC when unreadable.
pub fn recorder_offset(unix_s: i64) -> i32 {
    time::OffsetDateTime::from_unix_timestamp(unix_s)
        .ok()
        .and_then(crate::local_time::offset_at)
        .map_or(0, time::UtcOffset::whole_seconds)
}

/// Newest first, or by score (see [`Filter`]). Clock times are the
/// recorder's.
pub fn list(conn: &Connection, filter: &Filter) -> rusqlite::Result<Vec<EventRecord>> {
    list_in(conn, filter, &recorder_offset)
}

/// Seconds between checks for a change of UTC offset (no time zone changes
/// its offset twice within six hours).
const OFFSET_STEP_S: i64 = 6 * 3600;
/// Most spans of one offset a time-of-day filter looks at, and most checks
/// (about 137 years of history); past them the last offset holds.
const MAX_OFFSET_SPANS: usize = 512;
const MAX_OFFSET_STEPS: u32 = 200_000;

/// `[start, end)` spans of whole seconds over `lo_s..=hi_s`, each with the one
/// offset (seconds east of UTC) it has; the first starts and the last ends
/// unbounded (`None`).
fn offset_spans(
    lo_s: i64,
    hi_s: i64,
    offset: &dyn Fn(i64) -> i32,
) -> Vec<(Option<i64>, Option<i64>, i32)> {
    let mut spans = Vec::new();
    let mut start = None;
    let mut current = offset(lo_s);
    let mut at = lo_s;
    let mut steps = 0;
    while at < hi_s && spans.len() < MAX_OFFSET_SPANS && steps < MAX_OFFSET_STEPS {
        steps += 1;
        let next = at.saturating_add(OFFSET_STEP_S).min(hi_s);
        if offset(next) != current {
            // The first second with the new offset.
            let (mut low, mut high) = (at, next);
            while high - low > 1 {
                let middle = low + (high - low) / 2;
                if offset(middle) == current {
                    low = middle;
                } else {
                    high = middle;
                }
            }
            spans.push((start, Some(high), current));
            start = Some(high);
            current = offset(high);
        }
        at = next;
    }
    spans.push((start, None, current));
    spans
}

/// The SQL condition "started in `window` on the local clock", exact through
/// changes of offset (daylight saving time) between `lo_ms` and `hi_ms`.
fn time_of_day_clause(
    window: TimeOfDay,
    lo_ms: i64,
    hi_ms: i64,
    offset: &dyn Fn(i64) -> i32,
) -> String {
    let (from, to) = (i64::from(window.from) * 60, i64::from(window.to) * 60 + 59);
    let spans = offset_spans(lo_ms.div_euclid(1000), hi_ms.div_euclid(1000), offset);
    let parts: Vec<String> = spans
        .into_iter()
        .map(|(start, end, offset)| {
            // Seconds of the local day; numbers only, nothing a client sent.
            let second = format!("(((ts / 1000 + {offset}) % 86400 + 86400) % 86400)");
            let mut terms = vec![if window.from <= window.to {
                format!("{second} BETWEEN {from} AND {to}")
            } else {
                format!("({second} >= {from} OR {second} <= {to})")
            }];
            if let Some(start) = start {
                terms.push(format!("ts >= {}", start.saturating_mul(1000)));
            }
            if let Some(end) = end {
                terms.push(format!("ts < {}", end.saturating_mul(1000)));
            }
            format!("({})", terms.join(" AND "))
        })
        .collect();
    format!("({})", parts.join(" OR "))
}

/// [`list`] with the local clock's offset given (seconds east of UTC at a
/// Unix time): tests use fixed zones.
pub fn list_in(
    conn: &Connection,
    filter: &Filter,
    offset: &dyn Fn(i64) -> i32,
) -> rusqlite::Result<Vec<EventRecord>> {
    let mut clauses: Vec<String> = Vec::new();
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    let mut bind = |value: rusqlite::types::Value| {
        values.push(value);
        format!("?{}", values.len())
    };
    if !filter.cameras.is_empty() {
        let marks: Vec<String> = filter
            .cameras
            .iter()
            .map(|c| bind(c.clone().into()))
            .collect();
        clauses.push(format!("camera_id IN ({})", marks.join(", ")));
    }
    if !filter.choices.is_empty() {
        let mut alternatives = Vec::new();
        for choice in &filter.choices {
            alternatives.push(match choice {
                Choice::Kind(kind) => {
                    let mark = bind(kind.as_str().to_owned().into());
                    format!("(event_type = {mark} AND source <> 'plugin')")
                }
                Choice::Plugin(id) if id == "*" => "source = 'plugin'".to_owned(),
                Choice::Plugin(id) => {
                    let mark = bind(id.clone().into());
                    format!("(source = 'plugin' AND topic = {mark})")
                }
            });
        }
        clauses.push(format!("({})", alternatives.join(" OR ")));
    } else if !filter.kinds.is_empty() {
        // `object` also finds what older recorders stored as person, vehicle
        // or animal.
        let mut names: Vec<String> = filter.kinds.iter().map(|k| k.as_str().to_owned()).collect();
        if filter.kinds.contains(&EventKind::Object) {
            names.extend(EventKind::LEGACY.iter().map(|(name, _)| (*name).to_owned()));
        }
        let marks: Vec<String> = names.into_iter().map(|name| bind(name.into())).collect();
        clauses.push(format!("event_type IN ({})", marks.join(", ")));
    }
    if let Some(to) = filter.to_ms {
        let mark = bind(to.into());
        clauses.push(format!("ts <= {mark}"));
    }
    if let Some(from) = filter.from_ms {
        let mark = bind(from.into());
        clauses.push(format!("(end_ts IS NULL OR end_ts >= {mark})"));
    }
    if let Some((ts, id)) = filter.before {
        let ts = bind(ts.into());
        let id = bind(id.into());
        let older = format!("(ts < {ts} OR (ts = {ts} AND id < {id}))");
        clauses.push(match (filter.order, filter.before_score) {
            (Order::Time, _) => older,
            // After a scored event: lower scores, the same score but older,
            // and every event without a score.
            (Order::Score, Some(score)) => {
                let score = bind(stored_score(score).into());
                format!("({VALID_SCORE} IS NULL OR {VALID_SCORE} < {score} OR ({VALID_SCORE} = {score} AND {older}))")
            }
            (Order::Score, None) => format!("({VALID_SCORE} IS NULL AND {older})"),
        });
    }
    if filter.unacknowledged_only {
        clauses.push("acknowledged = 0".into());
    }
    if let Some(source) = filter.source {
        let mark = bind(source.as_str().to_owned().into());
        clauses.push(format!("source = {mark}"));
    }
    if let Some(topic) = &filter.topic {
        let mark = bind(topic.clone().into());
        clauses.push(format!("topic = {mark}"));
    }
    if let Some(ongoing) = filter.ongoing {
        clauses.push(
            if ongoing {
                "end_ts IS NULL"
            } else {
                "end_ts IS NOT NULL"
            }
            .into(),
        );
    }
    if let Some(search) = filter.search.as_ref().filter(|s| !s.is_empty()) {
        // instr(), not LIKE: %, _ and quotes are ordinary search characters.
        let mark = bind(search.clone().into());
        let mut alternatives = vec![format!(
            "instr(lower(replace(event_type, '_', ' ')), {mark}) > 0 OR \
             instr(lower(COALESCE(detail, '')), {mark}) > 0 OR \
             instr(lower(COALESCE(topic, '')), {mark}) > 0 OR \
             instr(lower(source), {mark}) > 0 OR \
             instr(lower(COALESCE(camera_id, '')), {mark}) > 0 OR \
             instr(lower(CASE event_type \
             WHEN 'line_crossing' THEN 'Line crossed' \
             WHEN 'digital_input' THEN 'Alarm input' \
             WHEN 'disk_low' THEN 'Recording drive almost full' \
             WHEN 'storage_missing' THEN 'Recording storage missing' \
             WHEN 'plugin_offline' THEN 'Plugin offline' \
             WHEN 'backup_failed' THEN 'Cloud Backup failed' \
             WHEN 'backup_stream_changed' THEN 'Backup stream changed' \
             WHEN 'plugin_lagging' THEN 'Plugin connection too slow' \
             WHEN 'recording_warning' THEN 'Recording problem' \
             WHEN 'archive_failed' THEN 'Archive failing' \
             WHEN 'index_failed' THEN 'Recording index not written' \
             WHEN 'camera_moved' THEN 'Camera address changed' \
             WHEN 'backend_started' THEN 'NeuroWatch started' \
             WHEN 'tamper' THEN 'Tampering' ELSE replace(event_type, '_', ' ') END), {mark}) > 0"
        )];
        if !filter.search_cameras.is_empty() {
            let marks: Vec<String> = filter
                .search_cameras
                .iter()
                .map(|c| bind(c.clone().into()))
                .collect();
            alternatives.push(format!("camera_id IN ({})", marks.join(", ")));
        }
        clauses.push(format!("({})", alternatives.join(" OR ")));
    }
    if !filter.objects.is_empty() {
        let names: Vec<&str> = filter.objects.iter().map(|o| o.trim()).collect();
        let marks: Vec<String> = names
            .iter()
            .map(|name| bind((*name).to_owned().into()))
            .collect();
        let mut alternatives = vec![format!(
            "(event_type = 'object' AND trim(COALESCE(detail, '')) COLLATE NOCASE IN ({}))",
            marks.join(", ")
        )];
        // Stored by an older recorder: read as "Person", "Vehicle", "Animal".
        let legacy: Vec<String> = EventKind::LEGACY
            .iter()
            .filter(|(_, label)| names.iter().any(|n| n.eq_ignore_ascii_case(label)))
            .map(|(stored, _)| bind((*stored).to_owned().into()))
            .collect();
        if !legacy.is_empty() {
            alternatives.push(format!("event_type IN ({})", legacy.join(", ")));
        }
        clauses.push(format!("({})", alternatives.join(" OR ")));
    }
    if !filter.zones.is_empty() {
        let marks: Vec<String> = filter
            .zones
            .iter()
            .map(|zone| bind(zone.clone().into()))
            .collect();
        clauses.push(format!(
            "(zones IS NOT NULL AND EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(events.zones) \
             THEN events.zones ELSE '[]' END) WHERE json_each.value IN ({})))",
            marks.join(", ")
        ));
    }
    if let Some(min) = filter.min_score {
        let mark = bind(stored_score(min).into());
        clauses.push(format!("{VALID_SCORE} >= {mark}"));
    }
    if let Some(window) = filter.time_of_day {
        // The span of history the offsets must cover.
        let (lowest, highest): (Option<i64>, Option<i64>) =
            conn.query_row("SELECT MIN(ts), MAX(ts) FROM events", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        if let (Some(lowest), Some(highest)) = (lowest, highest) {
            let highest = filter
                .to_ms
                .map_or(highest, |to| highest.min(to))
                .max(lowest);
            clauses.push(time_of_day_clause(window, lowest, highest, offset));
        }
    }
    let limit = bind(i64::from(filter.limit.clamp(1, MAX_LIST)).into());
    let condition = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let order = match filter.order {
        Order::Time => "ts DESC, id DESC".to_owned(),
        Order::Score => format!("{VALID_SCORE} IS NULL, {VALID_SCORE} DESC, ts DESC, id DESC"),
    };
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM events {condition} ORDER BY {order} LIMIT {limit}"
    ))?;
    let rows = statement.query_map(rusqlite::params_from_iter(values), from_row)?;
    rows.collect()
}

/// What the stored events of each camera name: the objects plugins detected
/// (their names, each once whatever its ASCII case, as first seen) and the
/// zones (ids). For the filters a client offers beside the cameras' own zones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seen {
    pub objects: std::collections::BTreeMap<String, Vec<String>>,
    pub zones: std::collections::BTreeMap<String, Vec<String>>,
}

/// Most distinct (camera, name) pairs [`seen`] reads of each.
const MAX_SEEN: u32 = 4096;

/// The objects and zones the stored events name, by camera.
pub fn seen(conn: &Connection) -> rusqlite::Result<Seen> {
    let mut seen = Seen::default();
    let mut statement = conn.prepare(&format!(
        "SELECT DISTINCT camera_id, event_type, trim(COALESCE(detail, '')) FROM events \
         WHERE camera_id IS NOT NULL AND (event_type IN ('person', 'vehicle', 'animal') \
         OR (event_type = 'object' AND trim(COALESCE(detail, '')) <> '')) LIMIT {MAX_SEEN}"
    ))?;
    let rows = statement.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (camera, stored, detail) = row?;
        let name = match EventKind::parse_legacy(&stored) {
            Some((_, label)) => label.to_owned(),
            None => detail,
        };
        let names = seen.objects.entry(camera).or_default();
        if !names.iter().any(|known| known.eq_ignore_ascii_case(&name)) {
            names.push(name);
        }
    }
    let mut statement = conn.prepare(&format!(
        "SELECT DISTINCT events.camera_id, json_each.value FROM events, \
         json_each(CASE WHEN json_valid(events.zones) THEN events.zones ELSE '[]' END) \
         WHERE events.zones IS NOT NULL AND events.camera_id IS NOT NULL \
         AND json_each.type = 'text' LIMIT {MAX_SEEN}"
    ))?;
    let rows = statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (camera, zone) = row?;
        seen.zones.entry(camera).or_default().push(zone);
    }
    for names in seen.objects.values_mut().chain(seen.zones.values_mut()) {
        names.sort_by_key(|name| name.to_lowercase());
    }
    Ok(seen)
}

pub fn acknowledge(conn: &Connection, ids: &[i64], acknowledged: bool) -> rusqlite::Result<usize> {
    let mut statement = conn.prepare_cached("UPDATE events SET acknowledged = ?2 WHERE id = ?1")?;
    let mut changed = 0;
    for id in ids {
        changed += statement.execute(params![id, acknowledged])?;
    }
    Ok(changed)
}

/// Delete events; returns their thumbnails (relative paths) to remove.
pub fn delete(conn: &Connection, ids: &[i64]) -> rusqlite::Result<Vec<String>> {
    let mut thumbnails = Vec::new();
    for id in ids {
        let thumbnail: Option<Option<String>> = conn
            .query_row("SELECT thumbnail FROM events WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        conn.execute("DELETE FROM events WHERE id = ?1", [id])?;
        thumbnails.extend(thumbnail.flatten());
    }
    Ok(thumbnails)
}

/// Delete finished events that ended before `before_ms`; returns their
/// thumbnails to remove.
pub fn prune(conn: &Connection, before_ms: i64) -> rusqlite::Result<Vec<String>> {
    let thumbnails = {
        let mut statement = conn.prepare(
            "SELECT thumbnail FROM events WHERE end_ts IS NOT NULL AND end_ts < ?1 \
             AND kept = 0 AND thumbnail IS NOT NULL",
        )?;
        let rows = statement.query_map([before_ms], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    conn.execute(
        "DELETE FROM events WHERE end_ts IS NOT NULL AND end_ts < ?1 AND kept = 0",
        [before_ms],
    )?;
    Ok(thumbnails)
}

/// Finished events with a picture, not kept, among the `span` ids after
/// `after`: (id, picture), oldest first.
pub fn pictures(conn: &Connection, after: i64, span: i64) -> rusqlite::Result<Vec<(i64, String)>> {
    let mut statement = conn.prepare_cached(
        "SELECT id, thumbnail FROM events WHERE id > ?1 AND id <= ?2 \
         AND thumbnail IS NOT NULL AND end_ts IS NOT NULL AND kept = 0 ORDER BY id",
    )?;
    let rows = statement.query_map([after, after.saturating_add(span)], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    rows.collect()
}

/// The lowest and highest event id (1 and 0 without events).
pub fn id_range(conn: &Connection) -> rusqlite::Result<(i64, i64)> {
    Ok((
        conn.query_row("SELECT COALESCE(MIN(id), 1) FROM events", [], |r| r.get(0))?,
        conn.query_row("SELECT COALESCE(MAX(id), 0) FROM events", [], |r| r.get(0))?,
    ))
}

/// Forget the pictures of `ids`; the events stay. Events kept since they were
/// listed are left alone. Returns those forgotten.
pub fn forget_pictures(conn: &mut Connection, ids: &[i64]) -> rusqlite::Result<Vec<i64>> {
    let change = conn.transaction()?;
    let mut forgotten = Vec::new();
    {
        let mut statement = change
            .prepare_cached("UPDATE events SET thumbnail = NULL WHERE id = ?1 AND kept = 0")?;
        for id in ids {
            if statement.execute([id])? > 0 {
                forgotten.push(*id);
            }
        }
    }
    change.commit()?;
    Ok(forgotten)
}

fn zones_json(record: &EventRecord) -> Option<String> {
    (!record.zones.is_empty())
        .then(|| serde_json::to_string(&record.zones).ok())
        .flatten()
}

fn bbox_json(record: &EventRecord) -> Option<String> {
    record
        .bbox
        .and_then(|bbox| serde_json::to_string(&bbox).ok())
}

fn from_row(row: &Row<'_>) -> rusqlite::Result<EventRecord> {
    let stored_kind: String = row.get(4)?;
    let source: String = row.get(5)?;
    // An older recorder stored what plugins found as person, vehicle, animal:
    // they read as objects named by their old kind.
    let (kind, legacy_detail) = match EventKind::parse(&stored_kind) {
        Some(kind) => (kind, None),
        None => match EventKind::parse_legacy(&stored_kind) {
            Some((kind, detail)) => (kind, Some(detail)),
            None => (EventKind::CameraEvent, None),
        },
    };
    let zones: Option<String> = row.get(8)?;
    let bbox: Option<String> = row.get(9)?;
    Ok(EventRecord {
        id: row.get(0)?,
        start_ms: row.get(1)?,
        end_ms: row.get(2)?,
        camera_id: row.get(3)?,
        kind,
        source: EventSource::parse(&source).unwrap_or(EventSource::System),
        topic: row.get(6)?,
        score: row
            .get::<_, Option<f64>>(7)?
            .filter(|score| (0.0..=1.0).contains(score))
            .map(|s| s as f32),
        zones: zones
            .and_then(|z| serde_json::from_str(&z).ok())
            .unwrap_or_default(),
        bbox: bbox.and_then(|b| serde_json::from_str(&b).ok()),
        thumbnail: row.get(10)?,
        detail: match legacy_detail {
            Some(name) => Some(name.to_owned()),
            None => row.get(11)?,
        },
        acknowledged: row.get(12)?,
        kept: row.get(13)?,
        detection: row.get(14)?,
        legacy: legacy_detail.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        id: i64,
        cam: Option<&str>,
        kind: EventKind,
        start: i64,
        end: Option<i64>,
    ) -> EventRecord {
        EventRecord {
            id,
            camera_id: cam.map(str::to_owned),
            kind,
            source: EventSource::System,
            start_ms: start,
            end_ms: end,
            topic: None,
            score: Some(0.5),
            zones: vec!["z1".into()],
            bbox: Some([0.1, 0.2, 0.3, 0.4]),
            thumbnail: None,
            detail: None,
            acknowledged: false,
            kept: false,
            detection: false,
            legacy: false,
        }
    }

    fn db_with(records: &[EventRecord]) -> Connection {
        let conn = crate::db::connection::open_in_memory().expect("db");
        for r in records {
            insert(&conn, r, r.start_ms).expect("insert");
        }
        conn
    }

    #[test]
    fn a_record_round_trips() {
        let original = record(1, Some("a"), EventKind::Intrusion, 10, Some(20));
        let conn = db_with(std::slice::from_ref(&original));
        assert_eq!(get(&conn, 1).unwrap(), Some(original));
        assert_eq!(get(&conn, 2).unwrap(), None);
    }

    #[test]
    fn list_filters_by_camera_kind_and_overlapping_time_newest_first() {
        let conn = db_with(&[
            record(1, Some("a"), EventKind::Motion, 100, Some(200)),
            record(2, Some("b"), EventKind::Motion, 150, Some(160)),
            record(3, Some("a"), EventKind::CameraOffline, 300, None),
            record(4, None, EventKind::DiskLow, 400, Some(410)),
        ]);
        let ids = |filter: Filter| -> Vec<i64> {
            list(
                &conn,
                &Filter {
                    limit: 100,
                    ..filter
                },
            )
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect()
        };
        assert_eq!(ids(Filter::default()), [4, 3, 2, 1]);
        assert_eq!(
            ids(Filter {
                cameras: vec!["a".into()],
                ..Default::default()
            }),
            [3, 1]
        );
        assert_eq!(
            ids(Filter {
                kinds: vec![EventKind::Motion],
                ..Default::default()
            }),
            [2, 1]
        );
        // Going on during 180..350: #1 (until 200) and the open #3.
        assert_eq!(
            ids(Filter {
                from_ms: Some(180),
                to_ms: Some(350),
                ..Default::default()
            }),
            [3, 1]
        );
        assert_eq!(
            ids(Filter {
                before: Some((300, 3)),
                ..Default::default()
            }),
            [2, 1]
        );
        assert_eq!(
            list(
                &conn,
                &Filter {
                    limit: 1,
                    ..Default::default()
                }
            )
            .unwrap()
            .len(),
            1
        );
    }

    #[test]
    fn kept_bookmarks_never_expire() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::schema::apply_migrations(&conn).unwrap();
        let mut kept = record(1, Some("c"), EventKind::Bookmark, 10, Some(10));
        kept.kept = true;
        insert(&conn, &kept, 10).unwrap();
        insert(
            &conn,
            &record(2, Some("c"), EventKind::Bookmark, 10, Some(10)),
            10,
        )
        .unwrap();
        prune(&conn, 1_000).unwrap();
        assert!(get(&conn, 1).unwrap().is_some_and(|r| r.kept));
        assert!(get(&conn, 2).unwrap().is_none());
        assert!(edit_bookmark(&conn, 1, None, Some(false))
            .unwrap()
            .is_some_and(|r| !r.kept));
    }

    #[test]
    fn list_filters_by_source_and_exact_topic() {
        let mut motion = record(1, Some("a"), EventKind::Motion, 100, Some(200));
        motion.source = EventSource::Plugin;
        motion.topic = Some("nw.motion".into());
        let mut other = record(2, Some("a"), EventKind::Motion, 110, Some(210));
        other.source = EventSource::Plugin;
        other.topic = Some("nw.motion.extra".into());
        let builtin = record(3, Some("a"), EventKind::Motion, 120, Some(220));
        let conn = db_with(&[motion, other, builtin]);
        let ids = |source: Option<EventSource>, topic: Option<&str>| -> Vec<i64> {
            let filter = Filter {
                source,
                topic: topic.map(str::to_owned),
                limit: 100,
                ..Filter::default()
            };
            list(&conn, &filter).unwrap().iter().map(|e| e.id).collect()
        };
        assert_eq!(ids(Some(EventSource::Plugin), Some("nw.motion")), vec![1]);
        assert_eq!(ids(Some(EventSource::Plugin), None), vec![2, 1]);
        assert_eq!(ids(None, None), vec![3, 2, 1]);
    }

    #[test]
    fn updates_never_bring_back_a_deleted_event() {
        let mut open = record(1, Some("a"), EventKind::Motion, 100, None);
        let conn = db_with(std::slice::from_ref(&open));
        delete(&conn, &[1]).unwrap();
        open.end_ms = Some(150);
        update(&conn, &open, 150).unwrap();
        assert_eq!(get(&conn, 1).unwrap(), None);
    }

    #[test]
    fn search_is_literal_and_combines_with_status_and_paging() {
        let mut alarm = record(1, Some("a"), EventKind::DigitalInput, 100, Some(200));
        alarm.detail = Some("Loading dock at 95% capacity".into());
        alarm.topic = Some("Device/Trigger/Relay".into());
        let conn = db_with(&[
            alarm,
            record(2, Some("b"), EventKind::CameraOffline, 150, None),
            record(3, Some("a"), EventKind::DigitalInput, 300, None),
        ]);
        let ids = |search: &str, extra: Filter| -> Vec<i64> {
            list(
                &conn,
                &Filter {
                    search: Some(search.into()),
                    limit: 100,
                    ..extra
                },
            )
            .unwrap()
            .iter()
            .map(|e| e.id)
            .collect()
        };
        assert_eq!(ids("alarm input", Filter::default()), [3, 1]);
        assert_eq!(ids("loading dock", Filter::default()), [1]);
        assert_eq!(ids("relay", Filter::default()), [1]);
        assert_eq!(ids("95%", Filter::default()), [1]);
        assert!(ids("_", Filter::default()).is_empty());
        assert!(ids("' OR 1=1 --", Filter::default()).is_empty());
        assert_eq!(
            ids(
                "alarm",
                Filter {
                    ongoing: Some(false),
                    ..Default::default()
                }
            ),
            [1]
        );
        assert_eq!(
            ids(
                "alarm",
                Filter {
                    ongoing: Some(true),
                    ..Default::default()
                }
            ),
            [3]
        );
        assert_eq!(
            ids(
                "alarm",
                Filter {
                    before: Some((300, 3)),
                    ..Default::default()
                }
            ),
            [1]
        );
        assert_eq!(
            ids(
                "entrance",
                Filter {
                    search_cameras: vec!["b".into()],
                    ..Default::default()
                }
            ),
            [2]
        );
    }

    #[test]
    fn prune_removes_only_finished_old_events() {
        let conn = db_with(&[
            record(1, Some("a"), EventKind::Motion, 100, Some(200)),
            record(2, Some("a"), EventKind::Motion, 100, None),
            record(3, Some("a"), EventKind::Motion, 500, Some(600)),
        ]);
        prune(&conn, 300).unwrap();
        let left: Vec<i64> = list(
            &conn,
            &Filter {
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap()
        .iter()
        .map(|r| r.id)
        .collect();
        assert_eq!(left, [3, 2]);
    }

    #[test]
    fn acknowledge_marks_events() {
        let conn = db_with(&[record(1, Some("a"), EventKind::Motion, 1, Some(2))]);
        assert_eq!(acknowledge(&conn, &[1, 9], true).unwrap(), 1);
        assert!(get(&conn, 1).unwrap().unwrap().acknowledged);
        let unacknowledged = list(
            &conn,
            &Filter {
                unacknowledged_only: true,
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(unacknowledged.is_empty());
    }
    /// A row as an older recorder stored it (`kind` can be a removed name).
    fn raw(
        conn: &Connection,
        id: i64,
        kind: &str,
        source: &str,
        topic: Option<&str>,
        detail: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO events (id, ts, end_ts, last_ts, camera_id, event_type, source, topic, \
             detail, acknowledged, kept, detection) VALUES (?1, ?1, ?1, ?1, 'cam', ?2, ?3, ?4, ?5, 0, 0, 0)",
            params![id, kind, source, topic, detail],
        )
        .expect("insert");
    }

    #[test]
    fn rows_stored_as_person_vehicle_animal_read_as_legacy_objects() {
        let conn = crate::db::connection::open_in_memory().unwrap();
        raw(
            &conn,
            1,
            "person",
            "plugin",
            Some("nw.detect"),
            Some("person"),
        );
        raw(&conn, 2, "vehicle", "plugin", Some("nw.detect"), None);
        raw(&conn, 3, "animal", "plugin", Some("nw.detect"), Some("Dog"));
        raw(
            &conn,
            4,
            "object",
            "plugin",
            Some("nw.detect"),
            Some("Forklift"),
        );
        raw(&conn, 5, "motion", "onvif", None, None);
        raw(&conn, 6, "no_such_kind", "system", None, None);
        let read = |id| get(&conn, id).unwrap().unwrap();
        for (id, detail) in [(1, "Person"), (2, "Vehicle"), (3, "Animal")] {
            let record = read(id);
            assert_eq!(record.kind, EventKind::Object, "{id}");
            assert!(record.legacy, "{id}");
            assert_eq!(record.detail.as_deref(), Some(detail), "{id}");
            assert_eq!(record.source, EventSource::Plugin);
            assert_eq!(record.topic.as_deref(), Some("nw.detect"));
            let json = serde_json::to_value(&record).unwrap();
            assert_eq!(
                (json["kind"].as_str(), json["legacy"].as_bool()),
                (Some("object"), Some(true))
            );
        }
        // A current plugin event is not legacy, and `legacy` stays out of its JSON.
        let current = read(4);
        assert!(!current.legacy && current.detail.as_deref() == Some("Forklift"));
        assert!(serde_json::to_value(&current)
            .unwrap()
            .get("legacy")
            .is_none());
        assert!(!read(5).legacy);
        assert_eq!(
            read(6).kind,
            EventKind::CameraEvent,
            "unknown kinds still read as camera events"
        );
    }

    #[test]
    fn old_rows_still_count_as_activity_and_are_found_as_objects() {
        let conn = crate::db::connection::open_in_memory().unwrap();
        raw(&conn, 1, "person", "plugin", Some("nw.detect"), None);
        raw(&conn, 2, "vehicle", "plugin", Some("nw.detect"), None);
        raw(
            &conn,
            3,
            "object",
            "plugin",
            Some("nw.detect"),
            Some("Forklift"),
        );
        raw(&conn, 4, "tamper", "onvif", None, None);
        let activity: i64 = conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM events WHERE event_type IN {}",
                    EventKind::ACTIVITY_SQL
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(activity, 3);
        let ids = |kinds: Vec<EventKind>| -> Vec<i64> {
            let mut ids: Vec<i64> = list(
                &conn,
                &Filter {
                    kinds,
                    limit: 50,
                    ..Default::default()
                },
            )
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();
            ids.sort_unstable();
            ids
        };
        assert_eq!(ids(vec![EventKind::Object]), [1, 2, 3]);
        assert_eq!(ids(vec![EventKind::Tamper]), [4]);
        assert_eq!(
            ids(vec![EventKind::Tamper, EventKind::Object]),
            [1, 2, 3, 4]
        );
    }

    #[test]
    fn choices_match_plugin_events_by_plugin_and_other_events_by_kind() {
        let conn = crate::db::connection::open_in_memory().unwrap();
        raw(&conn, 1, "motion", "onvif", None, None);
        raw(&conn, 2, "motion", "plugin", Some("nw.motion"), None);
        raw(
            &conn,
            3,
            "object",
            "plugin",
            Some("nw.detect"),
            Some("Forklift"),
        );
        raw(&conn, 4, "person", "plugin", Some("nw.detect"), None);
        raw(&conn, 5, "tamper", "onvif", None, None);
        raw(&conn, 6, "object", "plugin", Some("nw.other"), Some("Dog"));
        let ids = |choices: &[&str]| -> Vec<i64> {
            let choices = choices.iter().map(|c| Choice::parse(c).unwrap()).collect();
            let filter = Filter {
                choices,
                kinds: vec![EventKind::Tamper],
                limit: 50,
                ..Default::default()
            };
            let mut ids: Vec<i64> = list(&conn, &filter).unwrap().iter().map(|r| r.id).collect();
            ids.sort_unstable();
            ids
        };
        // Camera motion: the camera's, not the Motion plugin's. Choices replace `kinds`.
        assert_eq!(ids(&["kind:motion"]), [1]);
        assert_eq!(ids(&["plugin:nw.motion"]), [2]);
        assert_eq!(ids(&["plugin:nw.detect"]), [3, 4], "legacy rows too");
        assert_eq!(ids(&["plugin:*"]), [2, 3, 4, 6]);
        assert_eq!(ids(&["kind:motion", "plugin:nw.other"]), [1, 6]);
        assert_eq!(ids(&["kind:tamper", "plugin:nw.detect"]), [3, 4, 5]);
        // A plugin's events are not found by their kind.
        assert!(ids(&["kind:object"]).is_empty());
        // Parsing.
        assert_eq!(
            Choice::parse("kind:motion"),
            Ok(Choice::Kind(EventKind::Motion))
        );
        assert_eq!(Choice::parse("plugin:*"), Ok(Choice::Plugin("*".into())));
        for bad in [
            "motion",
            "kind:nope",
            "plugin:",
            "plugin:Bad Id",
            "plugin:a b",
            "x:y",
            "",
        ] {
            assert!(Choice::parse(bad).is_err(), "{bad}");
        }
        // The removed kinds, as a client might still name them, find old objects.
        assert_eq!(
            Choice::parse("kind:person"),
            Ok(Choice::Kind(EventKind::Object))
        );
    }

    /// An object a plugin detected, as the hub stores it.
    fn detected(id: i64, cam: &str, label: &str, at: i64) -> EventRecord {
        let mut record = record(id, Some(cam), EventKind::Object, at, Some(at + 10));
        record.source = EventSource::Plugin;
        record.topic = Some("nw.detect".into());
        record.detail = Some(label.into());
        record.zones = Vec::new();
        record.score = None;
        record
    }

    fn listed(conn: &Connection, filter: Filter) -> Vec<i64> {
        list_in(
            conn,
            &Filter {
                limit: 100,
                ..filter
            },
            &|_| 0,
        )
        .unwrap()
        .iter()
        .map(|r| r.id)
        .collect()
    }

    #[test]
    fn objects_are_found_by_the_plugins_name_for_them_in_any_case() {
        let conn = db_with(&[
            detected(1, "a", "Person", 100),
            detected(2, "a", "Car", 200),
            detected(3, "b", "car ", 300),
            record(4, Some("a"), EventKind::Motion, 400, Some(410)),
        ]);
        raw(&conn, 5, "person", "plugin", Some("nw.detect"), None);
        raw(
            &conn,
            6,
            "vehicle",
            "plugin",
            Some("nw.detect"),
            Some("Truck"),
        );
        let objects = |names: &[&str]| Filter {
            objects: names.iter().map(|n| (*n).to_owned()).collect(),
            ..Default::default()
        };
        assert_eq!(listed(&conn, objects(&["CAR"])), [3, 2]);
        // Older rows read as Person and Vehicle are found by those names.
        assert_eq!(listed(&conn, objects(&["person"])), [1, 5]);
        assert_eq!(listed(&conn, objects(&["Vehicle", "Person"])), [1, 6, 5]);
        assert!(listed(&conn, objects(&["Motion"])).is_empty());
        assert!(listed(&conn, objects(&["' OR 1=1 --"])).is_empty());
        // With the other filters.
        assert_eq!(
            listed(
                &conn,
                Filter {
                    cameras: vec!["a".into()],
                    ..objects(&["car"])
                }
            ),
            [2]
        );
    }

    #[test]
    fn zones_find_events_in_any_of_them() {
        let mut gate = detected(1, "a", "Person", 100);
        gate.zones = vec!["gate".into(), "drive".into()];
        let mut drive = record(2, Some("a"), EventKind::Motion, 200, Some(210));
        drive.zones = vec!["drive".into()];
        let mut none = record(3, Some("a"), EventKind::Motion, 300, Some(310));
        none.zones = Vec::new();
        let conn = db_with(&[gate, drive, none]);
        // A row whose zones are not JSON is passed over, never an error.
        conn.execute("UPDATE events SET zones = 'not json' WHERE id = 3", [])
            .unwrap();
        let zones = |names: &[&str]| Filter {
            zones: names.iter().map(|n| (*n).to_owned()).collect(),
            ..Default::default()
        };
        assert_eq!(listed(&conn, zones(&["gate"])), [1]);
        assert_eq!(listed(&conn, zones(&["drive"])), [2, 1]);
        assert_eq!(listed(&conn, zones(&["gate", "drive"])), [2, 1]);
        assert!(listed(&conn, zones(&["dri"])).is_empty(), "whole ids only");
        assert!(listed(&conn, zones(&["not json"])).is_empty());
    }

    #[test]
    fn a_minimum_score_leaves_out_lower_and_unscored_events() {
        let scored = |id, score: Option<f32>| {
            let mut event = record(id, Some("a"), EventKind::Motion, id * 100, Some(id * 100));
            event.score = score;
            event
        };
        let conn = db_with(&[
            scored(1, Some(0.7)),
            scored(2, Some(0.69)),
            scored(3, None),
            scored(4, Some(1.0)),
        ]);
        let at_least = |min: f32| Filter {
            min_score: Some(min),
            ..Default::default()
        };
        // 0.7 as sent matches the 0.7 stored (both are the same f32).
        assert_eq!(listed(&conn, at_least(0.7)), [4, 1]);
        assert_eq!(listed(&conn, at_least(0.0)), [4, 2, 1]);
        assert_eq!(listed(&conn, at_least(1.0)), [4]);
    }

    #[test]
    fn invalid_scores_are_unscored_in_history_and_paging() {
        let records: Vec<_> = [
            Some(0.5),
            None,
            Some(f32::NAN),
            Some(f32::INFINITY),
            Some(-0.1),
            Some(1.1),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, score)| {
            let id = i as i64 + 1;
            let mut event = record(id, Some("a"), EventKind::Motion, id, Some(id));
            event.score = score;
            event
        })
        .collect();
        let conn = db_with(&records);
        // Older databases may contain values that predate validation.
        conn.execute("UPDATE events SET score = 1.5 WHERE id = 6", [])
            .unwrap();
        conn.execute("UPDATE events SET score = ?1 WHERE id = 4", [f64::INFINITY])
            .unwrap();
        conn.execute("UPDATE events SET score = -1 WHERE id = 5", [])
            .unwrap();
        let filter = Filter {
            order: Order::Score,
            limit: 2,
            ..Default::default()
        };
        let first = list_in(&conn, &filter, &|_| 0).unwrap();
        assert_eq!(
            first.iter().map(|event| event.id).collect::<Vec<_>>(),
            [1, 6]
        );
        assert_eq!(first[1].score, None);
        let next = list_in(
            &conn,
            &Filter {
                before: Some((6, 6)),
                ..filter.clone()
            },
            &|_| 0,
        )
        .unwrap();
        assert_eq!(
            next.iter().map(|event| event.id).collect::<Vec<_>>(),
            [5, 4]
        );
        assert!(next.iter().all(|event| event.score.is_none()));
        assert_eq!(
            listed(
                &conn,
                Filter {
                    min_score: Some(0.0),
                    ..filter
                }
            ),
            [1]
        );
    }

    #[test]
    fn by_score_the_highest_come_first_and_unscored_last_page_by_page() {
        let scored = |id: i64, at: i64, score: Option<f32>| {
            let mut event = record(id, Some("a"), EventKind::Motion, at, Some(at));
            event.score = score;
            event
        };
        let conn = db_with(&[
            scored(1, 100, Some(0.3)),
            scored(2, 200, None),
            scored(3, 300, Some(0.9)),
            scored(4, 400, Some(0.3)),
            scored(5, 500, None),
            scored(6, 600, Some(0.1)),
            scored(7, 400, Some(0.3)),
        ]);
        let by_score = Filter {
            order: Order::Score,
            ..Default::default()
        };
        // Ties: newest first, then the higher id.
        let all = listed(&conn, by_score.clone());
        assert_eq!(all, [3, 7, 4, 1, 6, 5, 2]);
        // Page by page, two at a time, nothing lost or repeated.
        let mut paged = Vec::new();
        let mut cursor: Option<(i64, i64, Option<f32>)> = None;
        loop {
            let page = list_in(
                &conn,
                &Filter {
                    before: cursor.map(|(ts, id, _)| (ts, id)),
                    before_score: cursor.and_then(|(_, _, score)| score),
                    limit: 2,
                    ..by_score.clone()
                },
                &|_| 0,
            )
            .unwrap();
            let Some(last) = page.last() else { break };
            cursor = Some((last.start_ms, last.id, last.score));
            paged.extend(page.iter().map(|r| r.id));
        }
        assert_eq!(paged, all);
        // A cursor sent back as JSON: 0.3 read as f64 still finds its place.
        let after = listed(
            &conn,
            Filter {
                before: Some((400, 4)),
                before_score: Some(serde_json::from_str::<f64>("0.3").unwrap() as f32),
                ..by_score.clone()
            },
        );
        assert_eq!(after, [1, 6, 5, 2]);
        // Newest first stays the default, whatever the scores.
        assert_eq!(listed(&conn, Filter::default()), [6, 5, 7, 4, 3, 2, 1]);
        // With a minimum score.
        assert_eq!(
            listed(
                &conn,
                Filter {
                    min_score: Some(0.3),
                    ..by_score
                }
            ),
            [3, 7, 4, 1]
        );
    }

    #[test]
    fn clock_times_are_hours_and_minutes() {
        assert_eq!(TimeOfDay::parse_clock("00:00"), Some(0));
        assert_eq!(TimeOfDay::parse_clock("23:59"), Some(1439));
        assert_eq!(TimeOfDay::parse_clock("07:05"), Some(425));
        for bad in ["24:00", "7:05", "07:60", "07-05", "+1:00", "07:05:00", ""] {
            assert_eq!(TimeOfDay::parse_clock(bad), None, "{bad}");
        }
    }

    const HOUR_MS: i64 = 3_600_000;
    const DAY_MS: i64 = 24 * HOUR_MS;

    #[test]
    fn a_time_of_day_applies_to_every_day_on_the_local_clock() {
        // Three days in UTC+2: events at local 01:30, 08:00, 12:59, 13:00,
        // 22:15 each day.
        let offset = 2 * HOUR_MS;
        let mut records = Vec::new();
        for day in 0..3 {
            for (n, local) in [(1, 90), (2, 480), (3, 779), (4, 780), (5, 1335)] {
                let at = day * DAY_MS + local * 60_000 - offset;
                let at = at + DAY_MS;
                records.push(record(
                    day * 10 + n,
                    Some("a"),
                    EventKind::Motion,
                    at,
                    Some(at),
                ));
            }
        }
        let conn = db_with(&records);
        let window = |from: u16, to: u16| -> Vec<i64> {
            let mut ids: Vec<i64> = list_in(
                &conn,
                &Filter {
                    time_of_day: Some(TimeOfDay { from, to }),
                    limit: 100,
                    ..Default::default()
                },
                &|_| 7200,
            )
            .unwrap()
            .iter()
            .map(|r| r.id % 10)
            .collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        // 08:00 to 12:59: up to the end of 12:59.
        assert_eq!(window(480, 779), [2, 3]);
        // Past midnight: 22:00 to 06:00.
        assert_eq!(window(1320, 360), [1, 5]);
        assert_eq!(window(0, 1439), [1, 2, 3, 4, 5]);
        // Every day of a date range.
        let ranged = list_in(
            &conn,
            &Filter {
                time_of_day: Some(TimeOfDay { from: 480, to: 480 }),
                from_ms: Some(2 * DAY_MS),
                to_ms: Some(4 * DAY_MS),
                limit: 100,
                ..Default::default()
            },
            &|_| 7200,
        )
        .unwrap();
        assert_eq!(
            ranged.iter().map(|r| r.id).collect::<Vec<_>>(),
            [22, 12],
            "08:00 of the second and third days"
        );
    }

    #[test]
    fn a_time_of_day_follows_a_change_of_offset() {
        // Local time is UTC+1 until a moment, UTC+2 after (daylight saving).
        let change_ms = 10 * DAY_MS + 3_600_000;
        let offset = move |unix_s: i64| {
            if unix_s * 1000 < change_ms {
                3600
            } else {
                7200
            }
        };
        // 08:30 local before the change and after it.
        let before = 9 * DAY_MS + 8 * HOUR_MS + 30 * 60_000 - HOUR_MS;
        let after = 12 * DAY_MS + 8 * HOUR_MS + 30 * 60_000 - 2 * HOUR_MS;
        // 09:30 local after the change: 08:30 if the old offset were used.
        let later = 12 * DAY_MS + 9 * HOUR_MS + 30 * 60_000 - 2 * HOUR_MS;
        let conn = db_with(&[
            record(1, Some("a"), EventKind::Motion, before, None),
            record(2, Some("a"), EventKind::Motion, after, None),
            record(3, Some("a"), EventKind::Motion, later, None),
        ]);
        let found: Vec<i64> = list_in(
            &conn,
            &Filter {
                time_of_day: Some(TimeOfDay { from: 510, to: 539 }),
                limit: 100,
                ..Default::default()
            },
            &offset,
        )
        .unwrap()
        .iter()
        .map(|r| r.id)
        .collect();
        assert_eq!(found, [2, 1]);
        // The change is found to the second.
        let spans = offset_spans(0, 20 * 86_400, &offset);
        assert_eq!(
            spans,
            [
                (None, Some(change_ms / 1000), 3600),
                (Some(change_ms / 1000), None, 7200)
            ]
        );
    }

    #[test]
    fn the_objects_and_zones_seen_are_listed_by_camera() {
        let mut gate = detected(1, "a", "Person", 100);
        gate.zones = vec!["gate".into(), "drive".into()];
        let conn = db_with(&[
            gate,
            detected(2, "a", "car", 200),
            detected(3, "a", "CAR", 300),
            detected(4, "b", "Dog", 400),
            record(5, Some("b"), EventKind::Motion, 500, Some(510)),
            record(6, None, EventKind::DiskLow, 600, Some(610)),
        ]);
        raw(&conn, 7, "vehicle", "plugin", Some("nw.detect"), None);
        let seen = seen(&conn).unwrap();
        // One name whatever its case.
        assert_eq!(seen.objects["a"].len(), 2);
        assert!(seen.objects["a"][0].eq_ignore_ascii_case("car"));
        assert_eq!(seen.objects["a"][1], "Person");
        assert_eq!(seen.objects["b"], ["Dog"]);
        assert_eq!(seen.objects["cam"], ["Vehicle"]);
        assert_eq!(seen.zones["a"], ["drive", "gate"]);
        // `record` gives motion the zone z1.
        assert_eq!(seen.zones["b"], ["z1"]);
        assert!(!seen.zones.contains_key("cam"));
    }

    #[test]
    fn missed_alerts_include_plugin_events_when_asked_and_never_detections() {
        let conn = crate::db::connection::open_in_memory().unwrap();
        raw(&conn, 1, "motion", "onvif", None, None);
        raw(&conn, 2, "motion", "plugin", Some("nw.motion"), None);
        raw(
            &conn,
            3,
            "object",
            "plugin",
            Some("nw.detect"),
            Some("Forklift"),
        );
        raw(&conn, 4, "tamper", "onvif", None, None);
        conn.execute("UPDATE events SET detection = 1 WHERE id = 3", [])
            .unwrap();
        raw(&conn, 5, "object", "plugin", Some("nw.detect"), Some("Dog"));
        let ids = |kinds: &[EventKind], plugins: bool| -> Vec<i64> {
            alerts_after(&conn, 0, 0, kinds, plugins, 50)
                .unwrap()
                .iter()
                .map(|r| r.id)
                .collect()
        };
        assert_eq!(
            ids(&[EventKind::Motion], false),
            [1],
            "the plugin's motion is not the camera's"
        );
        assert_eq!(ids(&[], true), [2, 5]);
        assert_eq!(
            ids(&[EventKind::Motion, EventKind::Tamper], true),
            [1, 2, 4, 5]
        );
        assert!(ids(&[], false).is_empty());
    }
}
