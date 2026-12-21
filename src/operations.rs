use std::{collections::{BTreeMap, BTreeSet}, path::Path};

use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};
use chrono_tz::Tz;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    grade::{self, PlanArgs, PlanIssue},
    impact::{self, ImpactScenario},
    model::{Availability, CanvasTotalBasis, ClaimKind, CourseSnapshot, ObservedAssignment, Scope, Snapshot, Source, SubmissionState, scope_id},
    semester::{self, SemesterArgs}, storage,
};

const DEFAULT_TIME_ZONE: &str = "America/New_York";
const DEADLINE_WINDOW_HOURS: i64 = 2;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkArgs {
    pub course_id: String,
    pub snapshot_id: Option<String>,
    /// An IANA time zone. Defaults to America/New_York.
    pub time_zone: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiffArgs {
    pub course_id: String,
    pub from_snapshot_id: String,
    pub to_snapshot_id: String,
    /// An IANA time zone. Defaults to America/New_York.
    pub time_zone: Option<String>,
    /// Apply the same hypothetical inputs to both snapshots.
    pub scenario: Option<ImpactScenario>,
}

pub enum Request {
    CurrentGrade { course_id: String, snapshot_id: Option<String> },
    Work(WorkArgs),
    Plan(PlanArgs),
    Diff(DiffArgs),
    Semester(SemesterArgs),
}

impl Request {
    pub fn tool_name(&self) -> &'static str {
        match self {
            Self::CurrentGrade { .. } => "current_grade",
            Self::Work(_) => "list_remaining_work",
            Self::Plan(_) => "plan_course_grade",
            Self::Diff(_) => "list_diffs",
            Self::Semester(_) => "plan_semester_gpa",
        }
    }
}

#[derive(Serialize)]
pub struct Answer {
    pub status: &'static str,
    pub snapshot_id: Option<String>,
    pub as_of: Option<DateTime<Utc>>,
    pub coverage: Option<crate::model::Coverage>,
    pub assumptions: Vec<String>,
    pub source_ids: Vec<String>,
    pub sources: Vec<Source>,
    pub summary: String,
    pub data: Value,
}

impl Answer {
    pub fn error(status: &'static str, summary: &str) -> Self {
        Self {
            status, snapshot_id: None, as_of: None, coverage: None, assumptions: Vec::new(),
            source_ids: Vec::new(), sources: Vec::new(), summary: summary.into(), data: Value::Null,
        }
    }

    fn course(
        course: &CourseSnapshot,
        status: &'static str,
        summary: String,
        assumptions: Vec<String>,
        sources: Vec<Source>,
        mut data: Value,
    ) -> Self {
        if let Some(previous) = &course.last_complete {
            data["last_complete_snapshot"] = json!({"snapshot_id": previous.id, "as_of": previous.captured_at});
        }
        Self::with_snapshot(Some(&course.snapshot), Some(course.coverage.clone()), status, summary, assumptions, sources, data)
    }

    pub(crate) fn with_snapshot(
        snapshot: Option<&Snapshot>,
        coverage: Option<crate::model::Coverage>,
        status: &'static str,
        summary: String,
        assumptions: Vec<String>,
        sources: Vec<Source>,
        data: Value,
    ) -> Self {
        let sources: BTreeMap<_, _> = sources.into_iter().map(|source| (source.id.clone(), source)).collect();
        Self {
            status, snapshot_id: snapshot.map(|snapshot| snapshot.id.clone()), as_of: snapshot.map(|snapshot| snapshot.captured_at),
            coverage, assumptions,
            source_ids: sources.keys().cloned().collect(), sources: sources.into_values().collect(),
            summary, data,
        }
    }
}

pub fn dispatch(db_path: &Path, allowed_courses: Option<&BTreeSet<String>>, request: Request) -> Result<Answer> {
    dispatch_scoped(db_path, &Scope::fixture(), allowed_courses, request)
}

