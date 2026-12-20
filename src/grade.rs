use std::collections::BTreeMap;

use num_rational::BigRational as Ratio;
use num_traits::{ToPrimitive, Zero};
use rust_decimal::Decimal;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::model::{CourseSnapshot, GradeModel, SubmissionState};

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanArgs {
    pub course_id: String,
    /// Omit to use the latest snapshot for the course.
    pub snapshot_id: Option<String>,
    /// An IANA time zone for assignment dates. Defaults to America/New_York.
    pub time_zone: Option<String>,
    #[schemars(with = "Option<f64>")]
    pub target_percent: Option<Decimal>,
    pub target_letter: Option<String>,
    /// User-supplied cutoff for a letter missing from the course policy.
    #[schemars(with = "Option<f64>")]
    pub assumed_letter_cutoff: Option<Decimal>,
    /// Assignment IDs mapped to hypothetical scores in points.
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, f64>")]
    pub scores: BTreeMap<String, Decimal>,
    /// Assignment ID whose minimum score to calculate.
    pub solve_for: Option<String>,
    /// Scores are multiples of this increment from zero. The default is one point.
    #[schemars(with = "Option<f64>")]
    pub score_increment: Option<Decimal>,
}

impl PlanArgs {
    pub fn for_course(course: &CourseSnapshot) -> Self {
        Self {
            course_id: course.course_id.clone(), snapshot_id: Some(course.snapshot.id.clone()), time_zone: None,
            target_percent: None, target_letter: None, assumed_letter_cutoff: None,
            scores: BTreeMap::new(), solve_for: None, score_increment: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct GradePlan {
    pub model: GradeModel,
    pub target_percent: f64,
    pub target_letter: Option<String>,
    pub score_increment: f64,
    pub achievable_min_percent: f64,
    pub achievable_max_percent: f64,
    pub feasible: bool,
    pub multiple_combinations: bool,
    pub minimum: Option<Minimum>,
    pub minimum_note: Option<&'static str>,
    pub equal_percentage: Option<EqualScenario>,
    pub alternatives: Vec<Scenario>,
    pub supplied_scores: Vec<HypotheticalScore>,
    pub fixed_scores: Vec<PostedScore>,
    /// Percentage points available from each unresolved assignment at the score increment.
    pub remaining_grade_impact: BTreeMap<String, f64>,
}

#[derive(Debug, Serialize)]
pub struct Minimum {
    pub score: HypotheticalScore,
    pub required_percent_of_item: Option<f64>,
    pub attainable: bool,
    pub final_percent_at_score: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct EqualScenario {
    pub unrounded_item_percent: f64,
    pub rounded: Scenario,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Scenario {
    pub final_percent: f64,
    pub scores: Vec<HypotheticalScore>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct HypotheticalScore {
    pub assignment_id: String,
    pub points: f64,
    pub points_possible: f64,
    pub hypothetical: bool,
}

#[derive(Debug, Serialize)]
pub struct PostedScore {
    pub assignment_id: String,
    pub points: f64,
    pub points_possible: f64,
}

#[derive(Debug)]
pub enum PlanIssue {
    Input(&'static str),
    Incomplete(Vec<String>),
    Unsupported(Vec<String>),
}

struct Item<'a> {
    id: &'a str,
    points: Ratio,
    coefficient: Ratio,
    max: Ratio,
}

pub fn calculate(course: &CourseSnapshot, input: &PlanArgs) -> Result<GradePlan, PlanIssue> {
    let target = target(course, input)?;
    let increment = input.score_increment.unwrap_or(Decimal::ONE);
    if increment <= Decimal::ZERO {
        return Err(PlanIssue::Input("Score increment must be positive."));
    }
    let increment = decimal(increment);
    if !course.coverage.assignments_complete || !course.coverage.grading_complete {
        let mut missing = Vec::new();
        if !course.coverage.assignments_complete {
            missing.push("Confirm the complete set of assignments visible to this student.".into());
        }
        if !course.coverage.grading_complete {
            missing.push("Confirm the full grading policy and exclusions for this course.".into());
        }
        return Err(PlanIssue::Incomplete(missing));
    }
    if !course.policy.unsupported_rules.is_empty() {
        return Err(PlanIssue::Unsupported(course.policy.unsupported_rules.clone()));
    }
    if course.policy.rounding_places.is_some_and(|places| places > 6) {
        return Err(unsupported("Confirm a supported course percentage rounding rule (0 to 6 decimal places)."));
    }

    let mut included = Vec::new();
    let mut missing = Vec::new();
    for observed in &course.assignments {
        let item = &observed.assignment;
        if !item.counts_toward_grade || item.submission.state == SubmissionState::Excused {
            continue;
        }
        let Some(points) = item.points_possible else {
            missing.push(format!("Confirm points possible for {}.", item.id));
            continue;
        };
        if points < Decimal::ZERO {
            return Err(unsupported("Negative points possible require an unsupported grading rule."));
        }
        if item.submission.posted_score.is_some_and(|score| score < Decimal::ZERO || score > points) {
            return Err(unsupported("A posted score exceeds the supported bounds. Confirm extra-credit or penalty rules."));
        }
        if matches!(item.submission.state, SubmissionState::Unknown | SubmissionState::Graded)
            && item.submission.posted_score.is_none() && !input.scores.contains_key(&item.id)
        {
            missing.push(format!("Confirm the score for {} or supply a hypothetical score.", item.id));
        }
        included.push((item, decimal(points)));
    }
    if !missing.is_empty() {
        return Err(PlanIssue::Incomplete(missing));
    }

    let mut group_totals = BTreeMap::<&str, Ratio>::new();
    for (item, points) in &included {
        *group_totals.entry(&item.group_id).or_default() += points;
    }
    let coefficients = coefficients(course, &group_totals)?;
    let mut free = Vec::new();
    let mut fixed_scores = Vec::new();
    let mut supplied_scores = Vec::new();
    let mut remaining_grade_impact = BTreeMap::new();
    let mut base = Ratio::zero();
    for (assignment, points) in included {
        let key = match course.policy.model {
            GradeModel::TotalPoints => "",
            GradeModel::WeightedGroups => assignment.group_id.as_str(),
        };
        let Some(coefficient) = coefficients.get(key) else {
            return Err(unsupported("An included assignment has no confirmed assignment-group weight."));
        };
        let max = floor_to_increment(&points, &increment);
        let item = Item { id: &assignment.id, points, coefficient: coefficient.clone(), max };
        if assignment.submission.posted_score.is_none() {
            remaining_grade_impact.insert(item.id.to_owned(), number(&(&item.max * &item.coefficient)));
        }
        if let Some(score) = assignment.submission.posted_score {
            base += &item.coefficient * decimal(score);
            fixed_scores.push(PostedScore {
                assignment_id: item.id.into(), points: number(&decimal(score)), points_possible: number(&item.points),
            });
        } else if let Some(score) = input.scores.get(item.id) {
            let score = decimal(*score);
            if score < Ratio::zero() || score > item.max || floor_to_increment(&score, &increment) != score {
                return Err(PlanIssue::Input("Each hypothetical score must be within the assignment bounds and match the score increment."));
            }
            base += &item.coefficient * &score;
            supplied_scores.push(hypothetical(&item, &score));
        } else {
            free.push(item);
        }
    }
    if supplied_scores.len() != input.scores.len() {
        return Err(PlanIssue::Input("Hypothetical scores require an included assignment with no posted score."));
    }
    let selected = input.solve_for.as_ref().map(|id| {
        free.iter().find(|item| item.id == id.as_str()).ok_or(
            PlanIssue::Input("The selected assignment must be included and have neither a posted nor a supplied score."),
        )
    }).transpose()?;
    let max = &base + free.iter().map(|item| &item.max * &item.coefficient).sum::<Ratio>();
    let rounding = course.policy.rounding_places;
    let trigger = raw_threshold(&target, rounding);
    let need = (&trigger - &base).max(Ratio::zero());
    let feasible = round(&max, rounding) >= target;

    let (minimum, minimum_note) = match selected {
        Some(item) if free.iter().any(|other| other.id != item.id && has_impact(other)) =>
            (None, Some("Supply scores for every other unresolved assignment that can affect the result.")),
        Some(item) if item.coefficient.is_zero() && !need.is_zero() =>
            (None, Some("The selected assignment contributes zero weight toward this target.")),
        Some(item) => {
            let required = if need.is_zero() { Ratio::zero() }
                else { ceil_to_increment(&(&need / &item.coefficient), &increment) };
            let final_grade = round(&(&base + &required * &item.coefficient), rounding);
            let attainable = required <= item.max && final_grade >= target;
            let required_percent_of_item = (!item.points.is_zero())
                .then(|| number(&(&required * whole(100) / &item.points)));
            (Some(Minimum {
                score: hypothetical(item, &required), required_percent_of_item, attainable,
                final_percent_at_score: attainable.then(|| number(&final_grade)),
            }), None)
        }
        None => (None, None),
    };

    let total_possible_gain = free.iter().map(|item| &item.points * &item.coefficient).sum::<Ratio>();
    let equal_percentage = if feasible && !total_possible_gain.is_zero() {
        let fraction = &need / total_possible_gain;
        let scores: Vec<_> = free.iter().map(|item| ceil_to_increment(
            &(&item.points * &fraction), &increment,
        )).collect();
        let valid = free.iter().zip(&scores).all(|(item, score)| score <= &item.max);
        let scenario = scenario(&free, &scores, &base, rounding);
        let exact_final = &base + free.iter().zip(&scores)
            .map(|(item, score)| &item.coefficient * score).sum::<Ratio>();
        (valid && round(&exact_final, rounding) >= target).then(|| EqualScenario {
            unrounded_item_percent: number(&(fraction * whole(100))), rounded: scenario,
        })
    } else {
        None
    };

    let multiple_combinations = feasible && free.iter().any(|item| {
        item.max >= increment && round(&(&max - &increment * &item.coefficient), rounding) >= target
    });
    let mut alternatives = Vec::new();
    if feasible && free.iter().filter(|item| has_impact(item)).count() >= 2 {
        for order in [(0..free.len()).collect::<Vec<_>>(), (0..free.len()).rev().collect()] {
            let scores = prioritized_scores(&free, order, &need, &increment);
            let example = scenario(&free, &scores, &base, rounding);
            if !alternatives.contains(&example)
                && !equal_percentage.as_ref().is_some_and(|equal| equal.rounded == example)
            {
                alternatives.push(example);
            }
        }
    }
    Ok(GradePlan {
        model: course.policy.model, target_percent: number(&target),
        target_letter: input.target_letter.as_ref().map(|letter| letter.trim().to_ascii_uppercase()),
        score_increment: number(&increment),
        achievable_min_percent: number(&round(&base, rounding)),
        achievable_max_percent: number(&round(&max, rounding)),
        feasible, multiple_combinations, minimum, minimum_note, equal_percentage, alternatives,
        supplied_scores, fixed_scores,
        remaining_grade_impact,
    })
}

fn target(course: &CourseSnapshot, input: &PlanArgs) -> Result<Ratio, PlanIssue> {
    let value = match (input.target_percent, input.target_letter.as_ref(), input.assumed_letter_cutoff) {
        (Some(value), None, None) => value,
        (None, Some(letter), assumed) if !letter.trim().is_empty() => {
            let confirmed = course.policy.letter_cutoffs.get(&letter.trim().to_ascii_uppercase());
            match (confirmed, assumed) {
                (Some(value), None) => *value,
                (None, Some(value)) => value,
                (Some(_), Some(_)) => return Err(PlanIssue::Input("A course cutoff is already recorded for this letter.")),
                (None, None) => return Err(PlanIssue::Incomplete(vec![
                    "Confirm the course's letter cutoff or provide a hypothetical cutoff.".into(),
                ])),
            }
        }
        _ => return Err(PlanIssue::Input("Set exactly one target percentage or target letter.")),
    };
    if value < Decimal::ZERO || value > Decimal::ONE_HUNDRED {
        return Err(PlanIssue::Input("The target percentage must be between 0 and 100."));
    }
    Ok(decimal(value))
}

fn coefficients(
    course: &CourseSnapshot,
    totals: &BTreeMap<&str, Ratio>,
) -> Result<BTreeMap<String, Ratio>, PlanIssue> {
    if course.policy.model == GradeModel::TotalPoints {
        let total = totals.values().cloned().sum::<Ratio>();
        if total.is_zero() {
            return Err(unsupported("Total-points grading requires positive included points."));
        }
        return Ok(BTreeMap::from([(String::new(), whole(100) / total)]));
    }
    let mut sum_of_weights = Ratio::zero();
    let mut coefficients = BTreeMap::new();
    for group in &course.groups {
        let weight = group.weight_percent.ok_or_else(|| PlanIssue::Incomplete(vec![
            format!("Confirm the weight for assignment group {}.", group.id),
        ]))?;
        if weight < Decimal::ZERO || weight > Decimal::ONE_HUNDRED {
            return Err(unsupported("Weighted groups require weights between 0% and 100%."));
        }
        let weight = decimal(weight);
        let total = totals.get(group.id.as_str()).cloned().unwrap_or_default();
        let coefficient = if weight.is_zero() {
            Ratio::zero()
        } else {
            if total.is_zero() {
                return Err(unsupported("A positive-weight group has no included points. Confirm how the course handles empty groups."));
            }
            &weight / total
        };
        sum_of_weights += weight;
        coefficients.insert(group.id.clone(), coefficient);
    }
    if sum_of_weights != whole(100) {
        return Err(unsupported("Assignment-group weights must add up to exactly 100%."));
    }
    Ok(coefficients)
}

fn prioritized_scores(free: &[Item<'_>], indices: Vec<usize>, need: &Ratio, increment: &Ratio) -> Vec<Ratio> {
    let mut scores = vec![Ratio::zero(); free.len()];
    let mut remaining = need.clone();
    for index in indices {
        let item = &free[index];
        if !has_impact(item) || remaining.is_zero() {
            continue;
        }
        let required = ceil_to_increment(&(&remaining / &item.coefficient), increment);
        scores[index] = required.min(item.max.clone());
        remaining = (remaining - &scores[index] * &item.coefficient).max(Ratio::zero());
    }
    scores
}

fn scenario(free: &[Item<'_>], scores: &[Ratio], base: &Ratio, rounding: Option<u32>) -> Scenario {
    let grade = base + free.iter().zip(scores).map(|(item, score)| &item.coefficient * score).sum::<Ratio>();
    Scenario {
        final_percent: number(&round(&grade, rounding)),
        scores: free.iter().zip(scores).map(|(item, score)| hypothetical(item, score)).collect(),
    }
}

fn has_impact(item: &Item<'_>) -> bool {
    !item.max.is_zero() && !item.coefficient.is_zero()
}

fn hypothetical(item: &Item<'_>, score: &Ratio) -> HypotheticalScore {
    HypotheticalScore {
        assignment_id: item.id.into(), points: number(score), points_possible: number(&item.points), hypothetical: true,
    }
}

fn ceil_to_increment(value: &Ratio, increment: &Ratio) -> Ratio {
    (value / increment).ceil() * increment
}

fn floor_to_increment(value: &Ratio, increment: &Ratio) -> Ratio {
    (value / increment).floor() * increment
}

// A nonnegative grade rounds half up. Solve against the lower edge of the first
// rounding interval whose displayed grade reaches the target.
fn raw_threshold(target: &Ratio, places: Option<u32>) -> Ratio {
    let Some(places) = places else { return target.clone() };
    let step = whole(1) / whole(10_i64.pow(places));
    (ceil_to_increment(target, &step) - step / whole(2)).max(Ratio::zero())
}

pub(crate) fn round(value: &Ratio, places: Option<u32>) -> Ratio {
    let Some(places) = places else { return value.clone() };
    let step = whole(1) / whole(10_i64.pow(places));
    floor_to_increment(&(value + &step / whole(2)), &step)
}

fn whole(value: i64) -> Ratio {
    Ratio::from_integer(value.into())
}

pub(crate) fn decimal(value: Decimal) -> Ratio {
    Ratio::new(value.mantissa().into(), 10_i128.pow(value.scale()).into())
}

pub(crate) fn number(value: &Ratio) -> f64 {
    value.to_f64().expect("a grade or score derived from Decimal fits in f64")
}

fn unsupported(reason: &str) -> PlanIssue {
    PlanIssue::Unsupported(vec![reason.into()])
}
