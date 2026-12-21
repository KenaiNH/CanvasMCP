use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

pub const DEMO_INSTANCE: &str = "synthetic-canvas";
pub const DEMO_STUDENT: &str = "demo-student";
pub const DEMO_COURSES: [&str; 3] = ["points-demo", "weighted-demo", "partial-demo"];

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixture {
    pub schema_version: u16,
    pub instance_id: String,
    pub student_id: String,
    pub snapshot_id: String,
    pub captured_at: DateTime<Utc>,
    pub courses: Vec<FixtureCourse>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureCourse {
    pub id: String,
    pub title: String,
    pub coverage: Coverage,
    pub policy: GradingPolicy,
    pub groups: Vec<Group>,
    pub assignments: Vec<Assignment>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    pub assignments_complete: bool,
    pub grading_complete: bool,
    pub rubric_accessible: bool,
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, SourceCoverage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas_total: Option<CanvasTotal>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanvasTotal {
    pub percent: Decimal,
    pub letter: Option<String>,
    pub basis: CanvasTotalBasis,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanvasTotalBasis {
    GradedOnly,
    AllAssignments,
    Unspecified,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceCoverage {
    pub state: String,
    pub records: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub user_confirmed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GradingPolicy {
    pub model: GradeModel,
    #[serde(default)]
    pub letter_cutoffs: BTreeMap<String, Decimal>,
    pub rounding_places: Option<u32>,
    #[serde(default)]
    pub unsupported_rules: Vec<String>,
    pub source_label: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GradeModel {
    TotalPoints,
    WeightedGroups,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub id: String,
    pub title: String,
    pub weight_percent: Option<Decimal>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub id: String,
    pub group_id: String,
    pub title: String,
    pub points_possible: Option<Decimal>,
    pub effective_due_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_due_text: Option<String>,
    pub availability: Availability,
    pub counts_toward_grade: bool,
    pub submission: Submission,
    #[serde(default)]
    pub due_date_claims: Vec<DueDateClaim>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Open,
    Upcoming,
    Closed,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    pub state: SubmissionState,
    pub posted_score: Option<Decimal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub displayed_grade: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionState {
    Unsubmitted,
    SubmittedUngraded,
    Graded,
    Excused,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DueDateClaim {
    pub kind: ClaimKind,
    pub due_at: DateTime<Utc>,
    pub source_label: String,
    pub excerpt: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimKind {
    Syllabus,
    PlanningOverride,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub id: String,
    pub captured_at: DateTime<Utc>,
    pub canvas_origin: Option<String>,
}

#[derive(Debug)]
pub struct ObservedAssignment {
    pub assignment: Assignment,
    pub observed_in: Snapshot,
}

#[derive(Debug)]
pub struct CourseSnapshot {
    pub snapshot: Snapshot,
    pub course_id: String,
    pub title: String,
    pub coverage: Coverage,
    pub policy: GradingPolicy,
    pub groups: Vec<Group>,
    pub assignments: Vec<ObservedAssignment>,
    pub last_complete: Option<Snapshot>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Source {
    pub id: String,
    pub snapshot_id: Option<String>,
    pub as_of: Option<DateTime<Utc>>,
    pub kind: &'static str,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl Snapshot {
    pub fn source(&self, course_id: &str, kind: &'static str, key: &str, label: String) -> Source {
        let url = self.canvas_origin.as_deref().and_then(|origin| match kind {
            "assignment" => Some(format!("{origin}/courses/{course_id}/assignments/{key}")),
            "grading_policy" | "assignment_group" | "canvas_total" => Some(format!("{origin}/courses/{course_id}/grades")),
            _ => None,
        });
        Source {
            id: format!("{}/{course_id}/{kind}/{key}", self.id),
            snapshot_id: Some(self.id.clone()),
            as_of: Some(self.captured_at),
            kind,
            label,
            excerpt: None,
            url,
        }
    }
}

pub struct Scope<'a> {
    pub instance_id: &'a str,
    pub student_id: &'a str,
}

impl Scope<'_> {
    pub fn fixture() -> Scope<'static> {
        Scope { instance_id: DEMO_INSTANCE, student_id: DEMO_STUDENT }
    }

    pub fn is_fixture(&self) -> bool {
        self.instance_id == DEMO_INSTANCE && self.student_id == DEMO_STUDENT
    }
}

pub fn scope_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}
