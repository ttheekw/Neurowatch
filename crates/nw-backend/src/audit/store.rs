//! The `audit_log` table (schema v13). Entries are only ever inserted;
//! [`prune`] is the one delete, and the database refuses every UPDATE.

use rusqlite::{params, Connection};

use super::{AuditRecord, NewEntry};

/// Which entries `audit.list` and `audit.export` return.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Entries at or after this time (Unix ms).
    pub from_ms: Option<i64>,
    /// Entries at or before this time (Unix ms).
    pub to_ms: Option<i64>,
    /// This user only (case-insensitive).
    pub actor: Option<String>,
    /// This action code only.
    pub action: Option<String>,
    /// Literal, case-insensitive text in the target or details.
    pub text: Option<String>,
    /// Paging: only entries older than this one (newest first).
    pub before_id: Option<i64>,
    pub limit: u32,
}

const COLUMNS: &str = "id, ts, actor, source, action, target, details, ok";

/// Store an entry; its new id.
pub fn insert(conn: &Connection, entry: &NewEntry) -> rusqlite::Result<i64> {
    conn.prepare_cached(
        "INSERT INTO audit_log (ts, actor, source, action, target, details, ok)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        entry.at_ms,
        entry.actor,
        entry.source,
        entry.action.code(),
        entry.target,
        details_text(&entry.details),
        entry.ok,
    ])?;
    Ok(conn.last_insert_rowid())
}

/// Details as stored: a JSON object or array as JSON, plain text as it is,
/// nothing as empty.
fn details_text(details: &serde_json::Value) -> String {
    match details {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AuditRecord> {
    Ok(AuditRecord {
        id: row.get(0)?,
        ts_ms: row.get(1)?,
        actor: row.get(2)?,
        source: row.get(3)?,
        action: row.get(4)?,
        target: row.get(5)?,
        details: row.get(6)?,
        result: if row.get::<_, bool>(7)? {
            "ok"
        } else {
            "failed"
        },
    })
}

/// Newest first.
pub fn list(conn: &Connection, filter: &Filter) -> rusqlite::Result<Vec<AuditRecord>> {
    let mut clauses: Vec<String> = Vec::new();
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    let mut bind = |value: rusqlite::types::Value| {
        values.push(value);
        format!("?{}", values.len())
    };
    if let Some(from) = filter.from_ms {
        let mark = bind(from.into());
        clauses.push(format!("ts >= {mark}"));
    }
    if let Some(to) = filter.to_ms {
        let mark = bind(to.into());
        clauses.push(format!("ts <= {mark}"));
    }
    if let Some(actor) = filter.actor.as_ref().filter(|a| !a.is_empty()) {
        let mark = bind(actor.clone().into());
        clauses.push(format!("actor = {mark} COLLATE NOCASE"));
    }
    if let Some(action) = filter.action.as_ref().filter(|a| !a.is_empty()) {
        let mark = bind(action.clone().into());
        clauses.push(format!("action = {mark}"));
    }
    if let Some(text) = filter.text.as_ref().filter(|t| !t.is_empty()) {
        // instr(), not LIKE: %, _ and quotes are ordinary search characters.
        let mark = bind(text.clone().into());
        clauses.push(format!(
            "instr(lower(target || ' ' || details), lower({mark})) > 0"
        ));
    }
    if let Some(before) = filter.before_id {
        let mark = bind(before.into());
        clauses.push(format!("id < {mark}"));
    }
    let limit = bind(i64::from(filter.limit.max(1)).into());
    let condition = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let mut statement = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM audit_log {condition} ORDER BY id DESC LIMIT {limit}"
    ))?;
    let rows = statement.query_map(rusqlite::params_from_iter(values), from_row)?;
    rows.collect()
}

