use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use chrono_tz::Tz;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    canvas,
    model::{
        Assignment, Availability, CanvasTotal, Coverage, Fixture, FixtureCourse, GradeModel,
        GradingPolicy, Group, SourceCoverage, Submission, SubmissionState,
    },
    storage,
};

const MAX_MESSAGE: usize = 2 * 1024 * 1024;
const MAX_ROWS: usize = 1_000;
const MAX_ASSIGNMENT_FILES: usize = 12;
const MAX_DUE_TODAY: usize = 25;
const BRIDGE_NAME: &str = "bridge.json";
const PROFILE_NAME: &str = "profile.json";
const DATABASE_NAME: &str = "browser.sqlite";
const LOOKUP_DIR: &str = "assignment-lookup";
const DEFAULT_TIME_ZONE: &str = "America/New_York";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bridge {
    extension_id: String,
    origin: String,
    courses: BTreeSet<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    origin: String,
    student_id: u64,
    courses: Vec<ProfileCourse>,
    #[serde(default)]
    all_visited_courses: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProfileCourse {
    id: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    #[serde(default)]
    id: Option<u64>,
    #[serde(flatten)]
    message: Message,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Message {
    Config,
    Bind {
        page: Identity,
        all_visited_courses: Option<bool>,
    },
    Save {
        page: GradePage,
    },
    SaveAssignment {
        page: AssignmentPage,
        #[serde(default)]
        request_id: Option<String>,
    },
    DueToday {
        time_zone: Option<String>,
    },
    PendingLookups,
    FinishLookup {
        request_id: String,
        status: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    origin: String,
    course: String,
    student: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GradePage {
    identity: Identity,
    title: String,
    items: Vec<Row>,
    model: Option<GradeModel>,
    #[serde(default)]
    weights: BTreeMap<String, Decimal>,
    limited: bool,
    canvas_total: Option<CanvasTotal>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    id: String,
    title: String,
    group: Option<String>,
    due_at: Option<DateTime<Utc>>,
    due_text: Option<String>,
    points_possible: Option<Decimal>,
    posted_score: Option<Decimal>,
    displayed_grade: Option<String>,
    state: SubmissionState,
    excluded: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AssignmentPage {
    identity: Identity,
    assignment_id: String,
    title: String,
    url: String,
    instructions: Option<String>,
    due_at: Option<DateTime<Utc>>,
    due_text: Option<String>,
    points_possible: Option<Decimal>,
    submission_types: Option<String>,
    allowed_extensions: Option<String>,
    allowed_attempts: Option<String>,
    availability: Option<String>,
    locked: bool,
    lock_explanation: Option<String>,
    rubric: Vec<RubricRow>,
    files: Vec<LinkedFile>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RubricRow {
    criterion: String,
    description: Option<String>,
    points: Option<String>,
    ratings: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LinkedFile {
    name: String,
    url: String,
    content_type: Option<String>,
    text: Option<String>,
    status: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LookupRequest {
    id: String,
    course_id: String,
    assignment_id: String,
    created_ms: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleConfirmation {
    #[serde(default)]
    confirm_visible_assignment_set: bool,
    #[serde(default)]
    confirm_standard_grading: bool,
    #[serde(default)]
    letter_cutoffs: BTreeMap<String, Decimal>,
}

pub fn serve(caller: &str) -> Result<()> {
    let folder = PathBuf::from(
        std::env::var_os("LOCALAPPDATA").context("local Windows profile unavailable")?,
    )
    .join("CanvasMcp")
    .join("BrowserCapture");
    let bridge: Bridge = read_json(&folder.join(BRIDGE_NAME))?;
    ensure!(
        extension_id(&bridge.extension_id)
            && caller == format!("chrome-extension://{}/", bridge.extension_id)
            && bridge.origin == canvas::normalize_origin(&bridge.origin)?
            && (1..=5).contains(&bridge.courses.len())
            && !bridge.courses.contains(&0),
        "unregistered browser capture origin"
    );
    let lookup = folder.join(LOOKUP_DIR);
    fs::create_dir_all(lookup.join("requests"))?;
    fs::create_dir_all(lookup.join("results"))?;
    let (tx, rx) = mpsc::channel();
    let watch_folder = folder.clone();
    thread::spawn(move || watch_lookups(watch_folder, tx));
    let (in_tx, in_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut incoming = io::stdin().lock();
        loop {
            match read_frame(&mut incoming) {
                Ok(envelope) => {
                    if in_tx.send(envelope).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let mut out = io::stdout().lock();
    loop {
        match in_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(envelope) => {
                let mut reply = dispatch(&folder, &bridge, envelope.message);
                if let Some(id) = envelope.id {
                    reply["id"] = json!(id);
                }
                write_frame(&mut out, &reply)?;
            }
            Err(RecvTimeoutError::Timeout) => {
                while let Ok(push) = rx.try_recv() {
                    write_frame(&mut out, &push)?;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

fn watch_lookups(folder: PathBuf, tx: mpsc::Sender<Value>) {
    let requests = folder.join(LOOKUP_DIR).join("requests");
    let results = folder.join(LOOKUP_DIR).join("results");
    let mut seen = BTreeSet::new();
    loop {
        thread::sleep(Duration::from_millis(250));
        let Ok(entries) = fs::read_dir(&requests) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(request) = read_json::<LookupRequest>(&path) else {
                continue;
            };
            if !lookup_id(&request.id) || results.join(format!("{}.json", request.id)).exists() {
                continue;
            }
            if seen.insert(request.id.clone()) {
                let push = json!({
                    "push": "capture_assignment",
                    "request_id": request.id,
                    "course_id": request.course_id,
                    "assignment_id": request.assignment_id,
                });
                if tx.send(push).is_err() {
                    return;
                }
            }
        }
        seen.retain(|id| requests.join(format!("{id}.json")).exists());
    }
}

fn dispatch(folder: &Path, bridge: &Bridge, message: Message) -> Value {
    let profile_path = folder.join(PROFILE_NAME);
    let profile = if profile_path.exists() {
        match read_json::<Profile>(&profile_path) {
            Ok(profile) if profile_matches(bridge, &profile) => Some(profile),
            _ => return json!({"status":"profile_mismatch"}),
        }
    } else {
        None
    };
    match message {
        Message::Config => json!({
            "status":"ready", "origin":bridge.origin, "courses":bridge.courses.iter().map(u64::to_string).collect::<Vec<_>>(),
            "student":profile.as_ref().map(|profile| profile.student_id.to_string()),
            "all_visited_courses": profile.as_ref().is_some_and(|profile| profile.all_visited_courses),
        }),
        Message::Bind {
            page,
            all_visited_courses,
        } => {
            let allow_visited = profile
                .as_ref()
                .is_some_and(|profile| profile.all_visited_courses);
            let Some((student, _)) = match_page(bridge, &page, allow_visited) else {
                return json!({"status":"out_of_scope"});
            };
            if let Some(mut existing) = profile {
                if existing.student_id != student {
                    return json!({"status":"student_mismatch"});
                }
                if let Some(allow_visited) =
                    all_visited_courses.filter(|enabled| *enabled != existing.all_visited_courses)
                {
                    existing.all_visited_courses = allow_visited;
                    if replace_profile(&profile_path, &existing).is_err() {
                        return json!({"status":"profile_write_failed"});
                    }
                }
                return json!({"status":"bound"});
            }
            let value = Profile {
                origin: bridge.origin.clone(),
                student_id: student,
                courses: bridge
                    .courses
                    .iter()
                    .map(|id| ProfileCourse { id: *id })
                    .collect(),
                all_visited_courses: all_visited_courses.unwrap_or_default(),
            };
            let result = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(profile_path)
                .and_then(|file| {
                    serde_json::to_writer_pretty(file, &value).map_err(io::Error::other)
                });
            json!({"status": if result.is_ok() {"bound"} else {"profile_write_failed"}})
        }
        Message::Save { page } => {
            let Some(profile) = profile else {
                return json!({"status":"student_not_bound"});
            };
            let Some((student, course)) =
                match_page(bridge, &page.identity, profile.all_visited_courses)
            else {
                return json!({"status":"out_of_scope"});
            };
            if student != profile.student_id {
                return json!({"status":"student_mismatch"});
            }
            let rules_path = folder.join("rules.json");
            let rules = if rules_path.exists() {
                match read_json::<BTreeMap<String, RuleConfirmation>>(&rules_path) {
                    Ok(rules) => rules,
                    Err(_) => return json!({"status":"invalid_rules_file"}),
                }
            } else {
                BTreeMap::new()
            };
            let course_id = course.to_string();
            let count = page.items.len();
            let Ok(mut snapshot) = normalize(
                page,
                &profile,
                &course_id,
                rules.get(&course_id),
                Utc::now(),
            ) else {
                return json!({"status":"unusable_page"});
            };
            let db_path = folder.join(DATABASE_NAME);
            if db_path.exists() {
                if let Ok(db) = storage::read_only(&db_path) {
                    let student_id = profile.student_id.to_string();
                    let scope = crate::model::Scope {
                        instance_id: &profile.origin,
                        student_id: &student_id,
                    };
                    if let Ok(title) = storage::preserve_course_title(
                        &db,
                        &scope,
                        &course_id,
                        &snapshot.courses[0].title,
                    ) {
                        snapshot.courses[0].title = title;
                    }
                }
            }
            if storage::sync(&db_path, &snapshot).is_err() {
                return json!({"status":"snapshot_write_failed"});
            }
            json!({"status":"saved","count":count,"snapshot":snapshot.snapshot_id,"as_of":snapshot.captured_at,
                "course_title":snapshot.courses[0].title,
                "grade_planning_ready":snapshot.courses[0].coverage.grading_complete
                    && snapshot.courses[0].coverage.assignments_complete})
        }
        Message::SaveAssignment { page, request_id } => {
            let Some(profile) = profile else {
                return json!({"status":"student_not_bound"});
            };
            let Some((student, course)) =
                match_page(bridge, &page.identity, profile.all_visited_courses)
            else {
                return json!({"status":"out_of_scope"});
            };
            if student != profile.student_id {
                return json!({"status":"student_mismatch"});
            }
            if id(&page.assignment_id).is_none() {
                return json!({"status":"unusable_page"});
            }
            let Ok(payload) = normalize_assignment(page, &profile, course) else {
                return json!({"status":"unusable_page"});
            };
            let captured_at = Utc::now();
            let student_id = profile.student_id.to_string();
            let course_id = course.to_string();
            let assignment_id = payload["assignment_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let scope = crate::model::Scope {
                instance_id: &profile.origin,
                student_id: &student_id,
            };
            if storage::save_assignment_page(
                &folder.join(DATABASE_NAME),
                &scope,
                &course_id,
                &assignment_id,
                captured_at,
                &payload,
            )
            .is_err()
            {
                return json!({"status":"snapshot_write_failed"});
            }
            if let Some(request_id) = request_id.filter(|value| lookup_id(value)) {
                let _ = write_lookup_result(folder, &request_id, "saved");
            }
            json!({"status":"saved","as_of":captured_at,"assignment_id":payload["assignment_id"],"course_id":course.to_string(),
                "title":payload["title"]})
        }
        Message::DueToday { time_zone } => {
            due_today(folder, bridge, profile.as_ref(), time_zone.as_deref())
        }
        Message::PendingLookups => json!({"status":"ready","requests": pending_lookups(folder)}),
        Message::FinishLookup { request_id, status } => {
            if !lookup_id(&request_id) {
                return json!({"status":"invalid_message"});
            }
            match write_lookup_result(folder, &request_id, &status) {
                Ok(()) => json!({"status":"finished"}),
                Err(_) => json!({"status":"snapshot_write_failed"}),
            }
        }
    }
}

fn profile_matches(bridge: &Bridge, profile: &Profile) -> bool {
    profile.origin == bridge.origin
        && profile.student_id > 0
        && profile.courses.len() == bridge.courses.len()
        && profile
            .courses
            .iter()
            .map(|course| course.id)
            .collect::<BTreeSet<_>>()
            == bridge.courses
}

fn replace_profile(path: &Path, profile: &Profile) -> Result<()> {
    let mut staged = tempfile::NamedTempFile::new_in(
        path.parent().context("missing browser profile directory")?,
    )?;
    serde_json::to_writer_pretty(&mut staged, profile)?;
    staged.as_file().sync_all()?;
    staged.persist(path)?;
    Ok(())
}

fn match_page(bridge: &Bridge, page: &Identity, all_visited_courses: bool) -> Option<(u64, u64)> {
    let course = id(&page.course)?;
    let student = id(&page.student)?;
    (page.origin == bridge.origin && (all_visited_courses || bridge.courses.contains(&course)))
        .then_some((student, course))
}

fn normalize(
    page: GradePage,
    profile: &Profile,
    course_id: &str,
    rules: Option<&RuleConfirmation>,
    now: DateTime<Utc>,
) -> Result<Fixture> {
    ensure!(
        (1..=MAX_ROWS).contains(&page.items.len()),
        "no usable grade rows"
    );
    let mut ids = BTreeSet::new();
    let mut groups = BTreeMap::new();
    let mut rows = Vec::with_capacity(page.items.len());
    let mut complete_points = true;
    let mut weights_known = page.model.is_some();
    for (label, weight) in &page.weights {
        let label = clean(label, 180)?;
        let group = group_id(&label);
        ensure!(
            groups
                .insert(
                    group.clone(),
                    Group {
                        id: group,
                        title: label,
                        weight_percent: Some(*weight),
                    }
                )
                .is_none(),
            "duplicate assignment group"
        );
    }
    for row in page.items {
        ensure!(
            id(&row.id).is_some() && ids.insert(row.id.clone()),
            "invalid or duplicate assignment"
        );
        ensure!(
            (row.state == SubmissionState::Graded)
                == (row.posted_score.is_some() || row.displayed_grade.is_some()),
            "inconsistent posted score"
        );
        ensure!(
            row.displayed_grade
                .as_deref()
                .is_none_or(valid_displayed_grade),
            "invalid displayed grade"
        );
        let label = row
            .group
            .as_deref()
            .map(|group| clean(group, 180))
            .transpose()?;
        let group = label.unwrap_or_else(|| "Course assignments".into());
        let group_id = group_id(&group);
        if let std::collections::btree_map::Entry::Vacant(entry) = groups.entry(group_id.clone()) {
            weights_known &= page.model != Some(GradeModel::WeightedGroups);
            entry.insert(Group {
                id: group_id.clone(),
                title: group,
                weight_percent: None,
            });
        }
        let included = !row.excluded && row.state != SubmissionState::Excused;
        complete_points &= !included
            || row
                .points_possible
                .is_some_and(|points| points >= Decimal::ZERO);
        rows.push(Assignment {
            id: row.id,
            group_id,
            title: clean(&row.title, 180)?,
            points_possible: row.points_possible,
            effective_due_at: row.due_at,
            display_due_text: row
                .due_text
                .as_deref()
                .map(|text| clean(text, 120))
                .transpose()?,
            availability: Availability::Unknown,
            counts_toward_grade: included,
            submission: Submission {
                state: row.state,
                posted_score: row.posted_score,
                displayed_grade: row.displayed_grade,
            },
            due_date_claims: Vec::new(),
        });
    }
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    let assignments_complete =
        !page.limited && rules.is_some_and(|rule| rule.confirm_visible_assignment_set);
    let grading_complete =
        weights_known && complete_points && rules.is_some_and(|rule| rule.confirm_standard_grading);
    let cutoffs = rules
        .map(|rule| rule.letter_cutoffs.clone())
        .unwrap_or_default();
    if let Some(total) = &page.canvas_total {
        ensure!(
            (Decimal::ZERO..=Decimal::from(10_000)).contains(&total.percent)
                && total.letter.as_deref().is_none_or(|letter| {
                    matches!(
                        letter.as_bytes(),
                        [b'A'..=b'Z'] | [b'A'..=b'Z', b'+' | b'-']
                    )
                }),
            "invalid displayed Canvas total"
        );
    }
    ensure!(
        cutoffs.iter().all(|(letter, cutoff)| {
            matches!(
                letter.as_bytes(),
                [b'A'..=b'Z'] | [b'A'..=b'Z', b'+' | b'-']
            ) && (Decimal::ZERO..=Decimal::ONE_HUNDRED).contains(cutoff)
        }),
        "invalid letter cutoff"
    );
    let sources = BTreeMap::from([
        (
            "browser_grades".into(),
            SourceCoverage {
                state: if page.limited {
                    "visible_rows_limited"
                } else {
                    "visible_rows"
                }
                .into(),
                records: Some(rows.len()),
                user_confirmed: assignments_complete,
            },
        ),
        (
            "browser_grading_rules".into(),
            SourceCoverage {
                state: if weights_known && complete_points {
                    "visible_points_and_weighting"
                } else {
                    "unconfirmed"
                }
                .into(),
                records: None,
                user_confirmed: grading_complete,
            },
        ),
    ]);
    Ok(Fixture {
        schema_version: 1,
        instance_id: profile.origin.clone(),
        student_id: profile.student_id.to_string(),
        snapshot_id: format!("browser-{}-{course_id}", now.timestamp_millis()),
        captured_at: DateTime::from_timestamp_millis(now.timestamp_millis()).context("invalid capture time")?,
        courses: vec![FixtureCourse {
            id: course_id.into(), title: clean(&page.title, 180)?,
            coverage: Coverage { assignments_complete, grading_complete, rubric_accessible: false,
                note: Some("Browser snapshot of the student's visible Grades page. Course policy and assignment completeness require confirmation.".into()),
                sources, canvas_total: page.canvas_total,
            },
            policy: GradingPolicy {
                model: page.model.unwrap_or(GradeModel::TotalPoints), letter_cutoffs: cutoffs,
                rounding_places: None, unsupported_rules: Vec::new(),
                source_label: if grading_complete { "Canvas Grades page and user-confirmed course rules" }
                    else { "Partial Canvas Grades page observations" }.into(),
            },
            groups: groups.into_values().collect(), assignments: rows,
        }],
    })
}

fn normalize_assignment(page: AssignmentPage, profile: &Profile, course: u64) -> Result<Value> {
    ensure!(
        page.identity.origin == profile.origin && id(&page.identity.course) == Some(course),
        "assignment course mismatch"
    );
    ensure!(
        page.files.len() <= MAX_ASSIGNMENT_FILES && page.rubric.len() <= 40,
        "assignment page is too large"
    );
    let expected = format!(
        "{}/courses/{course}/assignments/{}",
        profile.origin, page.assignment_id
    );
    ensure!(
        page.url == expected || page.url == format!("{expected}/"),
        "assignment URL mismatch"
    );
    let files = page.files.into_iter().map(|file| {
        Ok(json!({
            "name": clean(&file.name, 180)?,
            "url": clean_url(&file.url, &profile.origin)?,
            "content_type": file.content_type.as_deref().map(|value| clean(value, 120)).transpose()?,
            "text": file.text.as_deref().map(|value| clean_block(value, 8_000)).transpose()?,
            "status": clean(&file.status, 40)?,
        }))
    }).collect::<Result<Vec<_>>>()?;
    let rubric = page.rubric.into_iter().map(|row| {
        Ok(json!({
            "criterion": clean(&row.criterion, 180)?,
            "description": row.description.as_deref().map(|value| clean_block(value, 1_000)).transpose()?,
            "points": row.points.as_deref().map(|value| clean(value, 40)).transpose()?,
            "ratings": row.ratings.into_iter().map(|rating| clean(&rating, 180)).collect::<Result<Vec<_>>>()?,
        }))
    }).collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "course_id": course.to_string(),
        "assignment_id": page.assignment_id,
        "title": clean(&page.title, 180)?,
        "url": expected,
        "instructions": page.instructions.as_deref().map(|value| clean_block(value, 20_000)).transpose()?,
        "due_at": page.due_at,
        "due_text": page.due_text.as_deref().map(|value| clean(value, 120)).transpose()?,
        "points_possible": page.points_possible,
        "submission_types": page.submission_types.as_deref().map(|value| clean(value, 240)).transpose()?,
        "allowed_extensions": page.allowed_extensions.as_deref().map(|value| clean(value, 240)).transpose()?,
        "allowed_attempts": page.allowed_attempts.as_deref().map(|value| clean(value, 40)).transpose()?,
        "availability": page.availability.as_deref().map(|value| clean(value, 240)).transpose()?,
        "locked": page.locked,
        "lock_explanation": page.lock_explanation.as_deref().map(|value| clean_block(value, 1_000)).transpose()?,
        "rubric": rubric,
        "files": files,
    }))
}

fn due_today(
    folder: &Path,
    bridge: &Bridge,
    profile: Option<&Profile>,
    time_zone: Option<&str>,
) -> Value {
    let Some(profile) = profile else {
        return json!({"status":"student_not_bound"});
    };
    let zone = time_zone
        .unwrap_or(DEFAULT_TIME_ZONE)
        .parse::<Tz>()
        .unwrap_or(chrono_tz::America::New_York);
    let today = Utc::now().with_timezone(&zone).date_naive();
    let db_path = folder.join(DATABASE_NAME);
    if !db_path.exists() {
        return json!({"status":"ready","time_zone":zone.name(),"date":today.to_string(),"assignments":[]});
    }
    let Ok(db) = storage::read_only(&db_path) else {
        return json!({"status":"storage_error"});
    };
    let student_id = profile.student_id.to_string();
    let scope = crate::model::Scope {
        instance_id: &profile.origin,
        student_id: &student_id,
    };
    if storage::ensure_browser_scope(&db, &scope).is_err() {
        return json!({"status":"storage_error"});
    }
    let Ok(courses) = storage::list_browser_courses(&db, &scope) else {
        return json!({"status":"storage_error"});
    };
    let mut assignments = Vec::new();
    for course in courses {
        let allowed = profile.all_visited_courses
            || bridge
                .courses
                .contains(&course.course_id.parse().unwrap_or(0));
        if !allowed {
            continue;
        }
        let Ok(Some(grade)) = storage::load_browser_total(&db, &scope, &course.course_id) else {
            continue;
        };
        let Ok(rows) = storage::load_assignments(&db, &course.course_id, &grade.snapshot.id) else {
            continue;
        };
        for assignment in rows {
            if assignments.len() >= MAX_DUE_TODAY {
                break;
            }
            if due_on_day(
                assignment.effective_due_at,
                assignment.display_due_text.as_deref(),
                zone,
                today,
            ) {
                assignments.push(json!({
                    "course_id": course.course_id,
                    "course_name": course.course_name,
                    "assignment_id": assignment.id,
                    "title": assignment.title,
                    "due_at": assignment.effective_due_at,
                    "due_text": assignment.display_due_text,
                }));
            }
        }
    }
    json!({"status":"ready","time_zone":zone.name(),"date":today.to_string(),"assignments":assignments})
}

pub(crate) fn due_on_day(
    due_at: Option<DateTime<Utc>>,
    due_text: Option<&str>,
    zone: Tz,
    day: NaiveDate,
) -> bool {
    if let Some(due) = due_at {
        return due.with_timezone(&zone).date_naive() == day;
    }
    due_text.is_some_and(|text| display_due_matches(text, day))
}

fn display_due_matches(text: &str, day: NaiveDate) -> bool {
    let lower = text.to_ascii_lowercase();
    let month_short = day.format("%b").to_string().to_ascii_lowercase();
    let month_long = day.format("%B").to_string().to_ascii_lowercase();
    let day_num = day.day();
    let month = day.month();
    let year = day.year();
    [
        format!("{month_short} {day_num}"),
        format!("{month_long} {day_num}"),
        format!("{month}/{day_num}"),
        format!("{month}/{day_num}/{year}"),
        format!("{month:02}/{day_num:02}"),
        format!("{month:02}/{day_num:02}/{year}"),
    ]
    .iter()
    .any(|needle| contains_date_token(&lower, needle))
}

fn contains_date_token(text: &str, needle: &str) -> bool {
    let mut start = 0;
    while let Some(offset) = text[start..].find(needle) {
        let index = start + offset;
        let before = text[..index].chars().next_back();
        let after = text[index + needle.len()..].chars().next();
        let boundary =
            |value: Option<char>| value.is_none_or(|character| !character.is_ascii_alphanumeric());
        if boundary(before) && boundary(after) {
            return true;
        }
        start = index + needle.len();
    }
    false
}

fn pending_lookups(folder: &Path) -> Vec<LookupRequest> {
    let requests = folder.join(LOOKUP_DIR).join("requests");
    let results = folder.join(LOOKUP_DIR).join("results");
    let Ok(entries) = fs::read_dir(requests) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let request = read_json::<LookupRequest>(&entry.path()).ok()?;
            (lookup_id(&request.id) && !results.join(format!("{}.json", request.id)).exists())
                .then_some(request)
        })
        .collect()
}

fn write_lookup_result(folder: &Path, request_id: &str, status: &str) -> Result<()> {
    let dir = folder.join(LOOKUP_DIR).join("results");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join(format!("{request_id}.json")),
        serde_json::to_vec(&json!({"id": request_id, "status": status}))?,
    )?;
    let _ = fs::remove_file(
        folder
            .join(LOOKUP_DIR)
            .join("requests")
            .join(format!("{request_id}.json")),
    );
    Ok(())
}

pub(crate) fn enqueue_lookup(course_id: &str, assignment_id: &str) -> Result<String> {
    ensure!(
        id(course_id).is_some() && id(assignment_id).is_some(),
        "invalid assignment lookup"
    );
    let folder = capture_folder()?;
    let requests = folder.join(LOOKUP_DIR).join("requests");
    fs::create_dir_all(&requests)?;
    fs::create_dir_all(folder.join(LOOKUP_DIR).join("results"))?;
    let request_id = format!(
        "{}-{course_id}-{assignment_id}",
        Utc::now().timestamp_millis()
    );
    let request = LookupRequest {
        id: request_id.clone(),
        course_id: course_id.into(),
        assignment_id: assignment_id.into(),
        created_ms: Utc::now().timestamp_millis(),
    };
    fs::write(
        requests.join(format!("{request_id}.json")),
        serde_json::to_vec(&request)?,
    )?;
    Ok(request_id)
}

pub(crate) fn wait_for_lookup(request_id: &str, timeout: Duration) -> Result<Option<String>> {
    ensure!(lookup_id(request_id), "invalid lookup request");
    let result = capture_folder()?
        .join(LOOKUP_DIR)
        .join("results")
        .join(format!("{request_id}.json"));
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if result.exists() {
            let value: Value = read_json(&result)?;
            return Ok(value
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_owned));
        }
        thread::sleep(Duration::from_millis(200));
    }
    Ok(None)
}

pub(crate) fn capture_folder() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("LOCALAPPDATA").context("local Windows profile unavailable")?,
    )
    .join("CanvasMcp")
    .join("BrowserCapture"))
}

fn lookup_id(value: &str) -> bool {
    (8..=80).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn clean_url(value: &str, origin: &str) -> Result<String> {
    ensure!(
        value.starts_with(origin) && value.len() <= 500 && !value.chars().any(char::is_control),
        "invalid file URL"
    );
    Ok(value.to_owned())
}

fn clean_block(value: &str, max: usize) -> Result<String> {
    let text = value.replace('\u{0000}', " ");
    ensure!(
        text.chars().count() <= max
            && !text
                .chars()
                .any(|character| character.is_control() && character != '\n' && character != '\t'),
        "invalid text"
    );
    Ok(text.trim().to_owned())
}

fn id(value: &str) -> Option<u64> {
    let id = value.parse::<u64>().ok()?;
    (id > 0 && id.to_string() == value).then_some(id)
}

fn valid_displayed_grade(grade: &str) -> bool {
    matches!(grade.as_bytes(), [b'A'..=b'Z'] | [b'A'..=b'Z', b'+' | b'-'])
        || grade
            .strip_suffix('%')
            .is_some_and(|percent| percent.parse::<Decimal>().is_ok())
}

fn clean(value: &str, max: usize) -> Result<String> {
    let label = value.split_whitespace().collect::<Vec<_>>().join(" ");
    ensure!(
        !label.is_empty() && label.chars().count() <= max && !label.chars().any(char::is_control),
        "invalid label"
    );
    Ok(label)
}

fn group_id(label: &str) -> String {
    format!("g{:x}", Sha256::digest(label.as_bytes()))[..33].to_owned()
}

fn extension_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| (b'a'..=b'p').contains(&byte))
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    const MAX_CONFIG: u64 = 32 * 1024;
    let mut data = Vec::new();
    File::open(path)?
        .take(MAX_CONFIG + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= MAX_CONFIG,
        "browser capture config is too large"
    );
    Ok(serde_json::from_slice(
        data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data),
    )?)
}

fn read_frame(input: &mut impl Read) -> Result<Envelope> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let length = u32::from_le_bytes(header) as usize;
    if !(1..=MAX_MESSAGE).contains(&length) {
        bail!("invalid native message size");
    }
    let mut bytes = vec![0; length];
    input.read_exact(&mut bytes)?;
    parse_envelope(&bytes)
}

fn parse_envelope(bytes: &[u8]) -> Result<Envelope> {
    let mut value: Value = serde_json::from_slice(bytes)?;
    let id = value.get("id").and_then(Value::as_u64);
    if let Some(object) = value.as_object_mut() {
        object.remove("id");
    }
    Ok(Envelope {
        id,
        message: serde_json::from_value(value)?,
    })
}

fn write_frame(output: &mut impl Write, value: &Value) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    output.write_all(&(data.len() as u32).to_le_bytes())?;
    output.write_all(&data)?;
    output.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> Profile {
        Profile {
            origin: "https://canvas.example".into(),
            student_id: 42,
            courses: vec![ProfileCourse { id: 10 }],
            all_visited_courses: false,
        }
    }

    fn page() -> GradePage {
        serde_json::from_value(json!({
            "identity":{"origin":"https://canvas.example","course":"10","student":"42"},
            "title":"Example course","model":"total_points","limited":false,
            "canvas_total":{"percent":"87.65","letter":null,"basis":"graded_only"},"items":[
                {"id":"25","title":"Paper","points_possible":"10","posted_score":"0","due_text":"Jan 12 by 11:59pm",
                 "state":"graded","excluded":false},
                {"id":"26","title":"Final","points_possible":"90","state":"unknown","excluded":false},
                {"id":"27","title":"Quiz","displayed_grade":"92.86%","state":"graded","excluded":false}
            ]
        })).unwrap()
    }

    #[test]
    fn save_visible_rows_without_inventing_an_exact_date_or_completeness() {
        let local = tempfile::tempdir().unwrap();
        let db_path = local.path().join(DATABASE_NAME);
        let profile = profile();
        let now = "2027-01-01T00:00:00Z".parse().unwrap();
        let observation = normalize(page(), &profile, "10", None, now).unwrap();
        storage::sync(&db_path, &observation).unwrap();
        let db = storage::read_only(&db_path).unwrap();
        let scope = crate::model::Scope {
            instance_id: &profile.origin,
            student_id: "42",
        };
        let course = storage::load_course(&db, &scope, "10", None)
            .unwrap()
            .unwrap();
        assert!(!course.coverage.assignments_complete);
        assert!(!course.coverage.grading_complete);
        let total = course.coverage.canvas_total.as_ref().unwrap();
        assert_eq!(total.percent, Decimal::new(8765, 2));
        assert!(matches!(
            total.basis,
            crate::model::CanvasTotalBasis::GradedOnly
        ));
        let graded = &course.assignments[0].assignment;
        assert_eq!(graded.submission.posted_score, Some(Decimal::ZERO));
        assert!(graded.effective_due_at.is_none());
        assert_eq!(
            graded.display_due_text.as_deref(),
            Some("Jan 12 by 11:59pm")
        );
        assert_eq!(
            course.assignments[1].assignment.submission.state,
            SubmissionState::Unknown
        );
        let quiz = &course.assignments[2].assignment;
        assert_eq!(quiz.submission.state, SubmissionState::Graded);
        assert_eq!(quiz.submission.displayed_grade.as_deref(), Some("92.86%"));
        assert!(quiz.submission.posted_score.is_none());
        assert!(quiz.points_possible.is_none());
        assert!(storage::ensure_scope(&db, &crate::model::Scope::fixture()).is_err());
    }

    #[test]
    fn refuse_out_of_scope_and_oversized_messages() {
        let profile = profile();
        let bridge = Bridge {
            origin: profile.origin.clone(),
            courses: BTreeSet::from([10]),
            extension_id: "abcdefghijklmnopabcdefghijklmnop".into(),
        };
        let mut page = page();
        assert_eq!(match_page(&bridge, &page.identity, false), Some((42, 10)));
        page.identity.course = "11".into();
        assert_eq!(match_page(&bridge, &page.identity, false), None);
        let header = ((MAX_MESSAGE + 1) as u32).to_le_bytes();
        let mut incoming = header.as_slice();
        assert!(read_frame(&mut incoming).is_err());
        let parsed = parse_envelope(br#"{"id":1,"action":"config"}"#).unwrap();
        assert_eq!(parsed.id, Some(1));
        assert!(matches!(parsed.message, Message::Config));
        assert!(
            parse_envelope(br#"{"action":"config"}"#)
                .unwrap()
                .id
                .is_none()
        );
    }

    #[test]
    fn visited_course_capture_keeps_the_bound_student_and_origin() {
        let folder = tempfile::tempdir().unwrap();
        let bridge = Bridge {
            origin: profile().origin,
            courses: BTreeSet::from([10]),
            extension_id: "abcdefghijklmnopabcdefghijklmnop".into(),
        };
        let bind = Message::Bind {
            page: page().identity,
            all_visited_courses: None,
        };
        assert_eq!(dispatch(folder.path(), &bridge, bind)["status"], "bound");
        let course_11 = || {
            let mut grade = page();
            grade.identity.course = "11".into();
            grade
        };
        assert_eq!(
            dispatch(folder.path(), &bridge, Message::Save { page: course_11() })["status"],
            "out_of_scope"
        );
        let bind = Message::Bind {
            page: page().identity,
            all_visited_courses: Some(true),
        };
        assert_eq!(dispatch(folder.path(), &bridge, bind)["status"], "bound");
        assert_eq!(
            dispatch(folder.path(), &bridge, Message::Save { page: course_11() })["status"],
            "saved"
        );

        let mut wrong_student = course_11();
        wrong_student.identity.student = "43".into();
        assert_eq!(
            dispatch(
                folder.path(),
                &bridge,
                Message::Save {
                    page: wrong_student
                }
            )["status"],
            "student_mismatch"
        );
        let mut wrong_origin = course_11();
        wrong_origin.identity.origin = "https://elsewhere.example".into();
        assert_eq!(
            dispatch(folder.path(), &bridge, Message::Save { page: wrong_origin })["status"],
            "out_of_scope"
        );
    }

    #[test]
    fn due_today_uses_eastern_dates_and_visible_labels() {
        let zone = chrono_tz::America::New_York;
        let day = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
        let due = "2026-12-21T04:59:00Z".parse().unwrap();
        assert!(due_on_day(Some(due), None, zone, day));
        assert!(due_on_day(None, Some("Dec 20 by 11:59pm"), zone, day));
        assert!(!due_on_day(None, Some("Dec 2 by 11:59pm"), zone, day));
        assert!(!due_on_day(None, Some("Dec 21 by 11:59pm"), zone, day));
    }

    #[test]
    fn save_assignment_page_keeps_instructions_and_linked_files() {
        let folder = tempfile::tempdir().unwrap();
        let bridge = Bridge {
            origin: profile().origin,
            courses: BTreeSet::from([10]),
            extension_id: "abcdefghijklmnopabcdefghijklmnop".into(),
        };
        let bind = Message::Bind {
            page: page().identity,
            all_visited_courses: None,
        };
        assert_eq!(dispatch(folder.path(), &bridge, bind)["status"], "bound");
        assert_eq!(
            dispatch(folder.path(), &bridge, Message::Save { page: page() })["status"],
            "saved"
        );
        let assignment = Message::SaveAssignment {
            request_id: None,
            page: serde_json::from_value(json!({
                "identity":{"origin":"https://canvas.example","course":"10","student":"42"},
                "assignment_id":"25","title":"Paper","url":"https://canvas.example/courses/10/assignments/25",
                "instructions":"Read chapter 2 and upload a PDF.","due_text":"Jan 12 by 11:59pm",
                "points_possible":"10","submission_types":"a file upload","allowed_extensions":"pdf",
                "locked":false,"rubric":[{"criterion":"Clarity","points":"5","ratings":["5 pts Full marks"]}],
                "files":[{"name":"brief.pdf","url":"https://canvas.example/courses/10/files/9","status":"linked"}]
            })).unwrap(),
        };
        let saved = dispatch(folder.path(), &bridge, assignment);
        assert_eq!(saved["status"], "saved");
        let db = storage::read_only(&folder.path().join(DATABASE_NAME)).unwrap();
        let scope = crate::model::Scope {
            instance_id: "https://canvas.example",
            student_id: "42",
        };
        let (_, payload) = storage::load_assignment_page(&db, &scope, "10", "25")
            .unwrap()
            .unwrap();
        assert_eq!(payload["instructions"], "Read chapter 2 and upload a PDF.");
        assert_eq!(payload["files"][0]["name"], "brief.pdf");
        assert_eq!(payload["rubric"][0]["criterion"], "Clarity");
    }
}
