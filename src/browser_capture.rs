use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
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

const MAX_MESSAGE: usize = 512 * 1024;
const MAX_ROWS: usize = 1_000;
const BRIDGE_NAME: &str = "bridge.json";
const PROFILE_NAME: &str = "profile.json";
const DATABASE_NAME: &str = "browser.sqlite";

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
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Message {
    Config,
    Bind { page: Identity, all_visited_courses: Option<bool> },
    Save { page: GradePage },
}

#[derive(Deserialize)]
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
    let mut incoming = io::stdin().lock();
    let mut out = io::stdout().lock();
    let reply = match read_frame(&mut incoming) {
        Ok(message) => dispatch(&folder, &bridge, message),
        Err(_) => json!({"status":"invalid_message"}),
    };
    write_frame(&mut out, &reply)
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
        Message::Bind { page, all_visited_courses } => {
            let allow_visited = profile.as_ref().is_some_and(|profile| profile.all_visited_courses);
            let Some((student, _)) = match_page(bridge, &page, allow_visited) else {
                return json!({"status":"out_of_scope"});
            };
            if let Some(mut existing) = profile {
                if existing.student_id != student {
                    return json!({"status":"student_mismatch"});
                }
                if let Some(allow_visited) = all_visited_courses.filter(|enabled| *enabled != existing.all_visited_courses) {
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
            let Some((student, course)) = match_page(bridge, &page.identity, profile.all_visited_courses) else {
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
            let Ok(snapshot) = normalize(
                page,
                &profile,
                &course_id,
                rules.get(&course_id),
                Utc::now(),
            ) else {
                return json!({"status":"unusable_page"});
            };
            if storage::sync(&folder.join(DATABASE_NAME), &snapshot).is_err() {
                return json!({"status":"snapshot_write_failed"});
            }
            json!({"status":"saved","count":count,"snapshot":snapshot.snapshot_id,"as_of":snapshot.captured_at,
                "course_title":snapshot.courses[0].title,
                "grade_planning_ready":snapshot.courses[0].coverage.grading_complete
                    && snapshot.courses[0].coverage.assignments_complete})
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
    let mut staged = tempfile::NamedTempFile::new_in(path.parent().context("missing browser profile directory")?)?;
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
            (row.state == SubmissionState::Graded) == (row.posted_score.is_some() || row.displayed_grade.is_some()),
            "inconsistent posted score"
        );
        ensure!(row.displayed_grade.as_deref().is_none_or(valid_displayed_grade), "invalid displayed grade");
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

fn id(value: &str) -> Option<u64> {
    let id = value.parse::<u64>().ok()?;
    (id > 0 && id.to_string() == value).then_some(id)
}

fn valid_displayed_grade(grade: &str) -> bool {
    matches!(grade.as_bytes(), [b'A'..=b'Z'] | [b'A'..=b'Z', b'+' | b'-']) ||
        grade.strip_suffix('%').is_some_and(|percent| percent.parse::<Decimal>().is_ok())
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

fn read_frame(input: &mut impl Read) -> Result<Message> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let length = u32::from_le_bytes(header) as usize;
    if !(1..=MAX_MESSAGE).contains(&length) {
        bail!("invalid native message size");
    }
    let mut bytes = vec![0; length];
    input.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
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
    }

    #[test]
    fn visited_course_capture_keeps_the_bound_student_and_origin() {
        let folder = tempfile::tempdir().unwrap();
        let bridge = Bridge {
            origin: profile().origin,
            courses: BTreeSet::from([10]),
            extension_id: "abcdefghijklmnopabcdefghijklmnop".into(),
        };
        let bind = Message::Bind { page: page().identity, all_visited_courses: None };
        assert_eq!(dispatch(folder.path(), &bridge, bind)["status"], "bound");
        let course_11 = || {
            let mut grade = page();
            grade.identity.course = "11".into();
            grade
        };
        assert_eq!(dispatch(folder.path(), &bridge, Message::Save { page: course_11() })["status"], "out_of_scope");
        let bind = Message::Bind { page: page().identity, all_visited_courses: Some(true) };
        assert_eq!(dispatch(folder.path(), &bridge, bind)["status"], "bound");
        assert_eq!(dispatch(folder.path(), &bridge, Message::Save { page: course_11() })["status"], "saved");

        let mut wrong_student = course_11();
        wrong_student.identity.student = "43".into();
        assert_eq!(dispatch(folder.path(), &bridge, Message::Save { page: wrong_student })["status"], "student_mismatch");
        let mut wrong_origin = course_11();
        wrong_origin.identity.origin = "https://elsewhere.example".into();
        assert_eq!(dispatch(folder.path(), &bridge, Message::Save { page: wrong_origin })["status"], "out_of_scope");
    }
}
