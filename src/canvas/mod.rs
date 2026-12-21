mod http;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::{
    fixture::CourseConnector,
    model::{
        Assignment, Availability, Coverage, Fixture, FixtureCourse, GradeModel, GradingPolicy,
        Group, Scope, SourceCoverage, Submission, SubmissionState,
    },
    storage,
};
use http::{Http, Issue, Origin, PageScan};

const MAX_COURSES: usize = 5;
const LIST_COURSES: &str = "/api/v1/courses";
const PAGE_SIZE: &str = "100";

pub fn normalize_origin(value: &str) -> Result<String> {
    Ok(Origin::parse(value)?.canonical())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileFile {
    origin: String,
    student_id: u64,
    courses: Vec<CourseSelection>,
    #[serde(default)]
    all_visited_courses: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CourseSelection {
    id: u64,
    #[serde(default)]
    confirm_no_late_or_missing_deductions: bool,
    #[serde(default)]
    confirm_single_grading_period: bool,
}

pub struct LiveProfile {
    origin: String,
    student_id: String,
    selections: Vec<CourseSelection>,
    pub courses: BTreeSet<String>,
    pub all_visited_courses: bool,
}

impl LiveProfile {
    pub fn read(path: &Path) -> Result<Self> {
        // Do not expose parser messages, which may contain text pasted into this file.
        let bytes = fs::read(path).context("could not open the local Canvas profile")?;
        let input: ProfileFile = serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes))
            .map_err(|_| anyhow::anyhow!("Invalid Canvas profile. Use the documented fields for the local profile."))?;
        let origin = Origin::parse(&input.origin)?.canonical();
        ensure!(
            input.student_id > 0 && (1..=MAX_COURSES).contains(&input.courses.len()),
            "The Canvas profile needs a positive student ID and one to five selected courses."
        );
        let courses: BTreeSet<_> = input
            .courses
            .iter()
            .filter(|course| course.id != 0)
            .map(|course| course.id.to_string())
            .collect();
        ensure!(
            courses.len() == input.courses.len(),
            "Use distinct, positive Canvas course IDs."
        );
        Ok(Self {
            origin,
            student_id: input.student_id.to_string(),
            selections: input.courses,
            courses,
            all_visited_courses: input.all_visited_courses,
        })
    }

    pub fn scope(&self) -> Scope<'_> {
        Scope {
            instance_id: &self.origin,
            student_id: &self.student_id,
        }
    }
}

pub fn discover(origin: &str, json_output: bool) -> Result<()> {
    let origin = Origin::parse(origin)?;
    let client = Http::new(origin, prompt_token()?)?;
    let student = identity(&client)?;
    let mut scanned = active_courses(&client, student);
    if let Some(issue) = scanned.issue {
        anyhow::bail!(
            "Canvas course discovery failed: {issue}. Check access with the Canvas administrator."
        );
    }
    if json_output {
        for course in &mut scanned.rows {
            course.name = safe_title(&course.name);
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "student_id": student, "courses": scanned.rows,
            }))?
        );
    } else {
        println!("Signed-in Canvas student ID {student}.");
        if scanned.rows.is_empty() {
            println!("Canvas returned no confirmed active student courses.");
        }
        for course in scanned.rows {
            println!("{}  {}", course.id.0, safe_title(&course.name));
        }
    }
    Ok(())
}

