use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::Result;
use num_rational::BigRational as Ratio;
use num_traits::Zero;
use rust_decimal::Decimal;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    grade::{self, GradePlan, PlanArgs, PlanIssue, decimal, number},
    model::{Availability, ClaimKind, CourseSnapshot, Source, SubmissionState, scope_id},
    operations::{Answer, user_source},
    storage,
};

const MAX_COURSES: usize = 12;
const MAX_LETTERS: usize = 16;
const MAX_SCENARIOS: usize = 10;
const MAX_SEARCH_NODES: usize = 10_000;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SemesterArgs {
    pub profile: SemesterProfile,
    /// Select one snapshot shared by the included fixture courses.
    pub snapshot_id: Option<String>,
    #[schemars(with = "f64")]
    pub target_gpa: Decimal,
    /// Maximum number of example combinations. Defaults to three.
    pub max_scenarios: Option<usize>,
    /// Select one available letter per included semester course to translate into assignment scores.
    pub selected_letters: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SemesterProfile {
    pub semester_id: String,
    /// Grade points per letter. Provide the scale explicitly.
    #[schemars(with = "Option<BTreeMap<String, f64>>")]
    pub grade_scale: Option<BTreeMap<String, Decimal>>,
    /// Display precision only. The target comparison uses the unrounded GPA. Default is two.
    pub rounding_places: Option<u32>,
    pub courses: Vec<SemesterCourse>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SemesterCourse {
    pub id: String,
    pub title: String,
    /// Include or exclude this course using the semester's rules.
    pub inclusion: Option<Inclusion>,
    /// Explain an explicit exclusion, such as pass/fail, withdrawal, or a repeat exclusion.
    pub exclusion_reason: Option<String>,
    #[schemars(with = "Option<f64>")]
    pub credit_hours: Option<Decimal>,
    /// Omit for a manually supplied course.
    pub canvas_course_id: Option<String>,
    /// Hold this course at a projected letter. Required for manually supplied courses.
    pub projected_letter: Option<String>,
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, f64>")]
    pub scores: BTreeMap<String, Decimal>,
    pub solve_for: Option<String>,
    #[schemars(with = "Option<f64>")]
    pub score_increment: Option<Decimal>,
    /// Optional study effort in minutes by assignment ID.
    #[serde(default)]
    pub effort_minutes: BTreeMap<String, u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Inclusion {
    Include,
    Exclude,
}

struct Choice {
    letter: String,
    points: Decimal,
    plan: Option<GradePlan>,
}

struct CourseOptions<'a> {
    entry: &'a SemesterCourse,
    credits: Decimal,
    course: Option<CourseSnapshot>,
    choices: Vec<Choice>,
    upper_bound_known: bool,
}

pub fn run(
    path: &Path,
    allow: Option<&BTreeSet<String>>,
    request: &SemesterArgs,
) -> Result<Answer> {
    let profile = &request.profile;
    let limit = request.max_scenarios.unwrap_or(3);
    let places = profile.rounding_places.unwrap_or(2);
    let mut ids = BTreeSet::new();
    let mut linked = BTreeSet::new();
    if !scope_id(&profile.semester_id)
        || profile.courses.is_empty()
        || profile.courses.len() > MAX_COURSES
        || !(1..=MAX_SCENARIOS).contains(&limit)
        || places > 6
        || request.target_gpa < Decimal::ZERO
        || request
            .snapshot_id
            .as_deref()
            .is_some_and(|id| !scope_id(id))
    {
        return Ok(invalid(
            "Use a valid semester and snapshot ID, 1–12 courses, 1–10 examples, 0–6 rounding places, and a nonnegative GPA target.",
        ));
    }
    for entry in &profile.courses {
        if !scope_id(&entry.id) || !ids.insert(&entry.id) {
            return Ok(invalid("Semester course IDs must be valid and unique."));
        }
        if let Some(id) = &entry.canvas_course_id {
            if !scope_id(id) || !linked.insert(id) {
                return Ok(invalid(
                    "Fixture course IDs must be valid and unique in the profile.",
                ));
            }
            if allow.is_some_and(|set| !set.contains(id)) {
                return Ok(Answer::error(
                    "denied",
                    "A linked semester course is outside the configured demo scope.",
                ));
            }
        } else if !entry.scores.is_empty()
            || entry.solve_for.is_some()
            || entry.score_increment.is_some()
            || !entry.effort_minutes.is_empty()
        {
            return Ok(invalid(
                "Assignment assumptions require a linked fixture course.",
            ));
        }
    }
    let scale = profile
        .grade_scale
        .as_ref()
        .filter(|scale| !scale.is_empty());
    if let Some(scale) = scale {
        if scale.len() > MAX_LETTERS
            || scale
                .iter()
                .any(|(letter, points)| !valid_letter(letter) || *points < Decimal::ZERO)
        {
            return Ok(invalid(
                "Use up to 16 uppercase letter grades mapped to nonnegative grade points.",
            ));
        }
    }

    let mut sources = vec![user_source(
        "semester/profile",
        "User-supplied semester membership, credits, and inclusion".into(),
    )];
    if scale.is_some() {
        sources.push(user_source(
            "semester/scale",
            "User-supplied letter-to-grade-point scale".into(),
        ));
    }
    let mut excluded = Vec::new();
    let mut omitted = Vec::new();
    let mut options = Vec::new();
    let mut coverage = BTreeMap::new();
    let mut snapshot = None;
    let need_database = scale.is_some()
        && request.snapshot_id.is_some()
        && profile.courses.iter().any(|entry| {
            entry.inclusion == Some(Inclusion::Include)
                && entry
                    .credit_hours
                    .is_some_and(|credits| credits > Decimal::ZERO)
                && entry.canvas_course_id.is_some()
        });
    let database = need_database
        .then(|| storage::read_only(path))
        .transpose()?;
    let tx = database
        .as_ref()
        .map(|db| db.unchecked_transaction())
        .transpose()?;
    for entry in &profile.courses {
        sources.push(user_source(
            &format!("semester/course/{}", entry.id),
            format!("User-supplied profile for {}", entry.title),
        ));
        match entry.inclusion {
            Some(Inclusion::Exclude) => {
                if let Some(reason) = entry
                    .exclusion_reason
                    .as_deref()
                    .filter(|reason| !reason.trim().is_empty())
                {
                    excluded.push(
                        json!({"course_id": entry.id, "title": entry.title, "reason": reason}),
                    );
                } else {
                    omit(
                        &mut omitted,
                        entry,
                        vec!["Supply the reason for the explicit GPA exclusion.".into()],
                    );
                }
                continue;
            }
            None => {
                omit(
                    &mut omitted,
                    entry,
                    vec!["Specify whether this course counts toward the semester GPA.".into()],
                );
                continue;
            }
            Some(Inclusion::Include) => {}
        }
        let mut missing = Vec::new();
        if entry
            .credit_hours
            .is_none_or(|credits| credits <= Decimal::ZERO)
        {
            missing.push("Supply positive GPA credit hours.".into());
        }
        if scale.is_none() {
            missing.push("Supply the semester letter-to-grade-point scale.".into());
        }
        if entry.canvas_course_id.is_some() && request.snapshot_id.is_none() {
            missing.push("Select a snapshot for the linked fixture course.".into());
        }
        if entry.canvas_course_id.is_none() && entry.projected_letter.is_none() {
            missing.push("Supply the projected letter for the manually entered course.".into());
        }
        let (Some(credits), Some(scale)) = (entry.credit_hours, scale) else {
            omit(&mut omitted, entry, missing);
            continue;
        };
        if !missing.is_empty() {
            omit(&mut omitted, entry, missing);
            continue;
        }
        let course = if let Some(id) = &entry.canvas_course_id {
            let Some(course) = storage::load_course(
                tx.as_ref()
                    .expect("linked included courses use a read transaction"),
                &crate::model::Scope::fixture(),
                id,
                request.snapshot_id.as_deref(),
            )?
            else {
                omit(
                    &mut omitted,
                    entry,
                    vec!["The linked course is absent from this snapshot.".into()],
                );
                continue;
            };
            snapshot = Some(course.snapshot.clone());
            coverage.insert(id.clone(), course.coverage.clone());
            sources.push(policy_source(&course));
            Some(course)
        } else {
            None
        };
        match choices(entry, course.as_ref(), scale) {
            Ok((choices, upper_bound_known)) => options.push(CourseOptions {
                entry,
                credits,
                course,
                choices,
                upper_bound_known,
            }),
            Err(reasons) => omit(&mut omitted, entry, reasons),
        }
    }
    let assumptions = vec![
        "Only explicitly included courses count toward the GPA. Grade points are weighted by GPA credit hours.".into(),
        "Manual letters are user projections. Linked course letters are minimum targets under the recorded course policy; actual course grades may be higher.".into(),
        format!("GPA is displayed half up to {places} decimal places. Target comparisons use the unrounded GPA."),
        "Action order uses planning deadlines first and potential course grade impact to break deadline ties. Effort is shown when supplied.".into(),
    ];
    let mut data = json!({
        "semester_id": profile.semester_id, "target_gpa": request.target_gpa,
        "omitted_courses": omitted, "excluded_courses": excluded, "course_coverage": coverage,
        "scenarios": [], "selected": null,
    });
    if !omitted.is_empty() || options.is_empty() {
        let summary = if omitted.is_empty() {
            "Include a course with positive GPA credits to calculate a semester GPA.".into()
        } else {
            let mut summary = String::from("Semester GPA needs more inputs.");
            for item in &omitted {
                let title = item["title"].as_str().unwrap_or_default();
                let reasons = item["inputs_to_confirm"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ");
                summary.push_str(&format!("\n- {title}. {reasons}"));
            }
            summary
        };
        return Ok(Answer::with_snapshot(
            snapshot.as_ref(),
            None,
            "incomplete",
            summary,
            assumptions,
            sources,
            data,
        ));
    }

    let credits = options
        .iter()
        .map(|course| decimal(course.credits))
        .sum::<Ratio>();
    let required = decimal(request.target_gpa) * &credits;
    let mut suffix_max = vec![Ratio::zero(); options.len() + 1];
    for (index, course) in options.iter().enumerate().rev() {
        let best = course
            .choices
            .last()
            .expect("each included course has at least one choice");
        suffix_max[index] = &suffix_max[index + 1] + decimal(course.credits) * decimal(best.points);
    }
    let upper_bound_known = options.iter().all(|course| course.upper_bound_known);
    let mut search = Search {
        courses: &options,
        suffix_max: &suffix_max,
        required: &required,
        limit: limit + 1,
        visited: 0,
        truncated: false,
        results: Vec::new(),
    };
    search.walk(&mut Vec::new(), &Ratio::zero());
    let bounded = search.truncated || search.results.len() > limit;
    search.results.truncate(limit);
    let selected = if let Some(letters) = &request.selected_letters {
        let Some(selected) = select(&options, letters) else {
            return Ok(invalid(
                "Select one attainable letter per included course using its semester course ID.",
            ));
        };
        Some(selected)
    } else {
        search.results.first().cloned()
    };
    let examples: Vec<_> = search
        .results
        .iter()
        .map(|indices| combination(&options, indices, &credits, &required, places))
        .collect();
    let status = if !examples.is_empty() {
        "ok"
    } else if bounded || !upper_bound_known {
        "incomplete"
    } else {
        "infeasible"
    };
    data["included_credits"] = json!(number(&credits));
    data["scenarios"] = json!(examples);
    data["maximum_known_target_gpa"] = json!(number(&(&suffix_max[0] / &credits)));
    data["upper_bound_confirmed"] = json!(upper_bound_known);
    data["search"] = json!({"visited_nodes": search.visited, "max_nodes": MAX_SEARCH_NODES, "example_limit": limit, "truncated": bounded});
    let mut summary = match status {
        "ok" => format!(
            "Found {} example combinations meeting a {:.2} semester GPA target.",
            examples.len(),
            request.target_gpa
        ),
        "infeasible" => format!(
            "The highest reachable GPA target is {:.2} under the supplied assumptions.",
            number(&(&suffix_max[0] / &credits))
        ),
        _ => "No matching combination was found in the confirmed course cutoffs and search bounds."
            .into(),
    };
    if let Some(indices) = selected {
        let mut result = combination(&options, &indices, &credits, &required, places);
        let projected = result["projected_gpa"]
            .as_f64()
            .expect("projected GPA is numeric");
        summary.push_str(&format!(
            "\nSelected combination projects {:.precision$} GPA.",
            projected,
            precision = places as usize
        ));
        let mut allocations = Vec::new();
        let mut actions = Vec::new();
        for (course, index) in options.iter().zip(indices) {
            let choice = &course.choices[index];
            if let (Some(snapshot_course), Some(plan)) = (&course.course, &choice.plan) {
                let policy = policy_source(snapshot_course);
                let assignment_sources: Vec<_> = snapshot_course
                    .assignments
                    .iter()
                    .filter(|item| {
                        item.assignment.counts_toward_grade
                            && item.assignment.submission.state != SubmissionState::Excused
                    })
                    .map(|item| {
                        item.observed_in.source(
                            &snapshot_course.course_id,
                            "assignment",
                            &item.assignment.id,
                            item.assignment.title.clone(),
                        )
                    })
                    .collect();
                allocations.push(json!({"course_id": course.entry.id, "letter": choice.letter,
                    "grading_policy_source_id": policy.id,
                    "assignment_source_ids": assignment_sources.iter().map(|source| &source.id).collect::<Vec<_>>(),
                    "plan": plan}));
                sources.extend(assignment_sources);
                add_actions(course, snapshot_course, plan, &mut sources, &mut actions);
                if let Some(minimum) = &plan.minimum {
                    summary.push_str(&format!(
                        "\n- {} {} requires {} of {} points on {}.",
                        course.entry.title,
                        choice.letter,
                        minimum.score.points,
                        minimum.score.points_possible,
                        minimum.score.assignment_id
                    ));
                }
            }
        }
        actions.sort_by(|a, b| {
            a.due
                .is_none()
                .cmp(&b.due.is_none())
                .then(a.due.cmp(&b.due))
                .then(b.impact.total_cmp(&a.impact))
                .then(a.key.cmp(&b.key))
        });
        if let Some(action) = actions.first() {
            let title = action.data["title"].as_str().unwrap_or_default();
            let deadline = action.data["planning_due_at"]
                .as_str()
                .unwrap_or("unconfirmed");
            summary.push_str(&format!("\nFirst in the action order: {title}. Planning deadline {deadline}. Up to {:.2} course percentage points.",
                action.impact));
            if let Some(minutes) = action.data["effort_minutes"].as_u64() {
                summary.push_str(&format!(" User-estimated effort {minutes} minutes."));
            }
        }
        result["assignment_targets"] = json!(allocations);
        result["action_order"] = json!(
            actions
                .into_iter()
                .map(|action| action.data)
                .collect::<Vec<_>>()
        );
        data["selected"] = result;
    }
    Ok(Answer::with_snapshot(
        snapshot.as_ref(),
        None,
        status,
        summary,
        assumptions,
        sources,
        data,
    ))
}

fn choices(
    entry: &SemesterCourse,
    course: Option<&CourseSnapshot>,
    scale: &BTreeMap<String, Decimal>,
) -> std::result::Result<(Vec<Choice>, bool), Vec<String>> {
    let projected = entry.projected_letter.as_deref();
    if projected.is_some_and(|letter| !scale.contains_key(letter)) {
        return Err(vec![
            "Supply grade points for the projected letter in the semester scale.".into(),
        ]);
    }
    let Some(course) = course else {
        let letter = projected.expect("manually entered courses have a projected letter");
        return Ok((
            vec![Choice {
                letter: letter.into(),
                points: scale[letter],
                plan: None,
            }],
            true,
        ));
    };
    let mut cutoffs: Vec<_> = course.policy.letter_cutoffs.iter().collect();
    cutoffs.sort_by(|a, b| a.1.cmp(b.1).then(a.0.cmp(b.0)));
    if cutoffs
        .iter()
        .any(|(letter, _)| !scale.contains_key(*letter))
    {
        return Err(vec![
            "Provide grade points for each confirmed course-policy letter.".into(),
        ]);
    }
    if cutoffs.windows(2).any(|pair| {
        let (left_letter, left_cutoff) = pair[0];
        let (right_letter, right_cutoff) = pair[1];
        scale[left_letter] > scale[right_letter]
            || (left_cutoff == right_cutoff && scale[left_letter] != scale[right_letter])
    }) {
        return Err(vec![
            "Confirm a grade-point scale that agrees with the ordering of the course cutoffs."
                .into(),
        ]);
    }
    let mut options = Vec::new();
    for (letter, _) in cutoffs {
        if projected.is_some_and(|fixed| fixed != letter) {
            continue;
        }
        let mut input = PlanArgs::for_course(course);
        input.target_letter = Some(letter.clone());
        input.scores = entry.scores.clone();
        input.solve_for = entry.solve_for.clone();
        input.score_increment = entry.score_increment;
        match grade::calculate(course, &input) {
            Ok(plan) if plan.feasible => options.push(Choice {
                letter: letter.clone(),
                points: scale[letter],
                plan: Some(plan),
            }),
            Ok(_) => {}
            Err(PlanIssue::Incomplete(reasons) | PlanIssue::Unsupported(reasons)) => {
                return Err(reasons);
            }
            Err(PlanIssue::Input(reason)) => return Err(vec![reason.into()]),
        }
    }
    options.sort_by(|a, b| a.points.cmp(&b.points).then(a.letter.cmp(&b.letter)));
    let Some(best) = options.last() else {
        return Err(vec![
            "Confirm an attainable letter target and its cutoff for this linked course.".into(),
        ]);
    };
    let upper_bound_known = projected.is_some()
        || scale.iter().all(|(letter, points)| {
            course.policy.letter_cutoffs.contains_key(letter) || *points <= best.points
        });
    Ok((options, upper_bound_known))
}

struct Search<'a> {
    courses: &'a [CourseOptions<'a>],
    suffix_max: &'a [Ratio],
    required: &'a Ratio,
    limit: usize,
    visited: usize,
    truncated: bool,
    results: Vec<Vec<usize>>,
}

impl Search<'_> {
    fn walk(&mut self, path: &mut Vec<usize>, total: &Ratio) {
        if self.visited == MAX_SEARCH_NODES || self.results.len() == self.limit {
            self.truncated = true;
            return;
        }
        self.visited += 1;
        let index = path.len();
        if &(total + &self.suffix_max[index]) < self.required {
            return;
        }
        let Some(course) = self.courses.get(index) else {
            self.results.push(path.clone());
            return;
        };
        let credits = decimal(course.credits);
        for choice_index in 0..course.choices.len() {
            let points = self.courses[index].choices[choice_index].points;
            path.push(choice_index);
            self.walk(path, &(total + &credits * decimal(points)));
            path.pop();
            if self.truncated {
                break;
            }
        }
    }
}

