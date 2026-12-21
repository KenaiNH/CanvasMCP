use std::{collections::BTreeMap, error::Error, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params, types::Type,
};
use rust_decimal::Decimal;
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::model::{
    Assignment, CanvasTotal, CourseSnapshot, Coverage, DueDateClaim, Fixture, GradeModel,
    GradingPolicy, Group, ObservedAssignment, Scope, Snapshot, Submission,
};

const FIXTURE_SCHEMA: i64 = 1;
const LIVE_SCHEMA: i64 = 2;
const BROWSER_SCHEMA: i64 = 3;
const TOTAL_SCHEMA: i64 = 4;
const DISPLAYED_GRADE_SCHEMA: i64 = 5;
const ASSIGNMENT_SCHEMA: i64 = 6;

pub fn read_only(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .context("could not open the snapshot database; import a snapshot first")?;
    db.busy_timeout(Duration::from_secs(5))?;
    ensure!(
        matches!(
            schema_version(&db)?,
            FIXTURE_SCHEMA
                | LIVE_SCHEMA
                | BROWSER_SCHEMA
                | TOTAL_SCHEMA
                | DISPLAYED_GRADE_SCHEMA
                | ASSIGNMENT_SCHEMA
        ),
        "unsupported snapshot database schema"
    );
    Ok(db)
}

pub fn ensure_browser_scope(db: &Connection, scope: &Scope<'_>) -> Result<()> {
    ensure!(
        schema_version(db)? >= BROWSER_SCHEMA && !scope.is_fixture(),
        "use the personal browser capture database"
    );
    ensure_scope(db, scope)
}

pub struct BrowserCourseGrade {
    pub snapshot: Snapshot,
    pub title: String,
    pub total: Option<CanvasTotal>,
    pub assignments_complete: bool,
    pub observed_grading_model: Option<GradeModel>,
}

#[derive(Serialize)]
pub struct BrowserCourseName {
    pub course_id: String,
    pub course_name: String,
}

pub fn list_browser_courses(db: &Connection, scope: &Scope<'_>) -> Result<Vec<BrowserCourseName>> {
    let mut query = db.prepare(
        "SELECT course_id, title FROM (
             SELECT v.course_id, c.title, row_number() OVER (
                 PARTITION BY v.course_id ORDER BY s.captured_ms DESC, s.id DESC
             ) AS rank
             FROM snapshots s JOIN coverage v ON v.snapshot_id = s.id
             JOIN courses c ON c.snapshot_id = v.snapshot_id AND c.id = v.course_id
             WHERE s.instance_id = ?1 AND s.student_id = ?2
               AND json_type(v.sources, '$.browser_grades') = 'object'
         ) WHERE rank = 1 ORDER BY title COLLATE NOCASE, course_id",
    )?;
    let courses = query.query_map(params![scope.instance_id, scope.student_id], |row| {
        Ok(BrowserCourseName {
            course_id: row.get(0)?,
            course_name: row.get(1)?,
        })
    })?;
    let mut courses = courses.collect::<rusqlite::Result<Vec<_>>>()?;
    for course in &mut courses {
        if fallback_course_title(&course.course_id, &course.course_name) {
            if let Some(title) = previous_course_title(db, scope, &course.course_id)? {
                course.course_name = title;
            }
        }
    }
    Ok(courses)
}

fn fallback_course_title(course_id: &str, title: &str) -> bool {
    title.eq_ignore_ascii_case(&format!("Canvas course {course_id}"))
}

fn previous_course_title(
    db: &Connection,
    scope: &Scope<'_>,
    course_id: &str,
) -> Result<Option<String>> {
    let mut query = db.prepare(
        "SELECT c.title FROM courses c
         JOIN snapshots s ON s.id = c.snapshot_id
         JOIN coverage v ON v.snapshot_id = s.id AND v.course_id = c.id
         WHERE s.instance_id = ?1 AND s.student_id = ?2 AND c.id = ?3
           AND json_type(v.sources, '$.browser_grades') = 'object'
         ORDER BY s.captured_ms DESC, s.id DESC",
    )?;
    let titles = query.query_map(params![scope.instance_id, scope.student_id, course_id], |row| {
        row.get::<_, String>(0)
    })?;
    for title in titles {
        let title = title?;
        if !fallback_course_title(course_id, &title) {
            return Ok(Some(title));
        }
    }
    Ok(None)
}