pub fn sync(db: &Path, profile: LiveProfile, json_output: bool) -> Result<()> {
    if db.exists() {
        storage::ensure_scope(&storage::read_only(db)?, &profile.scope())?;
    }
    let client = Http::new(Origin::parse(&profile.origin)?, prompt_token()?)?;
    let connector = CanvasRestConnector { client, profile };
    let snapshot = connector.fetch()?;
    storage::sync(db, &snapshot)?;
    let mut complete = true;
    let mut course_statuses = BTreeMap::new();
    for course in &snapshot.courses {
        complete &= course.coverage.assignments_complete
            && course.coverage.grading_complete
            && course.policy.unsupported_rules.is_empty();
        course_statuses.insert(&course.id, &course.coverage);
    }
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "snapshot_id": snapshot.snapshot_id, "as_of": snapshot.captured_at,
                "status": if complete { "ok" } else { "limited" }, "course_coverage": course_statuses,
            }))?
        );
    } else {
        println!(
            "Saved Canvas snapshot {} for {} selected course(s).",
            snapshot.snapshot_id,
            snapshot.courses.len()
        );
        for (id, coverage) in course_statuses {
            for (source, observation) in &coverage.sources {
                if observation.state != "complete" {
                    println!(
                        "  {id} {source}: {}{}.",
                        observation.state,
                        if observation.user_confirmed {
                            " (user confirmation supplied separately)"
                        } else {
                            ""
                        }
                    );
                }
            }
        }
        if !complete {
            println!(
                "Coverage or grading rules limit one or more projections. Check the course result and its coverage."
            );
        }
    }
    Ok(())
}

pub struct CanvasRestConnector {
    client: Http,
    profile: LiveProfile,
}

impl CourseConnector for CanvasRestConnector {
    fn fetch(&self) -> Result<Fixture> {
        let student = identity(&self.client)?;
        ensure!(
            student.to_string() == self.profile.student_id,
            "Canvas signed in as a different user than the local profile. No snapshot was written."
        );
        let now = Utc::now();
        let active = active_courses(&self.client, student);
        let discovery_issue = active.issue;
        let courses: BTreeMap<_, _> = active
            .rows
            .into_iter()
            .map(|course| (course.id.0, course))
            .collect();
        let snapshots = self
            .profile
            .selections
            .iter()
            .map(|selection| match courses.get(&selection.id) {
                Some(course) if discovery_issue != Some(Issue::Credentials) => {
                    self.fetch_course(course, student, selection, now, discovery_issue)
                }
                _ => unavailable_course(selection.id, discovery_issue),
            })
            .collect();
        Ok(Fixture {
            schema_version: 1,
            instance_id: self.profile.origin.clone(),
            student_id: self.profile.student_id.clone(),
            snapshot_id: format!("canvas-{}", now.timestamp_millis()),
            captured_at: DateTime::from_timestamp_millis(now.timestamp_millis())
                .expect("current UTC timestamp is in range"),
            courses: snapshots,
        })
    }
}