/// Remove entries older than `before_ms`, then the oldest beyond the newest
/// `max_entries`; how many were removed.
pub fn prune(conn: &Connection, before_ms: i64, max_entries: i64) -> rusqlite::Result<usize> {
    let old = conn.execute("DELETE FROM audit_log WHERE ts < ?1", [before_ms])?;
    let over = conn.execute(
        "DELETE FROM audit_log WHERE id <= \
         (SELECT id FROM audit_log ORDER BY id DESC LIMIT 1 OFFSET ?1)",
        [max_entries.max(0)],
    )?;
    Ok(old + over)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::{Action, Caller};
    use serde_json::json;

    fn db() -> Connection {
        crate::db::connection::open_in_memory().unwrap()
    }

    fn entry(at_ms: i64, actor: &str, action: Action, target: &str) -> NewEntry {
        NewEntry {
            at_ms,
            actor: actor.into(),
            source: String::new(),
            action,
            target: target.into(),
            details: json!({"note": format!("{target} details")}),
            ok: true,
        }
    }

    fn all(conn: &Connection) -> Vec<AuditRecord> {
        list(
            conn,
            &Filter {
                limit: 1000,
                ..Filter::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn ids_increase_and_are_never_reused_after_pruning() {
        let conn = db();
        let first = insert(&conn, &entry(1, "ann", Action::SignInOk, "ann")).unwrap();
        let second = insert(&conn, &entry(2, "ann", Action::SignOut, "ann")).unwrap();
        assert!(second > first);
        // Everything pruned: the next id still comes after the last one.
        assert_eq!(prune(&conn, i64::MAX, MAX).unwrap(), 2);
        let third = insert(&conn, &entry(3, "ann", Action::SignInOk, "ann")).unwrap();
        assert!(third > second, "{third} after {second}");
    }

    const MAX: i64 = 100_000;

    #[test]
    fn updates_are_refused_by_the_database() {
        let conn = db();
        let id = insert(&conn, &entry(1, "ann", Action::CameraRemoved, "Gate")).unwrap();
        let refused = conn.execute("UPDATE audit_log SET actor = 'bob' WHERE id = ?1", [id]);
        assert!(refused.is_err());
        assert_eq!(all(&conn)[0].actor, "ann");
    }

    #[test]
    fn prune_keeps_at_most_the_cap_and_drops_entries_past_retention() {
        let conn = db();
        for at in 1..=10 {
            insert(&conn, &entry(at * 1000, "ann", Action::SettingChanged, "k")).unwrap();
        }
        // Past retention: entries before 3 s go.
        assert_eq!(prune(&conn, 3000, MAX).unwrap(), 2);
        assert_eq!(all(&conn).len(), 8);
        // Over the cap: the newest 5 stay.
        assert_eq!(prune(&conn, 0, 5).unwrap(), 3);
        let kept: Vec<i64> = all(&conn).iter().map(|r| r.ts_ms).collect();
        assert_eq!(kept, vec![10_000, 9_000, 8_000, 7_000, 6_000]);
        assert_eq!(prune(&conn, 0, 5).unwrap(), 0, "nothing more to do");
    }

    #[test]
    fn list_filters_by_time_actor_action_and_text_and_pages_newest_first() {
        let conn = db();
        let caller = Caller {
            actor: "Ann".into(),
            source: "192.0.2.10".into(),
            label: None,
        };
        let mut camera = NewEntry::new(
            &caller,
            Action::CameraRemoved,
            "Front Gate",
            json!({"camera_id": "cam-1"}),
            true,
        );
        camera.at_ms = 5_000;
        insert(&conn, &camera).unwrap();
        insert(&conn, &entry(6_000, "bob", Action::SignInOk, "bob")).unwrap();
        let mut failed = entry(7_000, "unknown", Action::SignInFailed, "50%_off");
        failed.ok = false;
        insert(&conn, &failed).unwrap();

        let rows = all(&conn);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].action, "sign_in_failed");
        assert_eq!(rows[0].result, "failed");
        assert_eq!(rows[2].source, "192.0.2.10");
        assert_eq!(rows[2].details, r#"{"camera_id":"cam-1"}"#);

        let query = |filter: Filter| -> Vec<String> {
            list(
                &conn,
                &Filter {
                    limit: 10,
                    ..filter
                },
            )
            .unwrap()
            .into_iter()
            .map(|r| r.target)
            .collect()
        };
        assert_eq!(
            query(Filter {
                actor: Some("ANN".into()),
                ..Filter::default()
            }),
            ["Front Gate"]
        );
        assert_eq!(
            query(Filter {
                action: Some("sign_in_ok".into()),
                ..Filter::default()
            }),
            ["bob"]
        );
        assert_eq!(
            query(Filter {
                from_ms: Some(5_500),
                to_ms: Some(6_500),
                ..Filter::default()
            }),
            ["bob"]
        );
        // Text matches targets and details, case-insensitively and literally.
        assert_eq!(
            query(Filter {
                text: Some("CAM-1".into()),
                ..Filter::default()
            }),
            ["Front Gate"]
        );
        assert_eq!(
            query(Filter {
                text: Some("%_".into()),
                ..Filter::default()
            }),
            ["50%_off"]
        );
        // Paging: one at a time, newest first.
        let first = list(
            &conn,
            &Filter {
                limit: 1,
                ..Filter::default()
            },
        )
        .unwrap();
        let next = list(
            &conn,
            &Filter {
                limit: 1,
                before_id: Some(first[0].id),
                ..Filter::default()
            },
        )
        .unwrap();
        assert_eq!(next[0].target, "bob");
    }

    #[test]
    fn unknown_action_codes_from_a_newer_version_are_listed_as_they_are() {
        let conn = db();
        conn.execute(
            "INSERT INTO audit_log (ts, actor, action, ok) VALUES (1, 'ann', 'two_step_code_ok', 1)",
            [],
        )
        .unwrap();
        assert_eq!(all(&conn)[0].action, "two_step_code_ok");
    }
}