pub fn preserve_course_title(
    db: &Connection,
    scope: &Scope<'_>,
    course_id: &str,
    title: &str,
) -> Result<String> {
    if !fallback_course_title(course_id, title) {
        return Ok(title.to_owned());
    }
    Ok(previous_course_title(db, scope, course_id)?.unwrap_or_else(|| title.to_owned()))
}

pub fn load_browser_total(
    db: &Connection,
    scope: &Scope<'_>,
    course_id: &str,
) -> Result<Option<BrowserCourseGrade>> {
    let column = if schema_version(db)? >= TOTAL_SCHEMA {
        "v.canvas_total"
    } else {
        "NULL"
    };
    let row = db.query_row(
        &format!("SELECT s.id, s.captured_ms, c.title, {column}, v.assignments_complete,
                  CASE WHEN json_extract(v.sources, '$.browser_grading_rules.state') = 'visible_points_and_weighting'
                       THEN p.model END
         FROM snapshots s JOIN coverage v ON v.snapshot_id = s.id
         JOIN courses c ON c.snapshot_id = v.snapshot_id AND c.id = v.course_id
         JOIN grading_policies p ON p.snapshot_id = v.snapshot_id AND p.course_id = v.course_id
         WHERE s.instance_id = ?1 AND s.student_id = ?2 AND v.course_id = ?3
           AND json_type(v.sources, '$.browser_grades') = 'object'
         ORDER BY s.captured_ms DESC, s.id DESC LIMIT 1"),
        params![scope.instance_id, scope.student_id, course_id],
        |row| Ok((read_snapshot(row, scope)?, row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?, row.get(4)?,
            row.get::<_, Option<String>>(5)?)),
    ).optional()?;
    let Some((snapshot, title, total, assignments_complete, model)) = row else {
        return Ok(None);
    };
    let title = preserve_course_title(db, scope, course_id, &title)?;
    Ok(Some(BrowserCourseGrade {
        snapshot,
        title,
        total: total.as_deref().map(serde_json::from_str).transpose()?,
        assignments_complete,
        observed_grading_model: model
            .map(|value| serde_json::from_value(serde_json::Value::String(value)))
            .transpose()?,
    }))
}

pub fn sync(path: &Path, fixture: &Fixture) -> Result<bool> {
    let mut db =
        Connection::open(path).context("could not open the database for snapshot import")?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "foreign_keys", true)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version = schema_version(&tx)?;
    let scope = Scope {
        instance_id: &fixture.instance_id,
        student_id: &fixture.student_id,
    };
    let live = !scope.is_fixture();
    let browser_capture = fixture
        .courses
        .iter()
        .any(|course| course.coverage.sources.contains_key("browser_grades"));
    match version {
        0 => {
            tx.execute_batch(include_str!("../migrations/001_init.sql"))?;
            tx.pragma_update(None, "user_version", FIXTURE_SCHEMA)?;
        }
        FIXTURE_SCHEMA
        | LIVE_SCHEMA
        | BROWSER_SCHEMA
        | TOTAL_SCHEMA
        | DISPLAYED_GRADE_SCHEMA
        | ASSIGNMENT_SCHEMA => {}
        _ => bail!("unsupported database schema version"),
    }
    ensure_scope(&tx, &scope)?;
    ensure!(
        version < LIVE_SCHEMA || live,
        "use a separate database for the fixture demo"
    );
    if live && version < LIVE_SCHEMA {
        tx.execute_batch(include_str!("../migrations/002_source_coverage.sql"))?;
        tx.pragma_update(None, "user_version", LIVE_SCHEMA)?;
    }
    if browser_capture && version < BROWSER_SCHEMA {
        tx.execute_batch(include_str!("../migrations/003_display_due.sql"))?;
        tx.pragma_update(None, "user_version", BROWSER_SCHEMA)?;
    }
    if browser_capture && version < TOTAL_SCHEMA {
        tx.execute_batch(include_str!("../migrations/004_canvas_total.sql"))?;
        tx.pragma_update(None, "user_version", TOTAL_SCHEMA)?;
    }
    if browser_capture && version < DISPLAYED_GRADE_SCHEMA {
        tx.execute_batch(include_str!("../migrations/005_displayed_grade.sql"))?;
        tx.pragma_update(None, "user_version", DISPLAYED_GRADE_SCHEMA)?;
    }
    if browser_capture && schema_version(&tx)? < ASSIGNMENT_SCHEMA {
        tx.execute_batch(include_str!("../migrations/006_assignment_pages.sql"))?;
        tx.pragma_update(None, "user_version", ASSIGNMENT_SCHEMA)?;
    }

    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(fixture)?));
    let existing: Option<String> = tx
        .query_row(
            "SELECT fixture_digest FROM snapshots WHERE id = ?1",
            [&fixture.snapshot_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        ensure!(
            existing == digest,
            "snapshot ID already exists with different data"
        );
        tx.commit()?;
        return Ok(false);
    }

    tx.execute(
        "INSERT INTO snapshots (id, instance_id, student_id, captured_ms, fixture_digest)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            fixture.snapshot_id,
            fixture.instance_id,
            fixture.student_id,
            fixture.captured_at.timestamp_millis(),
            digest
        ],
    )?;
    for course in &fixture.courses {
        let snap = &fixture.snapshot_id;
        let id = &course.id;
        tx.execute(
            "INSERT INTO courses VALUES (?1, ?2, ?3)",
            params![snap, id, course.title],
        )?;
        tx.execute(
            "INSERT INTO coverage (snapshot_id, course_id, assignments_complete, grading_complete, rubric_accessible, note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![snap, id, course.coverage.assignments_complete, course.coverage.grading_complete,
                course.coverage.rubric_accessible, course.coverage.note],
        )?;
        if live {
            tx.execute(
                "UPDATE coverage SET sources = ?3 WHERE snapshot_id = ?1 AND course_id = ?2",
                params![snap, id, serde_json::to_string(&course.coverage.sources)?],
            )?;
        }
        if let Some(total) = &course.coverage.canvas_total {
            tx.execute(
                "UPDATE coverage SET canvas_total = ?3 WHERE snapshot_id = ?1 AND course_id = ?2",
                params![snap, id, serde_json::to_string(total)?],
            )?;
        }
        tx.execute(
            "INSERT INTO grading_policies VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                snap,
                id,
                enum_code(course.policy.model)?,
                course.policy.rounding_places,
                serde_json::to_string(&course.policy.unsupported_rules)?,
                course.policy.source_label
            ],
        )?;
        for (letter, percentage) in &course.policy.letter_cutoffs {
            tx.execute(
                "INSERT INTO letter_cutoffs VALUES (?1, ?2, ?3, ?4)",
                params![snap, id, letter, percentage.to_string()],
            )?;
        }
        for group in &course.groups {
            tx.execute(
                "INSERT INTO assignment_groups VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    snap,
                    id,
                    group.id,
                    group.title,
                    decimal_text(group.weight_percent)
                ],
            )?;
        }
        for item in &course.assignments {
            tx.execute(
                "INSERT INTO assignments (snapshot_id, course_id, id, group_id, title, points_possible,
                   effective_due_at, availability, counts_toward_grade) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![snap, id, item.id, item.group_id, item.title, decimal_text(item.points_possible),
                    item.effective_due_at.map(|due| due.to_rfc3339()), enum_code(item.availability)?,
                    item.counts_toward_grade],
            )?;
            if let Some(text) = &item.display_due_text {
                tx.execute(
                    "UPDATE assignments SET display_due_text = ?4
                    WHERE snapshot_id = ?1 AND course_id = ?2 AND id = ?3",
                    params![snap, id, item.id, text],
                )?;
            }
            tx.execute("INSERT INTO submissions (snapshot_id, course_id, assignment_id, state, posted_score)
                    VALUES (?1, ?2, ?3, ?4, ?5)",
                params![snap, id, item.id, enum_code(item.submission.state)?,
                    decimal_text(item.submission.posted_score)])?;
            if let Some(grade) = &item.submission.displayed_grade {
                tx.execute(
                    "UPDATE submissions SET displayed_grade = ?4
                    WHERE snapshot_id = ?1 AND course_id = ?2 AND assignment_id = ?3",
                    params![snap, id, item.id, grade],
                )?;
            }
            for claim in &item.due_date_claims {
                tx.execute(
                    "INSERT INTO due_date_claims VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        snap,
                        id,
                        item.id,
                        enum_code(claim.kind)?,
                        claim.due_at.to_rfc3339(),
                        claim.source_label,
                        claim.excerpt
                    ],
                )?;
            }
        }
    }
    tx.commit()?;
    Ok(true)
}