pub fn dispatch_scoped(
    db_path: &Path, scope: &Scope<'_>, allowed_courses: Option<&BTreeSet<String>>, request: Request,
) -> Result<Answer> {
    if let Request::Semester(input) = &request {
        if !scope.is_fixture() {
            return Ok(Answer::error("denied", "Semester GPA planning uses synthetic snapshots in this milestone."));
        }
        return semester::run(db_path, allowed_courses, input);
    }
    let (course_id, snapshot_ids) = match &request {
        Request::CurrentGrade { course_id, snapshot_id } => (course_id, [snapshot_id.as_deref(), None]),
        Request::Work(input) => (&input.course_id, [input.snapshot_id.as_deref(), None]),
        Request::Plan(input) => (&input.course_id, [input.snapshot_id.as_deref(), None]),
        Request::Diff(input) => (&input.course_id, [Some(input.to_snapshot_id.as_str()), Some(input.from_snapshot_id.as_str())]),
        Request::Semester(_) => unreachable!("semester requests are dispatched above"),
    };
    if !scope_id(course_id) || snapshot_ids.into_iter().flatten().any(|id| !scope_id(id)) {
        return Ok(Answer::error("invalid_input", "Use a valid course and snapshot ID."));
    }
    if allowed_courses.is_some_and(|allowed| !allowed.contains(course_id)) {
        return Ok(Answer::error("denied", "This course is outside the configured scope."));
    }
    let db = storage::read_only(db_path)?;
    // Both sides of a diff and the history used for stale observations share one read transaction.
    let tx = db.unchecked_transaction()?;
    storage::ensure_scope(&tx, scope)?;
    let Some(course) = storage::load_course(&tx, scope, course_id, snapshot_ids[0])? else {
        return Ok(Answer::error("not_found", "No imported snapshot matches the course and snapshot selection."));
    };
    match &request {
        Request::CurrentGrade { .. } => Ok(current_grade(&course)),
        Request::Work(input) => Ok(with_zone(input.time_zone.as_deref(), |zone| remaining(&course, zone))),
        Request::Plan(input) => Ok(with_zone(input.time_zone.as_deref(), |zone| plan(&course, input, zone))),
        Request::Diff(input) => {
            let Some(prior) = storage::load_course(&tx, scope, course_id, Some(&input.from_snapshot_id))? else {
                return Ok(Answer::error("not_found", "No imported snapshot matches the earlier selection."));
            };
            if prior.snapshot.captured_at >= course.snapshot.captured_at {
                return Ok(Answer::error("invalid_input", "The from snapshot must precede the to snapshot."));
            }
            Ok(with_zone(input.time_zone.as_deref(), |zone| compare(&prior, &course, zone, input.scenario.as_ref())))
        }
        Request::Semester(_) => unreachable!("semester requests are dispatched above"),
    }
}

fn current_grade(course: &CourseSnapshot) -> Answer {
    let Some(total) = &course.coverage.canvas_total else {
        return Answer::course(course, "incomplete",
            format!("{} has no displayed percentage in snapshot {}. Refresh the course's Canvas Grades page with the browser extension.",
                course.title, course.snapshot.id), Vec::new(), vec![coverage_source(course)],
            json!({"course_id": course.course_id, "canvas_total": null}));
    };
    let basis = match total.basis {
        CanvasTotalBasis::GradedOnly => "based only on graded assignments",
        CanvasTotalBasis::AllAssignments => "with ungraded assignments included",
        CanvasTotalBasis::Unspecified => "with the calculation setting unconfirmed",
    };
    let letter = total.letter.as_deref().map(|letter| format!(" ({letter})")).unwrap_or_default();
    let source = course.snapshot.source(&course.course_id, "canvas_total", "displayed", "Canvas Grades total".into());
    let source_id = source.id.clone();
    Answer::course(course, "ok",
        format!("{} — Canvas displayed {}%{letter}, {basis}. Captured {}.",
            course.title, total.percent, course.snapshot.captured_at.to_rfc3339()),
        Vec::new(), vec![source], json!({
            "course_id": course.course_id,
            "canvas_total": total,
            "source_id": source_id,
        }))
}