fn select(courses: &[CourseOptions<'_>], letters: &BTreeMap<String, String>) -> Option<Vec<usize>> {
    if courses.len() != letters.len() {
        return None;
    }
    courses
        .iter()
        .map(|course| {
            let selected = letters.get(&course.entry.id)?;
            course
                .choices
                .iter()
                .position(|choice| &choice.letter == selected)
        })
        .collect()
}

fn combination(
    courses: &[CourseOptions<'_>],
    indices: &[usize],
    credits: &Ratio,
    required: &Ratio,
    places: u32,
) -> Value {
    let mut points = Ratio::zero();
    let letters: Vec<_> = courses.iter().zip(indices).map(|(course, index)| {
        let choice = &course.choices[*index];
        points += decimal(course.credits) * decimal(choice.points);
        json!({"course_id": course.entry.id, "title": course.entry.title, "letter": choice.letter,
            "credit_hours": course.credits, "grade_points_per_credit": choice.points,
            "basis": if course.course.is_some() { "course_letter_target" } else { "manual_projection" },
            "source_id": format!("user/semester/course/{}", course.entry.id)})
    }).collect();
    let gpa = grade::round(&(&points / credits), Some(places));
    json!({"letters": letters, "weighted_grade_points": number(&points),
        "projected_gpa": number(&gpa), "meets_target": &points >= required})
}

struct Action {
    due: Option<chrono::DateTime<chrono::Utc>>,
    impact: f64,
    key: (String, String),
    data: Value,
}

fn add_actions(
    options: &CourseOptions<'_>,
    course: &CourseSnapshot,
    plan: &GradePlan,
    sources: &mut Vec<Source>,
    actions: &mut Vec<Action>,
) {
    for observed in &course.assignments {
        let item = &observed.assignment;
        let Some(impact) = plan.remaining_grade_impact.get(&item.id).copied() else {
            continue;
        };
        if impact <= 0.0
            || item.submission.state != SubmissionState::Unsubmitted
            || !matches!(
                item.availability,
                Availability::Open | Availability::Upcoming
            )
        {
            continue;
        }
        let planning_override = item
            .due_date_claims
            .iter()
            .find(|claim| claim.kind == ClaimKind::PlanningOverride);
        let due = planning_override
            .map(|claim| claim.due_at)
            .or(item.effective_due_at);
        let source = observed.observed_in.source(
            &course.course_id,
            "assignment",
            &item.id,
            item.title.clone(),
        );
        let deadline_source = planning_override
            .map(|claim| {
                let mut source = observed.observed_in.source(
                    &course.course_id,
                    "planning_override",
                    &item.id,
                    claim.source_label.clone(),
                );
                source.excerpt = claim.excerpt.clone();
                let id = source.id.clone();
                sources.push(source);
                id
            })
            .unwrap_or_else(|| source.id.clone());
        actions.push(Action {
            due, impact, key: (options.entry.id.clone(), item.id.clone()),
            data: json!({"course_id": options.entry.id, "assignment_id": item.id, "title": item.title,
                "available_course_percentage_points": impact, "availability": item.availability,
                "effective_due_at": item.effective_due_at, "planning_due_at": due,
                "effort_minutes": options.entry.effort_minutes.get(&item.id), "source_id": source.id,
                "planning_deadline_source_id": deadline_source, "effort_source_id":
                    options.entry.effort_minutes.contains_key(&item.id).then(|| format!("user/semester/course/{}", options.entry.id))}),
        });
        sources.push(source);
    }
}

fn omit(omitted: &mut Vec<Value>, course: &SemesterCourse, reasons: Vec<String>) {
    omitted
        .push(json!({"course_id": course.id, "title": course.title, "inputs_to_confirm": reasons}));
}

fn policy_source(course: &CourseSnapshot) -> Source {
    course.snapshot.source(
        &course.course_id,
        "grading_policy",
        "policy",
        course.policy.source_label.clone(),
    )
}

fn valid_letter(letter: &str) -> bool {
    matches!(
        letter.as_bytes(),
        [b'A'..=b'Z'] | [b'A'..=b'Z', b'+' | b'-']
    )
}

fn invalid(message: &str) -> Answer {
    Answer::error("invalid_input", message)
}
