//! The audit log as CSV (`audit.export`), safe to open in a spreadsheet.

use super::AuditRecord;

/// The header line's columns.
pub const HEADER: &[&str] = &[
    "id", "time_utc", "user", "source", "action", "target", "details", "result",
];

/// One CSV cell. A text a spreadsheet would run as a formula (it starts with
/// `=`, `+`, `-`, `@`, a tab or a carriage return) gets a leading `'`; a
/// cell with a comma, quote or line break is quoted, its quotes doubled.
pub fn cell(text: &str) -> String {
    let guarded = if text.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{text}")
    } else {
        text.to_owned()
    };
    if guarded.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

/// `ts_ms` as RFC 3339 in UTC, like `2026-12-09T10:15:00.250Z`.
pub fn utc_time(ts_ms: i64) -> String {
    let nanos = i128::from(ts_ms) * 1_000_000;
    time::OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .and_then(|at| {
            at.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| ts_ms.to_string())
}

/// Entries as CSV with a header line; lines end in CRLF.
pub fn to_csv(records: &[AuditRecord]) -> String {
    let mut out = String::with_capacity(64 + records.len() * 128);
    push_line(&mut out, HEADER.iter().map(|c| (*c).to_owned()));
    for record in records {
        push_line(
            &mut out,
            [
                record.id.to_string(),
                utc_time(record.ts_ms),
                record.actor.clone(),
                record.source.clone(),
                record.action.clone(),
                record.target.clone(),
                record.details.clone(),
                record.result.to_owned(),
            ]
            .into_iter(),
        );
    }
    out
}

fn push_line(out: &mut String, cells: impl Iterator<Item = String>) {
    for (index, text) in cells.enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&cell(&text));
    }
    out.push_str("\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(target: &str, details: &str) -> AuditRecord {
        AuditRecord {
            id: 7,
            ts_ms: 1_765_275_300_250,
            actor: "ann".into(),
            source: "192.0.2.10".into(),
            action: "camera_changed".into(),
            target: target.into(),
            details: details.into(),
            result: "ok",
        }
    }

    #[test]
    fn quotes_commas_quotes_and_newlines() {
        assert_eq!(cell("plain"), "plain");
        assert_eq!(cell("a,b"), "\"a,b\"");
        assert_eq!(cell("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(cell("two\nlines"), "\"two\nlines\"");
        assert_eq!(cell("cr\rhere"), "\"cr\rhere\"");
        let csv = to_csv(&[record("Gate, front", r#"{"old":"a","new":"b"}"#)]);
        assert_eq!(
            csv,
            "id,time_utc,user,source,action,target,details,result\r\n\
             7,2025-12-09T10:15:00.25Z,ann,192.0.2.10,camera_changed,\"Gate, front\",\
             \"{\"\"old\"\":\"\"a\"\",\"\"new\"\":\"\"b\"\"}\",ok\r\n"
        );
    }

    #[test]
    fn cells_that_start_a_formula_get_an_apostrophe() {
        assert_eq!(cell("=HYPERLINK(\"x\")"), "\"'=HYPERLINK(\"\"x\"\")\"");
        assert_eq!(cell("+1"), "'+1");
        assert_eq!(cell("-1+2"), "'-1+2");
        assert_eq!(cell("@SUM(A1)"), "'@SUM(A1)");
        assert_eq!(cell("\tx"), "'\tx");
        assert_eq!(cell("\rx"), "\"'\rx\"");
        assert_eq!(cell("a=b"), "a=b", "only a leading sign counts");
        let csv = to_csv(&[record("=cmd|' /C calc'!A0", "")]);
        assert!(csv.contains(",'=cmd|' /C calc'!A0,"), "{csv}");
    }

    #[test]
    fn times_are_utc() {
        assert_eq!(utc_time(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_time(1_500), "1970-01-01T00:00:01.5Z");
    }
}
