use std::{collections::BTreeSet, fs, path::Path};

use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;

use crate::model::{Assignment, DEMO_INSTANCE, DEMO_STUDENT, Fixture, SubmissionState, scope_id};

pub trait CourseConnector {
    fn fetch(&self) -> Result<Fixture>;
}

pub struct FixtureConnector<'a> {
    pub path: &'a Path,
}

impl CourseConnector for FixtureConnector<'_> {
    fn fetch(&self) -> Result<Fixture> {
        let input = fs::read(self.path).context("could not read fixture file")?;
        let mut fixture: Fixture = serde_json::from_slice(&input).context("invalid fixture JSON")?;
        normalize(&mut fixture)?;
        Ok(fixture)
    }
}

fn normalize(fixture: &mut Fixture) -> Result<()> {
    ensure!(fixture.schema_version == 1, "unsupported fixture schema version");
    ensure!(
        fixture.instance_id == DEMO_INSTANCE && fixture.student_id == DEMO_STUDENT,
        "only the synthetic demo instance and student can be imported"
    );
    ensure!(scope_id(&fixture.snapshot_id), "invalid snapshot ID");
    ensure!(
        fixture.captured_at.timestamp_subsec_nanos() % 1_000_000 == 0,
        "snapshot capture times must have millisecond precision or coarser"
    );
    ensure!(!fixture.courses.is_empty(), "a snapshot must contain a course");

    unique_ids(fixture.courses.iter().map(|course| course.id.as_str()), "course")?;
    fixture.courses.sort_by(|a, b| a.id.cmp(&b.id));
    for course in &mut fixture.courses {
        ensure!(course.coverage.sources.is_empty() && course.coverage.canvas_total.is_none(),
            "live coverage and displayed totals are reserved for Canvas captures");
        unique_ids(course.groups.iter().map(|group| group.id.as_str()), "group")?;
        unique_ids(course.assignments.iter().map(|item| item.id.as_str()), "assignment")?;
        course.policy.unsupported_rules.sort();
        course.policy.unsupported_rules.dedup();
        course.groups.sort_by(|a, b| a.id.cmp(&b.id));
        course.assignments.sort_by(|a, b| a.id.cmp(&b.id));
        for (letter, percentage) in &mut course.policy.letter_cutoffs {
            ensure!(
                (1..=3).contains(&letter.len())
                    && letter.bytes().all(|ch| ch.is_ascii_uppercase() || ch == b'+' || ch == b'-'),
                "invalid letter grade in grading policy"
            );
            ensure!(*percentage >= Decimal::ZERO && *percentage <= Decimal::ONE_HUNDRED,
                "letter cutoffs must be between 0 and 100");
            *percentage = percentage.normalize();
        }
        for group in &mut course.groups {
            group.weight_percent = group.weight_percent.map(|value| value.normalize());
        }
        for item in &mut course.assignments {
            ensure!(course.groups.iter().any(|group| group.id == item.group_id),
                "assignment {} has an unknown group", item.id);
            normalize_assignment(item)?;
        }
    }
    Ok(())
}

fn unique_ids<'a>(ids: impl Iterator<Item = &'a str>, kind: &str) -> Result<()> {
    let mut seen = BTreeSet::new();
    for id in ids {
        ensure!(scope_id(id) && seen.insert(id), "invalid or duplicate {kind} ID");
    }
    Ok(())
}

fn normalize_assignment(item: &mut Assignment) -> Result<()> {
    ensure!(item.display_due_text.is_none(), "display-only due dates are reserved for browser captures");
    ensure!(item.submission.displayed_grade.is_none(), "displayed assignment grades are reserved for browser captures");
    item.points_possible = item.points_possible.map(|value| value.normalize());
    item.submission.posted_score = item.submission.posted_score.map(|value| value.normalize());
    ensure!(
        item.submission.posted_score.is_none() || item.submission.state == SubmissionState::Graded,
        "posted scores require a graded submission state"
    );
    item.due_date_claims.sort_by_key(|claim| claim.kind);
    ensure!(
        !item.due_date_claims.windows(2).any(|claims| claims[0].kind == claims[1].kind),
        "duplicate due-date claim kind"
    );
    for claim in &mut item.due_date_claims {
        if let Some(excerpt) = &mut claim.excerpt {
            *excerpt = excerpt.chars().take(240).collect();
        }
    }
    Ok(())
}