fn with_zone(zone: Option<&str>, action: impl FnOnce(Tz) -> Answer) -> Answer {
    match zone.unwrap_or(DEFAULT_TIME_ZONE).parse::<Tz>() {
        Ok(zone) => action(zone),
        Err(_) => Answer::error("invalid_input", "Use an IANA time zone such as America/New_York."),
    }
}

#[derive(Serialize)]
struct WorkItem<'a> {
    assignment_id: &'a str,
    title: &'a str,
    effective_due_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_due_text: Option<&'a str>,
    planning_due_at: Option<String>,
    due_date_claims: Vec<Value>,
    points_possible: Option<rust_decimal::Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    posted_score: Option<rust_decimal::Decimal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    displayed_grade: Option<&'a str>,
    counts_toward_grade: bool,
    group_id: &'a str,
    state: &'static str,
    availability: Availability,
    stale: bool,
    observed_at: DateTime<Utc>,
    source_ids: Vec<String>,
    #[serde(skip)]
    sort_due: Option<DateTime<Utc>>,
}

fn assignment_view<'a>(
    course: &CourseSnapshot,
    observed: &'a ObservedAssignment,
    zone: Tz,
    sources: &mut Vec<Source>,
) -> WorkItem<'a> {
    let item = &observed.assignment;
    let observed_in = &observed.observed_in;
    let source = observed_in.source(&course.course_id, "assignment", &item.id, item.title.clone());
    let mut source_ids = vec![source.id.clone()];
    sources.push(source);
    let mut claims = Vec::new();
    let mut planning_due = item.effective_due_at;
    for claim in &item.due_date_claims {
        let kind = match claim.kind {
            ClaimKind::Syllabus => "syllabus",
            ClaimKind::PlanningOverride => {
                planning_due = Some(claim.due_at);
                "planning_override"
            }
        };
        let mut source = observed_in.source(&course.course_id, kind, &item.id, claim.source_label.clone());
        source.excerpt = claim.excerpt.clone();
        claims.push(json!({
            "kind": claim.kind, "due_at": local(claim.due_at, zone),
            "conflicts_with_effective_due_at": item.effective_due_at.is_some_and(|due| due != claim.due_at),
            "source_id": source.id,
        }));
        source_ids.push(source.id.clone());
        sources.push(source);
    }
    let stale = observed_in.id != course.snapshot.id;
    let state = match item.submission.state {
        SubmissionState::Excused => "excused",
        SubmissionState::Graded if item.submission.posted_score.is_some() || item.submission.displayed_grade.is_some() => "graded",
        SubmissionState::SubmittedUngraded => "awaiting_grade",
        SubmissionState::Unsubmitted if !stale => match item.availability {
            Availability::Open if item.effective_due_at.is_some_and(|due| due < course.snapshot.captured_at) => "actionable_overdue",
            Availability::Open => "actionable",
            Availability::Upcoming => "upcoming",
            Availability::Closed => "closed",
            Availability::Unknown => "unknown",
        },
        _ => "unknown",
    };
    WorkItem {
        assignment_id: &item.id, title: &item.title, effective_due_at: item.effective_due_at.map(|due| local(due, zone)),
        display_due_text: item.display_due_text.as_deref(),
        planning_due_at: planning_due.map(|due| local(due, zone)), due_date_claims: claims,
        points_possible: item.points_possible, posted_score: item.submission.posted_score,
        displayed_grade: item.submission.displayed_grade.as_deref(),
        counts_toward_grade: item.counts_toward_grade,
        group_id: &item.group_id, state, availability: item.availability,
        stale, observed_at: observed_in.captured_at, source_ids, sort_due: planning_due,
    }
}

fn work_view<'a>(course: &'a CourseSnapshot, zone: Tz, sources: &mut Vec<Source>) -> Vec<WorkItem<'a>> {
    let mut work: Vec<_> = course.assignments.iter()
        .map(|item| assignment_view(course, item, zone, sources)).collect();
    work.sort_by_key(|item| (item.sort_due.is_none(), item.sort_due, item.assignment_id));
    work
}