impl CanvasRestConnector {
    fn fetch_course(
        &self,
        course: &CourseWire,
        student: u64,
        selection: &CourseSelection,
        now: DateTime<Utc>,
        discovery_issue: Option<Issue>,
    ) -> FixtureCourse {
        let prefix = format!("/api/v1/courses/{}", selection.id);
        let mut sources = BTreeMap::from([
            ("course_listing".into(), observed(discovery_issue, None)),
            ("rubrics".into(), source("not_requested", None)),
        ]);
        let mut unsupported = BTreeSet::new();
        let groups = self.client.pages(
            &format!("{prefix}/assignment_groups"),
            &[("per_page", PAGE_SIZE)],
            |rows: Vec<GroupWire>| rows,
        );
        let group_count = groups.rows.len();
        let group_issue = groups.issue;
        let mut normal_groups = BTreeMap::new();
        let mut group_rules_known = true;
        for row in groups.rows {
            group_rules_known &= row.rules.is_some();
            if row.rules.flatten().is_some_and(|rules| {
                rules.drop_lowest.unwrap_or(0) > 0 || rules.drop_highest.unwrap_or(0) > 0
            }) {
                unsupported.insert("Canvas assignment-group drop rules are unsupported.".into());
            }
            normal_groups.insert(
                row.id.0,
                Group {
                    id: row.id.0.to_string(),
                    title: safe_title(&row.name),
                    weight_percent: row.group_weight,
                },
            );
        }
        let group_issue = group_issue
            .or_else(|| (normal_groups.len() != group_count).then_some(Issue::InvalidResponse));
        sources.insert(
            "assignment_groups".into(),
            observed(group_issue, Some(group_count)),
        );
        if !group_rules_known {
            sources.insert("group_rules".into(), source("unconfirmed", None));
        }

        let assignments = self.client.pages(
            &format!("{prefix}/assignments"),
            &[
                ("per_page", PAGE_SIZE),
                ("override_assignment_dates", "true"),
                ("include[]", "submission"),
            ],
            |rows: Vec<AssignmentWire>| rows,
        );
        let mut assignment_issue = assignments.issue;
        let mut external_count = 0;
        let mut unidentified_submissions = 0;
        let mut missing_metadata = false;
        let mut linked_groups = true;
        let mut items = BTreeMap::new();
        for item in assignments.rows {
            if item.has_foreign_submission(student) {
                assignment_issue.get_or_insert(Issue::Restricted);
                continue;
            }
            // Canvas scopes this endpoint to the current student. Discard explicitly hidden rows.
            if item.published == Some(false)
                || item
                    .submission
                    .as_ref()
                    .is_some_and(|record| record.assignment_visible == Some(false))
            {
                continue;
            }
            let is_external = item
                .submission_types
                .iter()
                .any(|kind| kind == "external_tool");
            external_count += usize::from(is_external);
            if item.participates() {
                missing_metadata |= item.points_possible.is_none()
                    || item.omit_from_final_grade.is_none()
                    || item.grading_type.is_none();
                if item.grading_type.as_deref() == Some("gpa_scale") {
                    unsupported.insert("An included assignment uses GPA-scale grading.".into());
                }
                if item
                    .points_possible
                    .is_some_and(|points| points < Decimal::ZERO)
                    || item
                        .submission
                        .as_ref()
                        .filter(|row| row.posted_at.is_some())
                        .and_then(|row| row.score)
                        .zip(item.points_possible)
                        .is_some_and(|(score, points)| score > points || score < Decimal::ZERO)
                {
                    unsupported.insert(
                        "An included assignment has points outside the supported bounds.".into(),
                    );
                }
                if item
                    .submission
                    .as_ref()
                    .and_then(|sub| sub.points_deducted)
                    .is_some_and(|points| points > Decimal::ZERO)
                {
                    unsupported.insert(
                        "Canvas reports automatic late or missing deductions on recorded work."
                            .into(),
                    );
                }
            }
            let group = item.assignment_group_id.0;
            if let std::collections::btree_map::Entry::Vacant(entry) = normal_groups.entry(group) {
                linked_groups = false;
                entry.insert(Group {
                    id: group.to_string(),
                    title: format!("Canvas group {group}"),
                    weight_percent: None,
                });
            }
            let id = item.id.0;
            let item = item.into_assignment(now, is_external);
            if item.submission.state == SubmissionState::Unknown {
                unidentified_submissions += 1;
            }
            if items.insert(id, item).is_some() {
                assignment_issue.get_or_insert(Issue::InvalidResponse);
            }
        }
        let assignment_count = items.len();
        sources.insert(
            "assignments".into(),
            observed(assignment_issue, Some(assignment_count)),
        );
        sources.insert(
            "submissions".into(),
            if assignment_issue.is_some() {
                source(
                    "partial_assignment_scan",
                    Some(assignment_count.saturating_sub(unidentified_submissions)),
                )
            } else if unidentified_submissions > 0 {
                source(
                    "some_states_unconfirmed",
                    Some(assignment_count - unidentified_submissions),
                )
            } else {
                source("complete", Some(assignment_count))
            },
        );
        if external_count > 0 {
            sources.insert(
                "external_tools".into(),
                source("external_content_not_read", Some(external_count)),
            );
        }
        let (late_state, late_unsupported) = late_policy(&self.client, &prefix, selection);
        sources.insert("late_policy".into(), late_state);
        if late_unsupported {
            unsupported
                .insert("Automatic late or missing Canvas deductions are unsupported.".into());
        }
        let (period_state, periods_unsupported) = grading_periods(&self.client, &prefix, selection);
        sources.insert("grading_periods".into(), period_state);
        if periods_unsupported {
            unsupported.insert("Canvas uses weighted or multiple grading periods.".into());
        }
        let (letter_cutoffs, standard) =
            grading_standard(&self.client, &prefix, course.grading_standard_id);
        sources.insert("letter_policy".into(), standard);

        let weights = course.apply_assignment_group_weights;
        sources.insert(
            "weighting".into(),
            source(
                if weights.is_some() {
                    "complete"
                } else {
                    "unconfirmed"
                },
                None,
            ),
        );
        let grading_complete = discovery_issue.is_none()
            && group_issue.is_none()
            && linked_groups
            && group_rules_known
            && weights.is_some()
            && !missing_metadata
            && rules_known(&sources["late_policy"])
            && rules_known(&sources["grading_periods"]);
        if missing_metadata {
            sources.insert(
                "assignment_grading_metadata".into(),
                source("unconfirmed", None),
            );
        }
        let model = if weights == Some(true) {
            GradeModel::WeightedGroups
        } else {
            GradeModel::TotalPoints
        };
        // An interrupted course listing is not evidence of complete assignment visibility.
        let assignments_complete = assignment_issue.is_none() && discovery_issue.is_none();
        FixtureCourse {
            id: course.id.0.to_string(),
            title: safe_title(&course.name),
            policy: GradingPolicy {
                model, letter_cutoffs, rounding_places: None, unsupported_rules: unsupported.into_iter().collect(),
                source_label: course.grading_standard_id.map_or("Canvas course and assignment-group grading settings".into(),
                    |id| format!("Canvas course grading settings and grading standard {}", id.0)),
            },
            coverage: Coverage {
                assignments_complete, grading_complete, rubric_accessible: false,
                note: Some("Only student-visible Canvas metadata was collected. Separate endpoint reads are not a single Canvas transaction.".into()),
                sources,
                canvas_total: None,
            },
            groups: normal_groups.into_values().collect(),
            assignments: items.into_values().collect(),
        }
    }
}