pub fn load_course(
    db: &Connection,
    scope: &Scope<'_>,
    course_id: &str,
    snapshot_id: Option<&str>,
) -> Result<Option<CourseSnapshot>> {
    let selected = db
        .query_row(
            "SELECT s.id, s.captured_ms, c.title FROM snapshots s
         JOIN courses c ON c.snapshot_id = s.id
         WHERE s.instance_id = ?1 AND s.student_id = ?2 AND c.id = ?3
           AND (?4 IS NULL OR s.id = ?4)
         ORDER BY s.captured_ms DESC LIMIT 1",
            params![scope.instance_id, scope.student_id, course_id, snapshot_id],
            |row| Ok((read_snapshot(row, scope)?, row.get::<_, String>(2)?)),
        )
        .optional()?;
    let Some((snapshot, title)) = selected else {
        return Ok(None);
    };
    let key = params![snapshot.id, course_id];
    let mut coverage = db.query_row(
        "SELECT assignments_complete, grading_complete, rubric_accessible, note
         FROM coverage WHERE snapshot_id = ?1 AND course_id = ?2",
        key,
        |row| {
            Ok(Coverage {
                assignments_complete: row.get(0)?,
                grading_complete: row.get(1)?,
                rubric_accessible: row.get(2)?,
                note: row.get(3)?,
                sources: BTreeMap::new(),
                canvas_total: None,
            })
        },
    )?;
    if !scope.is_fixture() {
        let sources: String = db.query_row(
            "SELECT sources FROM coverage WHERE snapshot_id = ?1 AND course_id = ?2",
            key,
            |row| row.get(0),
        )?;
        coverage.sources = serde_json::from_str(&sources)?;
    }
    if schema_version(db)? >= TOTAL_SCHEMA {
        let data: Option<String> = db.query_row(
            "SELECT canvas_total FROM coverage WHERE snapshot_id = ?1 AND course_id = ?2",
            key,
            |row| row.get(0),
        )?;
        coverage.canvas_total = data.as_deref().map(serde_json::from_str).transpose()?;
    }
    let last_complete =
        if !scope.is_fixture() && (!coverage.assignments_complete || !coverage.grading_complete) {
            db.query_row(
            "SELECT s.id, s.captured_ms FROM snapshots s JOIN coverage v ON v.snapshot_id = s.id
             WHERE s.instance_id = ?1 AND s.student_id = ?2 AND v.course_id = ?3
               AND s.captured_ms < ?4 AND v.assignments_complete AND v.grading_complete
             ORDER BY s.captured_ms DESC LIMIT 1",
            params![
                scope.instance_id,
                scope.student_id,
                course_id,
                snapshot.captured_at.timestamp_millis()
            ],
            |row| read_snapshot(row, scope),
        )
        .optional()?
        } else {
            None
        };
    let letter_cutoffs = db.prepare(
        "SELECT letter, percentage FROM letter_cutoffs WHERE snapshot_id = ?1 AND course_id = ?2",
    )?.query_map(key, |row| Ok((row.get(0)?, parse_text(row, 1)?)))?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    let policy = db.query_row(
        "SELECT model, rounding_places, unsupported_rules, source_label FROM grading_policies
         WHERE snapshot_id = ?1 AND course_id = ?2",
        key,
        |row| {
            Ok(GradingPolicy {
                model: decode_enum(row, 0)?,
                rounding_places: row.get(1)?,
                unsupported_rules: serde_json::from_str(&row.get::<_, String>(2)?)
                    .map_err(|error| conversion(2, error))?,
                source_label: row.get(3)?,
                letter_cutoffs,
            })
        },
    )?;
    let groups = load_groups(db, course_id, &snapshot.id)?;
    let mut observations = BTreeMap::new();
    for assignment in load_assignments(db, course_id, &snapshot.id)? {
        observations.insert(
            assignment.id.clone(),
            ObservedAssignment {
                assignment,
                observed_in: snapshot.clone(),
            },
        );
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
            params![
                scope.instance_id,
                scope.student_id,
                course_id,
                snapshot.captured_at.timestamp_millis()
            ],
            |row| Ok((read_snapshot(row, scope)?, row.get::<_, bool>(2)?)),
        )?;
        for entry in history {
            let (prior, complete) = entry?;
            for assignment in load_assignments(db, course_id, &prior.id)? {
                observations
                    .entry(assignment.id.clone())
                    .or_insert_with(|| ObservedAssignment {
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
        last_complete,
    }))
}

pub fn load_groups(db: &Connection, course_id: &str, snap_id: &str) -> Result<Vec<Group>> {
    let mut query = db.prepare(
        "SELECT id, title, weight_percent FROM assignment_groups
         WHERE snapshot_id = ?1 AND course_id = ?2 ORDER BY id",
    )?;
    let groups = query.query_map(params![snap_id, course_id], |row| {
        Ok(Group {
            id: row.get(0)?,
            title: row.get(1)?,
            weight_percent: parse_optional_text(row, 2)?,
        })
    })?;
    Ok(groups.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn load_assignments(
    db: &Connection,
    course_id: &str,
    snap_id: &str,
) -> Result<Vec<Assignment>> {
    let key = params![snap_id, course_id];
    let schema = schema_version(db)?;
    let display_due = if schema >= BROWSER_SCHEMA {
        "a.display_due_text"
    } else {
        "NULL"
    };
    let displayed_grade = if schema >= DISPLAYED_GRADE_SCHEMA {
        "s.displayed_grade"
    } else {
        "NULL"
    };
    let mut claims: BTreeMap<String, Vec<DueDateClaim>> = BTreeMap::new();
    let mut statement = db.prepare(
        "SELECT assignment_id, kind, due_at, source_label, excerpt FROM due_date_claims
         WHERE snapshot_id = ?1 AND course_id = ?2 ORDER BY assignment_id, kind",
    )?;
    for entry in statement.query_map(key, |row| {
        Ok((
            row.get(0)?,
            DueDateClaim {
                kind: decode_enum(row, 1)?,
                due_at: parse_text(row, 2)?,
                source_label: row.get(3)?,
                excerpt: row.get(4)?,
            },
        ))
    })? {
        let (id, claim) = entry?;
        claims.entry(id).or_default().push(claim);
    }
    let assignments = db.prepare(
        &format!("SELECT a.id, a.group_id, a.title, a.points_possible, a.effective_due_at, a.availability,
                a.counts_toward_grade, s.state, s.posted_score, {display_due}, {displayed_grade}
         FROM assignments a JOIN submissions s
           ON s.snapshot_id = a.snapshot_id AND s.course_id = a.course_id AND s.assignment_id = a.id
         WHERE a.snapshot_id = ?1 AND a.course_id = ?2 ORDER BY a.id"),
    )?.query_map(key, |row| {
        let id = row.get(0)?;
        Ok(Assignment {
            due_date_claims: claims.remove(&id).unwrap_or_default(),
            id,
            group_id: row.get(1)?,
            title: row.get(2)?,
            points_possible: parse_optional_text(row, 3)?,
            effective_due_at: parse_optional_text(row, 4)?,
            display_due_text: row.get(9)?,
            availability: decode_enum(row, 5)?,
            counts_toward_grade: row.get(6)?,
            submission: Submission {
                state: decode_enum(row, 7)?, posted_score: parse_optional_text(row, 8)?, displayed_grade: row.get(10)?,
            },
        })
    })?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(assignments)
}

fn read_snapshot(row: &Row<'_>, scope: &Scope<'_>) -> rusqlite::Result<Snapshot> {
    let millis = row.get(1)?;
    let captured_at = DateTime::<Utc>::from_timestamp_millis(millis)
        .ok_or(rusqlite::Error::IntegralValueOutOfRange(1, millis))?;
    Ok(Snapshot {
        id: row.get(0)?,
        captured_at,
        canvas_origin: (!scope.is_fixture()).then(|| scope.instance_id.to_owned()),
    })
}

pub fn ensure_scope(db: &Connection, scope: &Scope<'_>) -> Result<()> {
    let other_scope = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM snapshots WHERE instance_id != ?1 OR student_id != ?2)",
        params![scope.instance_id, scope.student_id],
        |row| row.get::<_, bool>(0),
    )?;
    ensure!(
        !other_scope,
        "the database belongs to a different snapshot profile; use a separate database"
    );
    Ok(())
}

fn schema_version(db: &Connection) -> rusqlite::Result<i64> {
    db.pragma_query_value(None, "user_version", |row| row.get(0))
}

pub fn open_browser_writable(path: &Path) -> Result<Connection> {
    let db = Connection::open(path).context("could not open the browser capture database")?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "foreign_keys", true)?;
    migrate_assignment_pages(&db)?;
    Ok(db)
}

fn migrate_assignment_pages(db: &Connection) -> Result<()> {
    let version = schema_version(db)?;
    if version == 0 {
        return Ok(());
    }
    ensure!(
        matches!(
            version,
            BROWSER_SCHEMA | TOTAL_SCHEMA | DISPLAYED_GRADE_SCHEMA | ASSIGNMENT_SCHEMA
        ),
        "use the personal browser capture database"
    );
    if version < TOTAL_SCHEMA {
        db.execute_batch(include_str!("../migrations/004_canvas_total.sql"))?;
        db.pragma_update(None, "user_version", TOTAL_SCHEMA)?;
    }
    if schema_version(db)? < DISPLAYED_GRADE_SCHEMA {
        db.execute_batch(include_str!("../migrations/005_displayed_grade.sql"))?;
        db.pragma_update(None, "user_version", DISPLAYED_GRADE_SCHEMA)?;
    }
    if schema_version(db)? < ASSIGNMENT_SCHEMA {
        db.execute_batch(include_str!("../migrations/006_assignment_pages.sql"))?;
        db.pragma_update(None, "user_version", ASSIGNMENT_SCHEMA)?;
    }
    Ok(())
}

pub fn save_assignment_page(
    path: &Path,
    scope: &Scope<'_>,
    course_id: &str,
    assignment_id: &str,
    captured_at: DateTime<Utc>,
    payload: &serde_json::Value,
) -> Result<()> {
    let db = open_browser_writable(path)?;
    ensure_browser_scope(&db, scope)?;
    db.execute(
        "INSERT INTO assignment_pages (instance_id, student_id, course_id, assignment_id, captured_ms, payload)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(instance_id, student_id, course_id, assignment_id)
         DO UPDATE SET captured_ms = excluded.captured_ms, payload = excluded.payload",
        params![scope.instance_id, scope.student_id, course_id, assignment_id, captured_at.timestamp_millis(), payload.to_string()],
    )?;
    Ok(())
}

pub fn load_assignment_page(
    db: &Connection,
    scope: &Scope<'_>,
    course_id: &str,
    assignment_id: &str,
) -> Result<Option<(DateTime<Utc>, serde_json::Value)>> {
    if schema_version(db)? < ASSIGNMENT_SCHEMA {
        return Ok(None);
    }
    let row = db
        .query_row(
            "SELECT captured_ms, payload FROM assignment_pages
         WHERE instance_id = ?1 AND student_id = ?2 AND course_id = ?3 AND assignment_id = ?4",
            params![
                scope.instance_id,
                scope.student_id,
                course_id,
                assignment_id
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((millis, payload)) = row else {
        return Ok(None);
    };
    let captured_at = DateTime::<Utc>::from_timestamp_millis(millis)
        .context("invalid assignment capture time")?;
    Ok(Some((captured_at, serde_json::from_str(&payload)?)))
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
where
    T::Err: Error + Send + Sync + 'static,
{
    row.get::<_, String>(column)?
        .parse()
        .map_err(|error| conversion(column, error))
}

fn parse_optional_text<T: std::str::FromStr>(
    row: &Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<T>>
where
    T::Err: Error + Send + Sync + 'static,
{
    row.get::<_, Option<String>>(column)?
        .map(|value| value.parse().map_err(|error| conversion(column, error)))
        .transpose()
}

fn conversion(column: usize, error: impl Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SourceCoverage;

    #[test]
    fn keep_live_and_fixture_profiles_isolated_and_preserve_stale_provenance() {
        let temp = tempfile::tempdir().unwrap();
        let demo_path = temp.path().join("demo.sqlite");
        let live_path = temp.path().join("canvas.sqlite");
        let fixture: Fixture =
            serde_json::from_str(include_str!("../fixtures/snapshot-1.json")).unwrap();
        assert!(sync(&demo_path, &fixture).unwrap());
        let mut live: Fixture =
            serde_json::from_str(include_str!("../fixtures/snapshot-1.json")).unwrap();
        live.instance_id = "https://canvas.example".into();
        live.student_id = "42".into();
        live.snapshot_id = "canvas-first".into();
        live.courses.retain(|course| course.id == "points-demo");
        assert!(sync(&demo_path, &live).is_err());
        assert!(sync(&live_path, &live).unwrap());
        assert!(sync(&live_path, &fixture).is_err());
        live.snapshot_id = "canvas-incomplete".into();
        live.captured_at += chrono::TimeDelta::minutes(5);
        live.courses[0].assignments.clear();
        live.courses[0].coverage.assignments_complete = false;
        live.courses[0].coverage.sources.insert(
            "assignments".into(),
            SourceCoverage {
                state: "transient_failure".into(),
                records: Some(0),
                user_confirmed: false,
            },
        );
        assert!(sync(&live_path, &live).unwrap());
        let db = read_only(&live_path).unwrap();
        let scope = Scope {
            instance_id: &live.instance_id,
            student_id: &live.student_id,
        };
        assert!(ensure_scope(&db, &Scope::fixture()).is_err());
        let course = load_course(&db, &scope, "points-demo", None)
            .unwrap()
            .unwrap();
        assert!(!course.coverage.assignments_complete);
        assert_eq!(
            course.coverage.sources["assignments"].state,
            "transient_failure"
        );
        assert_eq!(
            course
                .last_complete
                .as_ref()
                .map(|snapshot| snapshot.id.as_str()),
            Some("canvas-first")
        );
        assert_eq!(course.assignments.len(), 3);
        assert!(
            course
                .assignments
                .iter()
                .all(|item| item.observed_in.id == "canvas-first")
        );
        let old = &course.assignments[0];
        assert!(
            old.observed_in
                .source(
                    "points-demo",
                    "assignment",
                    &old.assignment.id,
                    String::new()
                )
                .url
                .unwrap()
                .starts_with("https://canvas.example/courses/points-demo/assignments/")
        );
    }

    #[test]
    fn browser_course_lookup_keeps_the_last_real_title() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("browser.sqlite");
        let mut snapshot: Fixture =
            serde_json::from_str(include_str!("../fixtures/snapshot-1.json")).unwrap();
        snapshot.instance_id = "https://canvas.example".into();
        snapshot.student_id = "42".into();
        snapshot.courses.truncate(1);
        snapshot.courses[0].id = "260798".into();
        snapshot.courses[0].title = "AI311".into();
        let records = snapshot.courses[0].assignments.len();
        snapshot.courses[0].coverage.sources.insert(
            "browser_grades".into(),
            SourceCoverage {
                state: "visible_rows".into(),
                records: Some(records),
                user_confirmed: false,
            },
        );
        snapshot.snapshot_id = "browser-named".into();
        assert!(sync(&path, &snapshot).unwrap());
        snapshot.snapshot_id = "browser-fallback".into();
        snapshot.captured_at += chrono::TimeDelta::minutes(1);
        snapshot.courses[0].title = "Canvas course 260798".into();
        assert!(sync(&path, &snapshot).unwrap());
        let db = read_only(&path).unwrap();
        let scope = Scope {
            instance_id: &snapshot.instance_id,
            student_id: &snapshot.student_id,
        };
        let courses = list_browser_courses(&db, &scope).unwrap();
        assert_eq!(courses[0].course_name, "AI311");
        assert_eq!(
            load_browser_total(&db, &scope, "260798")
                .unwrap()
                .unwrap()
                .title,
            "AI311"
        );
    }
}