fn remaining(course: &CourseSnapshot, zone: Tz) -> Answer {
    let mut sources = vec![coverage_source(course)];
    let mut work = work_view(course, zone, &mut sources);
    work.retain(|item| !matches!(item.state, "graded" | "excused") || item.stale);
    let clusters = clusters(&work, zone);
    let mut summary = format!("{} remaining work as of {}.", course.title, local(course.snapshot.captured_at, zone));
    for item in &work {
        summary.push_str(&format!("\n- {} — {}. Effective due: {}. [{}]", item.title,
            if item.stale { "last observed before this snapshot" } else { state_label(item.state) },
            item.effective_due_at.as_deref().or(item.display_due_text).unwrap_or("unknown"), item.source_ids[0]));
    }
    if !clusters.is_empty() {
        summary.push_str("\nA deadline cluster groups work due within two hours.");
    }
    append_coverage_note(&mut summary, course);
    Answer::course(course, coverage_status(course), summary, vec![
        format!("Planning dates are shown in {zone}. Explicit planning overrides affect ordering."),
        "Deadline clusters span at most two hours from the first planning deadline.".into(),
    ], sources, json!({
        "course_id": course.course_id, "course_title": course.title, "time_zone": zone.name(),
        "items": work, "deadline_clusters": clusters,
    }))
}

