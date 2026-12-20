use std::{collections::BTreeMap, error::Error, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params, types::Type};
use rust_decimal::Decimal;
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::model::{
    Assignment, CourseSnapshot, Coverage, DEMO_INSTANCE, DEMO_STUDENT, DueDateClaim, Fixture,
    GradingPolicy, Group, ObservedAssignment, Snapshot, Submission,
};

const SCHEMA_VERSION: i64 = 1;

pub fn read_only(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("could not open the demo database; run sync-fixture first")?;
    db.busy_timeout(Duration::from_secs(5))?;
    ensure!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? == SCHEMA_VERSION,
        "unsupported database schema; use a demo database created by this binary"
    );
    Ok(db)
}

pub fn sync(path: &Path, fixture: &Fixture) -> Result<bool> {
    let mut db = Connection::open(path).context("could not open the database for fixture import")?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "foreign_keys", true)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    match version {
        0 => {
            tx.execute_batch(include_str!("../migrations/001_init.sql"))?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        SCHEMA_VERSION => {}
        _ => bail!("unsupported database schema version"),
    }

    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(fixture)?));
    let existing: Option<String> = tx.query_row(
        "SELECT fixture_digest FROM snapshots WHERE id = ?1",
        [&fixture.snapshot_id],
        |row| row.get(0),
    ).optional()?;
    if let Some(existing) = existing {
        ensure!(existing == digest, "snapshot ID already exists with different data");
        tx.commit()?;
        return Ok(false);
    }

    tx.execute(
        "INSERT INTO snapshots (id, instance_id, student_id, captured_ms, fixture_digest)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![fixture.snapshot_id, fixture.instance_id, fixture.student_id,
            fixture.captured_at.timestamp_millis(), digest],
    )?;
    for course in &fixture.courses {
        let snap = &fixture.snapshot_id;
        let id = &course.id;
        tx.execute("INSERT INTO courses VALUES (?1, ?2, ?3)", params![snap, id, course.title])?;
        tx.execute(
            "INSERT INTO coverage VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![snap, id, course.coverage.assignments_complete, course.coverage.grading_complete,
                course.coverage.rubric_accessible, course.coverage.note],
        )?;
        tx.execute(
            "INSERT INTO grading_policies VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![snap, id, enum_code(course.policy.model)?, course.policy.rounding_places,
                serde_json::to_string(&course.policy.unsupported_rules)?, course.policy.source_label],
        )?;
        for (letter, percentage) in &course.policy.letter_cutoffs {
            tx.execute("INSERT INTO letter_cutoffs VALUES (?1, ?2, ?3, ?4)",
                params![snap, id, letter, percentage.to_string()])?;
        }
        for group in &course.groups {
            tx.execute("INSERT INTO assignment_groups VALUES (?1, ?2, ?3, ?4, ?5)",
                params![snap, id, group.id, group.title, decimal_text(group.weight_percent)])?;
        }
        for item in &course.assignments {
            tx.execute(
                "INSERT INTO assignments VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![snap, id, item.id, item.group_id, item.title, decimal_text(item.points_possible),
                    item.effective_due_at.map(|due| due.to_rfc3339()), enum_code(item.availability)?,
                    item.counts_toward_grade],
            )?;
            tx.execute("INSERT INTO submissions VALUES (?1, ?2, ?3, ?4, ?5)",
                params![snap, id, item.id, enum_code(item.submission.state)?,
                    decimal_text(item.submission.posted_score)])?;
            for claim in &item.due_date_claims {
                tx.execute("INSERT INTO due_date_claims VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![snap, id, item.id, enum_code(claim.kind)?, claim.due_at.to_rfc3339(),
                        claim.source_label, claim.excerpt])?;
            }
        }
    }
    tx.commit()?;
    Ok(true)
}