fn unavailable_course(id: u64, issue: Option<Issue>) -> FixtureCourse {
    FixtureCourse {
        id: id.to_string(), title: format!("Canvas course {id}"),
        coverage: Coverage {
            assignments_complete: false, grading_complete: false, rubric_accessible: false,
            note: Some("The selected course could not be confirmed as an active student course. Historical observations retain their original capture dates.".into()),
            canvas_total: None,
            sources: BTreeMap::from([
                ("course_listing".into(), observed(issue, None)),
                ("course_access".into(), source("active_student_access_unconfirmed", None)),
            ]),
        },
        policy: GradingPolicy {
            model: GradeModel::TotalPoints, letter_cutoffs: BTreeMap::new(), rounding_places: None,
            unsupported_rules: Vec::new(), source_label: "Canvas grading policy unavailable".into(),
        },
        groups: Vec::new(), assignments: Vec::new(),
    }
}

fn late_policy(client: &Http, prefix: &str, selection: &CourseSelection) -> (SourceCoverage, bool) {
    match client.get::<LateBody>(&format!("{prefix}/late_policy")) {
        Ok(body)
            if body
                .late_policy
                .course_id
                .is_none_or(|id| id.0 == selection.id) =>
        {
            let policy = body.late_policy;
            (
                source("complete", Some(1)),
                policy.late_submission_deduction_enabled
                    || policy.missing_submission_deduction_enabled,
            )
        }
        Ok(_) => (observed(Some(Issue::InvalidResponse), None), false),
        Err(issue) => (
            confirmation(issue, selection.confirm_no_late_or_missing_deductions),
            false,
        ),
    }
}

fn grading_periods(
    client: &Http,
    prefix: &str,
    selection: &CourseSelection,
) -> (SourceCoverage, bool) {
    let periods = client.pages(
        &format!("{prefix}/grading_periods"),
        &[("per_page", PAGE_SIZE)],
        |body: PeriodsBody| body.grading_periods,
    );
    let count = periods.rows.len();
    let unsupported = count > 1
        || periods.rows.iter().any(|period| {
            period
                .weight
                .is_some_and(|weight| weight != Decimal::ZERO && weight != Decimal::ONE_HUNDRED)
        });
    let mut coverage = observed(periods.issue, Some(count));
    if let Some(issue) = periods.issue.filter(|_| count == 0) {
        coverage.user_confirmed =
            confirmation(issue, selection.confirm_single_grading_period).user_confirmed;
    }
    (coverage, unsupported)
}