fn plan(course: &CourseSnapshot, input: &PlanArgs, zone: Tz) -> Answer {
    let policy = course.snapshot.source(&course.course_id, "grading_policy", "policy", course.policy.source_label.clone());
    let policy_id = policy.id.clone();
    let mut sources = vec![policy, coverage_source(course)];
    let work = work_view(course, zone, &mut sources);
    let mut assumptions = vec![
        "Estimates apply to the visible assignments and recorded grading rules in this snapshot.".into(),
        "Unposted scenario scores are hypothetical. Posted scores are fixed.".into(),
    ];
    if course.snapshot.canvas_origin.is_some() {
        assumptions.push("Canvas estimates describe the assignments visible to this student. Unpublished work, off-platform work, and instructor adjustments can change the result.".into());
        for (feed, detail) in &course.coverage.sources {
            if detail.user_confirmed {
                let label = match feed.as_str() {
                    "late_policy" => "Student confirmed that automatic late and missing deductions do not apply.",
                    "grading_periods" => "Student confirmed that the entire course uses one grading period.",
                    "browser_grades" => "Student confirmed that the visible Grades page includes every assignment in the plan.",
                    "browser_grading_rules" => "Student confirmed that standard grading rules apply to the browser snapshot.",
                    _ => continue,
                };
                assumptions.push(label.into());
                sources.push(course.snapshot.source(&course.course_id, "user_confirmation", feed, label.into()));
            }
        }
    }
    if let Some(places) = course.policy.rounding_places {
        assumptions.push(format!("The recorded policy rounds the final percentage half up to {places} decimal places."));
    }
    if let Some(cutoff) = input.assumed_letter_cutoff {
        assumptions.push(format!("The user supplied a hypothetical letter cutoff of {cutoff}%."));
        sources.push(user_source("letter-cutoff", "User-supplied hypothetical letter cutoff".into()));
    }
    for id in input.scores.keys().filter(|id| scope_id(id)) {
        sources.push(user_source(&format!("score/{id}"), format!("User-supplied hypothetical score for {id}")));
    }
    let groups: Vec<_> = course.groups.iter().map(|group| {
        let source = course.snapshot.source(&course.course_id, "assignment_group", &group.id, group.title.clone());
        let data = json!({"id": group.id, "title": group.title, "weight_percent": group.weight_percent,
            "source_id": source.id});
        sources.push(source);
        data
    }).collect();
    let (status, mut summary, details) = match grade::calculate(course, input) {
        Ok(result) => {
            let status = if result.feasible { "ok" } else { "infeasible" };
            let mut summary = format!("{}: {:.2}% target, {:.2}%–{:.2}% achievable under the supplied assumptions.",
                course.title, result.target_percent, result.achievable_min_percent, result.achievable_max_percent);
            if let Some(minimum) = &result.minimum {
                let title = work.iter().find(|item| item.assignment_id == minimum.score.assignment_id.as_str())
                    .map_or(minimum.score.assignment_id.as_str(), |item| item.title);
                let percent = minimum.required_percent_of_item.map(|value| format!(" ({value:.2}%)"))
                    .unwrap_or_default();
                summary.push_str(&format!(" {title} would require {} of {} points{percent}{}.",
                    minimum.score.points, minimum.score.points_possible,
                    if minimum.attainable { "" } else { " (infeasible)" }));
            }
            if let Some(note) = result.minimum_note {
                summary.push(' ');
                summary.push_str(note);
            }
            if !result.feasible && result.minimum.as_ref().is_none_or(|minimum| minimum.attainable) {
                summary.push_str(" The target is infeasible under these bounds.");
            }
            if !result.supplied_scores.is_empty() {
                summary.push_str("\nHypothetical scores supplied: ");
                summary.push_str(&scenario_scores(&result.supplied_scores, &work));
                summary.push('.');
            }
            if let Some(equal) = &result.equal_percentage {
                summary.push_str(&format!("\nEqual-percentage scenario ({:.2}% final): {}.",
                    equal.rounded.final_percent, scenario_scores(&equal.rounded.scores, &work)));
            }
            for alternative in &result.alternatives {
                summary.push_str(&format!("\nAlternative ({:.2}% final): {}.",
                    alternative.final_percent, scenario_scores(&alternative.scores, &work)));
            }
            if result.multiple_combinations {
                summary.push_str("\nMultiple score combinations meet the target.");
            }
            (status, summary, json!({"plan": result}))
        }
        Err(PlanIssue::Input(reason)) => ("invalid_input", reason.into(), Value::Null),
        Err(PlanIssue::Incomplete(reasons)) =>
            ("incomplete", reasons.join(" "), json!({"inputs_to_confirm": reasons})),
        Err(PlanIssue::Unsupported(reasons)) =>
            ("unsupported", format!("Confirm the grading rules. {}", reasons.join(" ")),
                json!({"inputs_to_confirm": reasons})),
    };
    summary.push_str(&format!(" Grading policy: {} [{}].", course.policy.source_label, policy_id));
    for item in work.iter().filter(|item| !matches!(item.state, "graded" | "excused")) {
        summary.push_str(&format!("\n- {} — effective due {} [{}].", item.title,
            item.effective_due_at.as_deref().or(item.display_due_text).unwrap_or("unknown"), item.source_ids[0]));
    }
    append_coverage_note(&mut summary, course);
    Answer::course(course, status, summary, assumptions, sources, json!({
        "course_id": course.course_id, "course_title": course.title, "grading_policy_source_id": policy_id,
        "assignments": work, "groups": groups, "time_zone": zone.name(), "grade": details,
    }))
}

