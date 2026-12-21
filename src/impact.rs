use std::collections::BTreeMap;

use rust_decimal::Decimal;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    grade::{self, PlanArgs, PlanIssue},
    model::{CourseSnapshot, ObservedAssignment, Source},
    operations::user_source,
};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImpactScenario {
    #[schemars(with = "Option<f64>")]
    pub target_percent: Option<Decimal>,
    pub target_letter: Option<String>,
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, f64>")]
    pub scores: BTreeMap<String, Decimal>,
    pub solve_for: Option<String>,
    #[schemars(with = "Option<f64>")]
    pub score_increment: Option<Decimal>,
}

pub fn compare(
    prior: &CourseSnapshot,
    current: &CourseSnapshot,
    scenario: Option<&ImpactScenario>,
    sources: &mut Vec<Source>,
    changes: &mut Vec<Value>,
    summary: &mut String,
) -> Value {
    let before = prior.snapshot.source(
        &prior.course_id,
        "grading_policy",
        "policy",
        prior.policy.source_label.clone(),
    );
    let after = current.snapshot.source(
        &current.course_id,
        "grading_policy",
        "policy",
        current.policy.source_label.clone(),
    );
    let policy_ids = json!([before.id, after.id]);
    sources.extend([before, after]);
    let old_rules = rules(prior, sources);
    let new_rules = rules(current, sources);
    if old_rules != new_rules {
        let kind = if prior.coverage.grading_complete && current.coverage.grading_complete {
            "grading_rules_changed"
        } else {
            "grading_rules_observation_changed"
        };
        changes.push(json!({"kind": kind, "before": old_rules, "after": new_rules, "source_ids": policy_ids}));
        summary.push_str("\n- Grading rule observations differ between the snapshots.");
    }
    assignment_changes(prior, current, sources, changes, summary);

    if scenario.is_some() {
        sources.push(user_source(
            "diff-scenario",
            "User-supplied comparison scenario".into(),
        ));
    }
    let prior_result = calculate(prior, scenario, &policy_ids[0]);
    let current_result = calculate(current, scenario, &policy_ids[1]);
    for (label, result) in [("Prior", &prior_result), ("Current", &current_result)] {
        if let (Some(min), Some(max)) = (
            result["achievable_min_percent"].as_f64(),
            result["achievable_max_percent"].as_f64(),
        ) {
            summary.push_str(&format!(
                "\n{label} achievable course percentage {:.2}%–{:.2}%.",
                min, max
            ));
            if let Some(required) = result["plan"]["minimum"]["score"]["points"].as_f64() {
                let id = result["plan"]["minimum"]["score"]["assignment_id"]
                    .as_str()
                    .unwrap_or("selected assignment");
                summary.push_str(&format!(" Required for {id} {required} points."));
            }
        } else {
            summary.push_str(&format!(
                "\n{label} grade projection unavailable. {}",
                result["reasons"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
        }
    }
    json!({
        "basis": if scenario.is_some() { "same_user_scenario" } else { "achievable_range_without_fixed_hypothetical_scores" },
        "prior": prior_result,
        "current": current_result,
        "delta_min_percentage_points": delta(&prior_result, &current_result, "achievable_min_percent"),
        "delta_max_percentage_points": delta(&prior_result, &current_result, "achievable_max_percent"),
        "delta_required_points": required_delta(&prior_result, &current_result),
    })
}

fn rules(course: &CourseSnapshot, sources: &mut Vec<Source>) -> Value {
    for group in &course.groups {
        sources.push(course.snapshot.source(
            &course.course_id,
            "assignment_group",
            &group.id,
            group.title.clone(),
        ));
    }
    let weights: BTreeMap<_, _> = course
        .groups
        .iter()
        .map(|group| (&group.id, group.weight_percent))
        .collect();
    json!({
        "model": course.policy.model, "letter_cutoffs": course.policy.letter_cutoffs,
        "rounding_places": course.policy.rounding_places, "unsupported_rules": course.policy.unsupported_rules,
        "group_weights": weights,
    })
}

fn assignment_changes(
    prior: &CourseSnapshot,
    current: &CourseSnapshot,
    sources: &mut Vec<Source>,
    changes: &mut Vec<Value>,
    summary: &mut String,
) {
    let before: BTreeMap<_, _> = prior
        .assignments
        .iter()
        .map(|item| (item.assignment.id.as_str(), item))
        .collect();
    for item in &current.assignments {
        let assignment = &item.assignment;
        let Some(old) = before.get(assignment.id.as_str()) else {
            continue;
        };
        if item.observed_in.id != current.snapshot.id || old.observed_in.id != prior.snapshot.id {
            continue;
        }
        let previous = &old.assignment;
        let score_changed = previous.submission.posted_score != assignment.submission.posted_score;
        let displayed_grade_changed = previous.submission.displayed_grade != assignment.submission.displayed_grade;
        let state_changed = previous.submission.state != assignment.submission.state;
        let inputs_changed = previous.counts_toward_grade != assignment.counts_toward_grade
            || previous.points_possible != assignment.points_possible
            || previous.group_id != assignment.group_id;
        if !score_changed && !displayed_grade_changed && !state_changed && !inputs_changed {
            continue;
        }
        let before = assignment_source(prior, old);
        let after = assignment_source(current, item);
        let source_ids = json!([before.id, after.id]);
        sources.extend([before, after]);
        if score_changed || state_changed {
            changes.push(json!({
                "kind": if score_changed { "recorded_grade_changed" } else { "submission_state_changed" },
                "assignment_id": assignment.id, "title": assignment.title,
                "before": previous.submission, "after": assignment.submission, "source_ids": source_ids,
            }));
            let label = if score_changed {
                "posted score changed"
            } else {
                "submission state changed"
            };
            summary.push_str(&format!("\n- {} {label}.", assignment.title));
        }
        if displayed_grade_changed {
            changes.push(json!({
                "kind": "displayed_grade_observation_changed", "assignment_id": assignment.id, "title": assignment.title,
                "before": previous.submission.displayed_grade, "after": assignment.submission.displayed_grade,
                "source_ids": source_ids,
            }));
            summary.push_str(&format!("\n- {} displayed grade observation changed.", assignment.title));
        }
        if inputs_changed {
            changes.push(json!({
                "kind": "assignment_grading_inputs_changed", "assignment_id": assignment.id, "title": assignment.title,
                "before": {"counts_toward_grade": previous.counts_toward_grade, "points_possible": previous.points_possible, "group_id": previous.group_id},
                "after": {"counts_toward_grade": assignment.counts_toward_grade, "points_possible": assignment.points_possible, "group_id": assignment.group_id},
                "source_ids": source_ids,
            }));
            summary.push_str(&format!("\n- {} grading inputs changed.", assignment.title));
        }
    }
}

fn assignment_source(course: &CourseSnapshot, item: &ObservedAssignment) -> Source {
    item.observed_in.source(
        &course.course_id,
        "assignment",
        &item.assignment.id,
        item.assignment.title.clone(),
    )
}

fn calculate(
    course: &CourseSnapshot,
    scenario: Option<&ImpactScenario>,
    policy_id: &Value,
) -> Value {
    let mut input = PlanArgs::for_course(course);
    let mut recorded = Vec::new();
    if let Some(scenario) = scenario {
        input.target_percent = scenario.target_percent;
        input.target_letter = scenario.target_letter.clone();
        input.score_increment = scenario.score_increment;
        input.scores = scenario.scores.clone();
        input.solve_for = scenario.solve_for.clone();
        for observed in &course.assignments {
            let item = &observed.assignment;
            if let Some(score) = item.submission.posted_score {
                let replaced = input.scores.remove(&item.id);
                let solved_item_posted = input.solve_for.as_deref() == Some(item.id.as_str());
                if solved_item_posted {
                    input.solve_for = None;
                }
                if replaced.is_some() || solved_item_posted {
                    recorded.push(json!({"assignment_id": item.id, "posted_score": score,
                        "replaced_hypothetical_score": replaced, "was_selected_item": solved_item_posted}));
                }
            }
        }
    } else {
        input.target_percent = Some(Decimal::ZERO);
    }
    let (status, reasons) = match grade::calculate(course, &input) {
        Ok(plan) => {
            return json!({
                "snapshot_id": course.snapshot.id, "grading_policy_source_id": policy_id,
                "status": if plan.feasible { "ok" } else { "infeasible" },
                "achievable_min_percent": plan.achievable_min_percent, "achievable_max_percent": plan.achievable_max_percent,
                "plan": scenario.map(|_| plan), "recorded_scores_used_instead": recorded,
            });
        }
        Err(PlanIssue::Input(reason)) => ("invalid_input", vec![reason.to_owned()]),
        Err(PlanIssue::Incomplete(reasons)) => ("incomplete", reasons),
        Err(PlanIssue::Unsupported(reasons)) => ("unsupported", reasons),
    };
    json!({"snapshot_id": course.snapshot.id, "grading_policy_source_id": policy_id, "status": status, "reasons": reasons})
}

fn delta(prior: &Value, current: &Value, field: &str) -> Option<f64> {
    Some(current[field].as_f64()? - prior[field].as_f64()?)
}

fn required_delta(prior: &Value, current: &Value) -> Option<f64> {
    let before = &prior["plan"]["minimum"]["score"];
    let after = &current["plan"]["minimum"]["score"];
    let assignment = before["assignment_id"].as_str()?;
    if after["assignment_id"].as_str()? != assignment {
        return None;
    }
    Some(after["points"].as_f64()? - before["points"].as_f64()?)
}