fn grading_standard(
    client: &Http,
    prefix: &str,
    standard: Option<Id>,
) -> (BTreeMap<String, Decimal>, SourceCoverage) {
    let Some(id) = standard else {
        return (BTreeMap::new(), source("no_course_standard_exposed", None));
    };
    match client.get::<Standard>(&format!("{prefix}/grading_standards/{}", id.0)) {
        Ok(standard)
            if standard.id.0 == id.0
                && standard.points_based != Some(true)
                && standard
                    .scaling_factor
                    .is_none_or(|factor| factor == Decimal::ONE) =>
        {
            let count = standard.grading_scheme.len();
            let mut cutoffs = BTreeMap::new();
            for entry in standard.grading_scheme {
                let letter = entry.name.trim().to_ascii_uppercase();
                if is_letter(&letter) && (Decimal::ZERO..=Decimal::ONE).contains(&entry.value) {
                    cutoffs.insert(letter, (entry.value * Decimal::ONE_HUNDRED).normalize());
                }
            }
            if cutoffs.len() != count || count == 0 {
                (
                    BTreeMap::new(),
                    source("unsupported_letter_scheme", Some(count)),
                )
            } else {
                (cutoffs, source("complete", Some(count)))
            }
        }
        Ok(_) => (BTreeMap::new(), source("unsupported_letter_scheme", None)),
        Err(issue) => (BTreeMap::new(), observed(Some(issue), None)),
    }
}

fn active_courses(client: &Http, student: u64) -> PageScan<CourseWire> {
    let mut scan = client.pages(
        LIST_COURSES,
        &[
            ("enrollment_type", "student"),
            ("enrollment_state", "active"),
            ("state[]", "available"),
            ("per_page", PAGE_SIZE),
        ],
        |rows: Vec<CourseWire>| rows,
    );
    let mut seen = BTreeSet::new();
    scan.rows.retain(|course| {
        if !seen.insert(course.id.0) {
            scan.issue.get_or_insert(Issue::InvalidResponse);
            return false;
        }
        course.student_only(student)
    });
    scan
}

fn identity(client: &Http) -> Result<u64> {
    let result = client.get::<Identity>("/api/v1/users/self/profile");
    match result {
        Ok(profile) => Ok(profile.id.0),
        Err(Issue::Credentials) => anyhow::bail!(
            "Canvas rejected the credentials as invalid or expired. No snapshot was written."
        ),
        Err(Issue::Restricted) => anyhow::bail!(
            "Canvas restricted access to the signed-in profile. Verify campus API permission before retrying."
        ),
        Err(issue) => anyhow::bail!("Canvas identity verification failed: {issue}."),
    }
}

fn prompt_token() -> Result<String> {
    rpassword::prompt_password("Canvas access token (input hidden): ")
        .context("could not read a token from the terminal")
}

fn safe_title(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control())
        .take(180)
        .collect()
}

fn source(state: &str, records: Option<usize>) -> SourceCoverage {
    SourceCoverage {
        state: state.into(),
        records,
        user_confirmed: false,
    }
}

fn observed(issue: Option<Issue>, records: Option<usize>) -> SourceCoverage {
    source(issue.map_or("complete", Issue::code), records)
}

fn confirmation(issue: Issue, confirmed: bool) -> SourceCoverage {
    let mut coverage = observed(Some(issue), None);
    coverage.user_confirmed = confirmed && matches!(issue, Issue::Restricted | Issue::Unavailable);
    coverage
}

fn rules_known(source: &SourceCoverage) -> bool {
    source.state == "complete" || source.user_confirmed
}

fn is_letter(letter: &str) -> bool {
    matches!(
        letter.as_bytes(),
        [b'A'..=b'Z'] | [b'A'..=b'Z', b'+' | b'-']
    )
}

#[derive(Clone, Copy, Serialize)]
#[serde(transparent)]
struct Id(u64);

impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: Deserializer<'de>>(reader: D) -> std::result::Result<Self, D::Error> {
        let value = Value::deserialize(reader)?;
        let id = value
            .as_u64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()));
        id.filter(|id| *id != 0)
            .map(Self)
            .ok_or_else(|| serde::de::Error::custom("invalid Canvas ID"))
    }
}

#[derive(Deserialize)]
struct Identity {
    id: Id,
}

#[derive(Deserialize, Serialize)]
struct CourseWire {
    id: Id,
    name: String,
    #[serde(skip_serializing)]
    apply_assignment_group_weights: Option<bool>,
    #[serde(skip_serializing)]
    grading_standard_id: Option<Id>,
    #[serde(default, skip_serializing)]
    enrollments: Vec<EnrollmentWire>,
}

impl CourseWire {
    fn student_only(&self, student: u64) -> bool {
        let mut active = self.enrollments.iter().filter(|row| {
            row.enrollment_state
                .as_deref()
                .is_none_or(|state| state == "active")
        });
        let permitted = |row: &EnrollmentWire| {
            row.user_id.is_none_or(|id| id.0 == student)
                && matches!(row.kind.as_str(), "student" | "StudentEnrollment")
        };
        active.next().is_some_and(permitted) && active.all(permitted)
    }
}

#[derive(Deserialize)]
struct EnrollmentWire {
    #[serde(rename = "type")]
    kind: String,
    user_id: Option<Id>,
    enrollment_state: Option<String>,
}

#[derive(Deserialize)]
struct GroupWire {
    id: Id,
    name: String,
    group_weight: Option<Decimal>,
    #[serde(default, deserialize_with = "present_rules")]
    rules: Option<Option<GroupRules>>,
}

fn present_rules<'de, D: Deserializer<'de>>(
    reader: D,
) -> std::result::Result<Option<Option<GroupRules>>, D::Error> {
    Option::<GroupRules>::deserialize(reader).map(Some)
}

#[derive(Deserialize)]
struct GroupRules {
    drop_lowest: Option<u32>,
    drop_highest: Option<u32>,
}

#[derive(Deserialize)]
struct AssignmentWire {
    id: Id,
    assignment_group_id: Id,
    name: String,
    due_at: Option<DateTime<Utc>>,
    unlock_at: Option<DateTime<Utc>>,
    lock_at: Option<DateTime<Utc>>,
    locked_for_user: Option<bool>,
    points_possible: Option<Decimal>,
    omit_from_final_grade: Option<bool>,
    grading_type: Option<String>,
    published: Option<bool>,
    #[serde(default)]
    submission_types: Vec<String>,
    submission: Option<SubmissionWire>,
}

impl AssignmentWire {
    fn has_foreign_submission(&self, student: u64) -> bool {
        self.submission.as_ref().is_some_and(|row| {
            row.user_id.is_none_or(|id| id.0 != student)
                || row.assignment_id.is_none_or(|id| id.0 != self.id.0)
        })
    }

    fn participates(&self) -> bool {
        self.omit_from_final_grade != Some(true)
            && self.grading_type.as_deref() != Some("not_graded")
            && !self
                .submission
                .as_ref()
                .is_some_and(|row| row.excused == Some(true))
    }