fn scenario_scores(scores: &[grade::HypotheticalScore], work: &[WorkItem<'_>]) -> String {
    scores.iter().map(|score| {
        let title = work.iter().find(|item| item.assignment_id == score.assignment_id.as_str())
            .map_or(score.assignment_id.as_str(), |item| item.title);
        format!("{title} {}/{}", score.points, score.points_possible)
    }).collect::<Vec<_>>().join(", ")
}

fn compare(prior: &CourseSnapshot, current: &CourseSnapshot, zone: Tz, scenario: Option<&ImpactScenario>) -> Answer {
    let mut sources = vec![coverage_source(prior), coverage_source(current)];
    let before: BTreeMap<_, _> = prior.assignments.iter().map(|item| (item.assignment.id.as_str(), item)).collect();
    let after: BTreeMap<_, _> = current.assignments.iter().map(|item| (item.assignment.id.as_str(), item)).collect();
    let mut changes = Vec::new();
    let mut summary = format!("{} changes from {} to {}.", current.title, prior.snapshot.id, current.snapshot.id);
    for (id, old) in &before {
        match after.get(id) {
            Some(new) if new.observed_in.id != current.snapshot.id => {
                let view = assignment_view(prior, old, zone, &mut sources);
                summary.push_str(&format!("\n- {} was not observed in the incomplete scan. Last seen {}.",
                    view.title, local(view.observed_at, zone)));
                changes.push(json!({"kind": "observation_missing", "before": view}));
            }
            Some(new) if old.assignment.effective_due_at != new.assignment.effective_due_at
                || (old.assignment.effective_due_at.is_none() && new.assignment.effective_due_at.is_none()
                    && old.assignment.display_due_text != new.assignment.display_due_text) => {
                let previous = assignment_view(prior, old, zone, &mut sources);
                let next = assignment_view(current, new, zone, &mut sources);
                let text_only = old.assignment.effective_due_at.is_none() && new.assignment.effective_due_at.is_none();
                let (kind, label) = if text_only { ("displayed_due_text_changed", "displayed deadline") }
                    else { ("effective_due_date_changed", "effective deadline") };
                summary.push_str(&format!("\n- {} {label}: {} → {}.", next.title,
                    previous.effective_due_at.as_deref().or(previous.display_due_text).unwrap_or("unknown"),
                    next.effective_due_at.as_deref().or(next.display_due_text).unwrap_or("unknown")));
                if let Some(claim) = next.due_date_claims.iter().find(|claim| {
                    claim["kind"] == "syllabus" && claim["conflicts_with_effective_due_at"] == true
                }) {
                    summary.push_str(&format!(" The syllabus still gives a different date [{}].",
                        claim["source_id"].as_str().unwrap_or_default()));
                }
                changes.push(json!({"kind": kind, "before": previous, "after": next}));
            }
            None => {
                let known_removal = prior.coverage.assignments_complete && current.coverage.assignments_complete;
                let view = assignment_view(prior, old, zone, &mut sources);
                let kind = if known_removal { "removed_from_visible_set" } else { "observation_missing" };
                summary.push_str(&format!("\n- {} {}.", view.title,
                    if known_removal { "left the visible assignment set" } else { "is absent from a comparison with incomplete coverage" }));
                changes.push(json!({"kind": kind, "before": view}));
            }
            _ => {}
        }
    }
    for (id, item) in &after {
        if !before.contains_key(id) && item.observed_in.id == current.snapshot.id {
            let view = assignment_view(current, item, zone, &mut sources);
            let possible_addition = prior.coverage.assignments_complete && current.coverage.assignments_complete;
            let kind = if possible_addition { "added_to_visible_set" } else { "newly_observed" };
            summary.push_str(&format!("\n- {} {}.", view.title,
                if possible_addition { "entered the visible assignment set" } else { "was newly observed" }));
            changes.push(json!({"kind": kind, "after": view}));
        }
    }
    if prior.coverage.rubric_accessible != current.coverage.rubric_accessible {
        summary.push_str(if current.coverage.rubric_accessible {
            "\n- Rubric access is now available."
        } else {
            "\n- Rubric access is now unavailable."
        });
        changes.push(json!({"kind": "rubric_access_changed", "before": prior.coverage.rubric_accessible,
            "after": current.coverage.rubric_accessible, "source_ids": [coverage_source(prior).id, coverage_source(current).id]}));
    }
    let order = work_view(current, zone, &mut sources);
    let prior_order = work_view(prior, zone, &mut sources);
    let current_clusters = clusters(&order, zone);
    if current_clusters != clusters(&prior_order, zone) && !current_clusters.is_empty() {
        let titles: Vec<_> = current_clusters.iter().flat_map(|cluster| cluster["assignments"].as_array())
            .flatten().filter_map(|item| item["title"].as_str()).collect();
        summary.push_str(&format!("\nCurrent deadline cluster: {}.", titles.join(", ")));
    }
    append_coverage_note(&mut summary, current);
    let grade_impact = impact::compare(prior, current, scenario, &mut sources, &mut changes, &mut summary);
    let status = if coverage_status(prior) == "partial" { "partial" } else { coverage_status(current) };
    Answer::course(current, status, summary, vec![format!("Deadline ordering uses {zone}.")], sources, json!({
        "course_id": current.course_id, "from_snapshot_id": prior.snapshot.id, "from_as_of": prior.snapshot.captured_at,
        "from_coverage": prior.coverage, "changes": changes, "grade_impact": grade_impact,
        "prior_action_order": action_ids(&prior_order), "current_action_order": action_ids(&order),
        "deadline_clusters": current_clusters, "time_zone": zone.name(),
    }))
}

fn action_ids(items: &[WorkItem<'_>]) -> Vec<String> {
    items.iter().filter(|item| actionable(item)).map(|item| item.assignment_id.to_owned()).collect()
}

fn clusters(items: &[WorkItem<'_>], zone: Tz) -> Vec<Value> {
    let actionable: Vec<_> = items.iter().filter(|item| actionable(item))
        .filter_map(|item| item.sort_due.map(|due| (item, due))).collect();
    let mut clusters = Vec::new();
    let mut first = 0;
    while first < actionable.len() {
        let start = actionable[first].1;
        let end = first + actionable[first..].iter().take_while(|(_, date)| *date - start <= TimeDelta::hours(DEADLINE_WINDOW_HOURS)).count();
        if end - first > 1 {
            let assignments: Vec<_> = actionable[first..end].iter().map(|(item, due)| {
                json!({"id": item.assignment_id, "title": item.title, "planning_due_at": local(*due, zone)})
            }).collect();
            clusters.push(json!({"first_due_at": local(start, zone), "assignments": assignments}));
        }
        first = end;
    }
    clusters
}

fn actionable(item: &WorkItem<'_>) -> bool {
    !item.stale && matches!(item.state, "actionable" | "actionable_overdue" | "upcoming")
}

fn coverage_source(course: &CourseSnapshot) -> Source {
    let mut source = course.snapshot.source(&course.course_id, "coverage", "scan", "Fixture coverage".into());
    source.excerpt = course.coverage.note.clone();
    source
}

pub(crate) fn user_source(id: &str, label: String) -> Source {
    Source { id: format!("user/{id}"), snapshot_id: None, as_of: None, kind: "user_input", label, excerpt: None, url: None }
}

fn coverage_status(course: &CourseSnapshot) -> &'static str {
    if course.coverage.assignments_complete && course.coverage.grading_complete { "ok" } else { "partial" }
}

fn append_coverage_note(summary: &mut String, course: &CourseSnapshot) {
    if coverage_status(course) == "partial" {
        summary.push_str("\nCoverage is incomplete. Earlier observations keep their original dates.");
    }
    if !course.coverage.rubric_accessible {
        summary.push_str("\nThe rubric is unavailable in this snapshot.");
    }
    if course.snapshot.canvas_origin.is_some() {
        if let Some(previous) = &course.last_complete {
            summary.push_str(&format!("\nLast complete read {} ({}) is available as a historical snapshot.",
                previous.id, previous.captured_at.to_rfc3339()));
        }
        for (feed, record) in &course.coverage.sources {
            if record.state != "complete" && feed != "rubrics" {
                summary.push_str(&format!("\nCanvas {} coverage is {}{}.", feed.replace('_', " "),
                    record.state.replace('_', " "),
                    if record.user_confirmed { " with a separately supplied confirmation" } else { "" }));
            }
        }
    }
}

fn state_label(state: &str) -> &str {
    match state {
        "actionable" => "open for action",
        "actionable_overdue" => "overdue and open for action",
        "awaiting_grade" => "submitted and awaiting grading",
        "upcoming" => "upcoming",
        "closed" => "closed",
        _ => "state unknown",
    }
}

fn local(date: DateTime<Utc>, zone: Tz) -> String {
    date.with_timezone(&zone).to_rfc3339()
}