pub fn load_course(
    db: &Connection,
    course_id: &str,
    snapshot_id: Option<&str>,
) -> Result<Option<CourseSnapshot>> {
    let selected = db.query_row(
        "SELECT s.id, s.captured_ms, c.title FROM snapshots s
         JOIN courses c ON c.snapshot_id = s.id
         WHERE s.instance_id = ?1 AND s.student_id = ?2 AND c.id = ?3
           AND (?4 IS NULL OR s.id = ?4)
         ORDER BY s.captured_ms DESC LIMIT 1",
        params![DEMO_INSTANCE, DEMO_STUDENT, course_id, snapshot_id],
        |row| Ok((read_snapshot(row)?, row.get::<_, String>(2)?)),
    ).optional()?;
    let Some((snapshot, title)) = selected else {
        return Ok(None);
    };
    let key = params![snapshot.id, course_id];
    let coverage = db.query_row(
        "SELECT assignments_complete, grading_complete, rubric_accessible, note
         FROM coverage WHERE snapshot_id = ?1 AND course_id = ?2",
        key,
        |row| Ok(Coverage {
            assignments_complete: row.get(0)?,
            grading_complete: row.get(1)?,
            rubric_accessible: row.get(2)?,
            note: row.get(3)?,
        }),
    )?;
    let letter_cutoffs = db.prepare(
        "SELECT letter, percentage FROM letter_cutoffs WHERE snapshot_id = ?1 AND course_id = ?2",
    )?.query_map(key, |row| Ok((row.get(0)?, parse_text(row, 1)?)))?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    let policy = db.query_row(
        "SELECT model, rounding_places, unsupported_rules, source_label FROM grading_policies
         WHERE snapshot_id = ?1 AND course_id = ?2",
        key,
        |row| Ok(GradingPolicy {
            model: decode_enum(row, 0)?,
            rounding_places: row.get(1)?,
            unsupported_rules: serde_json::from_str(&row.get::<_, String>(2)?)
                .map_err(|error| conversion(2, error))?,
            source_label: row.get(3)?,
            letter_cutoffs,
        }),
    )?;
    let groups = db.prepare(
        "SELECT id, title, weight_percent FROM assignment_groups
         WHERE snapshot_id = ?1 AND course_id = ?2 ORDER BY id",
    )?.query_map(key, |row| Ok(Group {
        id: row.get(0)?,
        title: row.get(1)?,
        weight_percent: parse_optional_text(row, 2)?,
    }))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut observations = BTreeMap::new();
    for assignment in load_assignments(db, course_id, &snapshot.id)? {
        observations.insert(assignment.id.clone(), ObservedAssignment {
            assignment,
            observed_in: snapshot.clone(),
        });
    }
    if !coverage.assignments_complete {
        // An incomplete scan cannot erase earlier observations. Stop at the last complete scan
        // so assignments removed by that scan cannot reappear.
        let mut statement = db.prepare(
            "SELECT s.id, s.captured_ms, v.assignments_complete FROM snapshots s
             JOIN coverage v ON v.snapshot_id = s.id
             WHERE s.instance_id = ?1 AND s.student_id = ?2 AND v.course_id = ?3
               AND s.captured_ms < ?4 ORDER BY s.captured_ms DESC",
        )?;
        let history = statement.query_map(
            params![DEMO_INSTANCE, DEMO_STUDENT, course_id, snapshot.captured_at.timestamp_millis()],
            |row| Ok((read_snapshot(row)?, row.get::<_, bool>(2)?)),
        )?;
        for entry in history {
            let (prior, complete) = entry?;
            for assignment in load_assignments(db, course_id, &prior.id)? {
                observations.entry(assignment.id.clone()).or_insert_with(|| ObservedAssignment {
                    assignment,
                    observed_in: prior.clone(),
                });
            }
            if complete {
                break;
            }
        }
    }
    Ok(Some(CourseSnapshot {
        snapshot,
        course_id: course_id.to_owned(),
        title,
        coverage,
        policy,
        groups,
        assignments: observations.into_values().collect(),
    }))
}

fn load_assignments(db: &Connection, course_id: &str, snap_id: &str) -> Result<Vec<Assignment>> {
    let key = params![snap_id, course_id];
    let mut claims: BTreeMap<String, Vec<DueDateClaim>> = BTreeMap::new();
    let mut statement = db.prepare(
        "SELECT assignment_id, kind, due_at, source_label, excerpt FROM due_date_claims
         WHERE snapshot_id = ?1 AND course_id = ?2 ORDER BY assignment_id, kind",
    )?;
    for entry in statement.query_map(key, |row| Ok((row.get(0)?, DueDateClaim {
        kind: decode_enum(row, 1)?,
        due_at: parse_text(row, 2)?,
        source_label: row.get(3)?,
        excerpt: row.get(4)?,
    })))? {
        let (id, claim) = entry?;
        claims.entry(id).or_default().push(claim);
    }
    let assignments = db.prepare(
        "SELECT a.id, a.group_id, a.title, a.points_possible, a.effective_due_at, a.availability,
                a.counts_toward_grade, s.state, s.posted_score
         FROM assignments a JOIN submissions s
           ON s.snapshot_id = a.snapshot_id AND s.course_id = a.course_id AND s.assignment_id = a.id
         WHERE a.snapshot_id = ?1 AND a.course_id = ?2 ORDER BY a.id",
    )?.query_map(key, |row| {
        let id = row.get(0)?;
        Ok(Assignment {
            due_date_claims: claims.remove(&id).unwrap_or_default(),
            id,
            group_id: row.get(1)?,
            title: row.get(2)?,
            points_possible: parse_optional_text(row, 3)?,
            effective_due_at: parse_optional_text(row, 4)?,
            availability: decode_enum(row, 5)?,
            counts_toward_grade: row.get(6)?,
            submission: Submission { state: decode_enum(row, 7)?, posted_score: parse_optional_text(row, 8)? },
        })
    })?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(assignments)
}

fn read_snapshot(row: &Row<'_>) -> rusqlite::Result<Snapshot> {
    let millis = row.get(1)?;
    let captured_at = DateTime::<Utc>::from_timestamp_millis(millis)
        .ok_or(rusqlite::Error::IntegralValueOutOfRange(1, millis))?;
    Ok(Snapshot { id: row.get(0)?, captured_at })
}

fn decimal_text(value: Option<Decimal>) -> Option<String> {
    value.map(|decimal| decimal.to_string())
}

fn enum_code(value: impl Serialize) -> Result<String> {
    let serde_json::Value::String(code) = serde_json::to_value(value)? else {
        bail!("expected a string enum");
    };
    Ok(code)
}

fn decode_enum<T: DeserializeOwned>(row: &Row<'_>, column: usize) -> rusqlite::Result<T> {
    let value = serde_json::Value::String(row.get(column)?);
    serde_json::from_value(value).map_err(|error| conversion(column, error))
}

fn parse_text<T: std::str::FromStr>(row: &Row<'_>, column: usize) -> rusqlite::Result<T>
where T::Err: Error + Send + Sync + 'static {
    row.get::<_, String>(column)?.parse().map_err(|error| conversion(column, error))
}

fn parse_optional_text<T: std::str::FromStr>(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<T>>
where T::Err: Error + Send + Sync + 'static {
    row.get::<_, Option<String>>(column)?.map(|value| value.parse()
        .map_err(|error| conversion(column, error))).transpose()
}

fn conversion(column: usize, error: impl Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(error))
}