    fn into_assignment(self, now: DateTime<Utc>, external: bool) -> Assignment {
        let availability = if self.lock_at.is_some_and(|date| date <= now) {
            Availability::Closed
        } else if self.unlock_at.is_some_and(|date| date > now) {
            Availability::Upcoming
        } else if self.locked_for_user == Some(true) {
            Availability::Closed
        } else if self.locked_for_user == Some(false) {
            Availability::Open
        } else {
            Availability::Unknown
        };
        let counts_toward_grade = self.participates();
        let submission = normalize_submission(self.submission, external);
        Assignment {
            id: self.id.0.to_string(),
            group_id: self.assignment_group_id.0.to_string(),
            title: safe_title(&self.name),
            points_possible: self.points_possible,
            effective_due_at: self.due_at,
            display_due_text: None,
            availability,
            counts_toward_grade,
            submission,
            due_date_claims: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
struct SubmissionWire {
    user_id: Option<Id>,
    assignment_id: Option<Id>,
    score: Option<Decimal>,
    submitted_at: Option<DateTime<Utc>>,
    posted_at: Option<DateTime<Utc>>,
    graded_at: Option<DateTime<Utc>>,
    grade_matches_current_submission: Option<bool>,
    excused: Option<bool>,
    assignment_visible: Option<bool>,
    points_deducted: Option<Decimal>,
    workflow_state: Option<String>,
}

fn normalize_submission(submission: Option<SubmissionWire>, external: bool) -> Submission {
    let (state, posted_score) = match submission {
        Some(row) if row.excused == Some(true) => (SubmissionState::Excused, None),
        Some(row) if row.grade_matches_current_submission == Some(false) => {
            (SubmissionState::Unknown, None)
        }
        Some(row) if row.score.is_some() && row.posted_at.is_some() => {
            (SubmissionState::Graded, row.score)
        }
        Some(row)
            if row.score.is_some()
                || row.posted_at.is_some()
                || row.graded_at.is_some()
                || matches!(
                    row.workflow_state.as_deref(),
                    Some("graded" | "pending_review")
                ) =>
        {
            (SubmissionState::Unknown, None)
        }
        Some(row)
            if row.submitted_at.is_some() || row.workflow_state.as_deref() == Some("submitted") =>
        {
            (SubmissionState::SubmittedUngraded, None)
        }
        Some(row) if !external && row.workflow_state.as_deref() == Some("unsubmitted") => {
            (SubmissionState::Unsubmitted, None)
        }
        None if !external => (SubmissionState::Unsubmitted, None),
        _ => (SubmissionState::Unknown, None),
    };
    Submission {
        state,
        posted_score,
        displayed_grade: None,
    }
}

#[derive(Deserialize)]
struct LateBody {
    late_policy: LatePolicy,
}

#[derive(Deserialize)]
struct LatePolicy {
    course_id: Option<Id>,
    late_submission_deduction_enabled: bool,
    missing_submission_deduction_enabled: bool,
}

#[derive(Deserialize)]
struct PeriodsBody {
    grading_periods: Vec<Period>,
}

#[derive(Deserialize)]
struct Period {
    weight: Option<Decimal>,
}

#[derive(Deserialize)]
struct Standard {
    id: Id,
    points_based: Option<bool>,
    scaling_factor: Option<Decimal>,
    grading_scheme: Vec<Cutoff>,
}

#[derive(Deserialize)]
struct Cutoff {
    name: String,
    value: Decimal,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retain_posted_zero_and_withhold_unposted_and_foreign_scores() {
        let mut raw = serde_json::json!({
            "id": 7, "assignment_group_id": 4, "name": "Demo", "omit_from_final_grade": false,
            "grading_type": "points", "points_possible": 25,
            "due_at": "2027-01-17T00:30:00Z", "locked_for_user": false,
            "submission": {"user_id": "13", "assignment_id": 7, "score": 0, "posted_at": "2027-01-16T00:30:00Z"}
        });
        let wire = |value| serde_json::from_value::<AssignmentWire>(value).unwrap();
        let now = "2027-01-15T00:00:00Z".parse().unwrap();
        assert!(wire(raw.clone()).has_foreign_submission(99));
        assert!(!wire(raw.clone()).has_foreign_submission(13));
        let item = wire(raw.clone()).into_assignment(now, false);
        assert_eq!(item.submission.posted_score, Some(Decimal::ZERO));
        assert_eq!(
            item.effective_due_at.unwrap().to_rfc3339(),
            "2027-01-17T00:30:00+00:00"
        );
        raw["submission"]["posted_at"] = Value::Null;
        let item = wire(raw).into_assignment(now, false);
        assert_eq!(item.submission.state, SubmissionState::Unknown);
        assert!(item.submission.posted_score.is_none());
    }

    #[test]
    fn student_confirmation_addresses_only_access_limited_rule_evidence() {
        assert!(rules_known(&confirmation(Issue::Restricted, true)));
        assert!(!rules_known(&confirmation(Issue::Transient, true)));
        assert!(!rules_known(&confirmation(Issue::Restricted, false)));
    }
}
