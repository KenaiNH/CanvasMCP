mod browser_capture;
mod canvas;
mod fixture;
mod grade;
mod impact;
mod mcp;
mod model;
mod operations;
mod semester;
mod storage;

use std::{collections::{BTreeMap, BTreeSet}, fs::File, path::{Path, PathBuf}, process::ExitCode};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;

use crate::{
    fixture::{CourseConnector, FixtureConnector},
    grade::PlanArgs,
    operations::{DiffArgs, Request, WorkArgs},
    semester::SemesterArgs,
};

#[derive(Parser)]
#[command(version, about = "Offline course-grade planning for synthetic Canvas snapshots")]
struct Cli {
    /// Path to the local fixture database.
    #[arg(long, global = true, default_value = "demo.sqlite")]
    db: PathBuf,
    /// Print structured JSON for query results.
    #[arg(long, global = true)]
    json: bool,
    /// Local student scope for Canvas sync and CLI queries. Use a separate database.
    #[arg(long, global = true)]
    canvas_profile: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Discover the signed-in student ID and active Canvas courses.
    CanvasCourses {
        #[arg(long)]
        origin: String,
    },
    /// Read selected courses from Canvas into a separate local database.
    SyncCanvas,
    /// Import an immutable synthetic snapshot.
    SyncFixture {
        fixture: PathBuf,
    },
    /// Show the overall grade displayed by Canvas at the time of a browser capture.
    CurrentGrade {
        course_id: String,
        #[arg(long)]
        snapshot: Option<String>,
    },
    /// List the names and IDs of courses saved in the local browser cache.
    CachedCourses,
    /// Show assignments, planning dates, and deadline clusters.
    RemainingWork {
        course_id: String,
        #[arg(long)]
        snapshot: Option<String>,
        #[arg(long)]
        time_zone: Option<String>,
    },
    /// Calculate grade scenarios for a percentage or letter target.
    PlanCourseGrade {
        course_id: String,
        #[arg(long)]
        snapshot: Option<String>,
        #[arg(long)]
        time_zone: Option<String>,
        #[arg(long, conflicts_with = "target_letter")]
        target_percent: Option<Decimal>,
        #[arg(long)]
        target_letter: Option<String>,
        #[arg(long, requires = "target_letter")]
        assumed_letter_cutoff: Option<Decimal>,
        /// Hypothetical score in points, written ASSIGNMENT_ID=POINTS. Repeat as needed.
        #[arg(long, value_parser = score_arg)]
        score: Vec<(String, Decimal)>,
        #[arg(long)]
        solve_for: Option<String>,
        #[arg(long)]
        score_increment: Option<Decimal>,
    },
    /// Compare dates, recorded grades, grading rules, and their impact between snapshots.
    Diffs {
        course_id: String,
        from_snapshot: String,
        to_snapshot: String,
        #[arg(long)]
        time_zone: Option<String>,
        /// JSON file with an optional grade scenario to calculate for both snapshots.
        #[arg(long)]
        scenario: Option<PathBuf>,
    },
    /// Project a semester GPA using explicit course membership, credits, and grade points.
    PlanSemesterGpa {
        /// JSON file containing the semester profile.
        profile: PathBuf,
        #[arg(long)]
        target_gpa: Decimal,
        #[arg(long)]
        snapshot: Option<String>,
        #[arg(long)]
        max_scenarios: Option<usize>,
        /// JSON object mapping each included semester course ID to an available letter.
        #[arg(long)]
        selected_letters: Option<PathBuf>,
    },
    /// Serve the read-only MCP tool set over stdio.
    ServeMcp {
        /// Restrict MCP to these course IDs. Repeat to allow more than one.
        #[arg(long)]
        course: Vec<String>,
    },
    /// Share authorized browser-cached grades, group weights, and due dates over stdio.
    ServePersonalMcp {
        /// Explicitly allow this course in the host. Repeat to allow more than one.
        #[arg(long, required = true)]
        course: Vec<String>,
        /// Add a full course name for a shared ID when the browser cache contains its short code.
        #[arg(long = "course-name", value_name = "ID=NAME")]
        course_names: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    if let Some(origin) = std::env::args_os().nth(1).and_then(|argument| argument.into_string().ok())
        .filter(|argument| argument.starts_with("chrome-extension://")) {
        return match browser_capture::serve(&origin) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    match run(Cli::parse()).await {
        Ok(success) if success => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<bool> {
    let request = match cli.command {
        Command::SyncFixture { fixture } => {
            ensure!(cli.canvas_profile.is_none(), "fixture imports use a separate demo database");
            let fixture = FixtureConnector { path: &fixture }.fetch()?;
            let created = storage::sync(&cli.db, &fixture)?;
            if cli.json {
                println!("{}", serde_json::json!({"snapshot_id": fixture.snapshot_id, "created": created}));
            } else if created {
                println!("Imported {}.", fixture.snapshot_id);
            } else {
                println!("Snapshot {} is already imported.", fixture.snapshot_id);
            }
            return Ok(true);
        }
        Command::ServeMcp { course } => {
            ensure!(cli.canvas_profile.is_none(), "MCP only serves the synthetic fixture demo");
            mcp::serve(cli.db, course.into_iter().collect::<BTreeSet<_>>()).await?;
            return Ok(true);
        }
        Command::ServePersonalMcp { course, course_names } => {
            let profile = cli.canvas_profile.context("serve-personal-mcp requires --canvas-profile")?;
            mcp::serve_personal(cli.db, profile, course.into_iter().collect(), course_names).await?;
            return Ok(true);
        }
        Command::CanvasCourses { origin } => {
            ensure!(cli.canvas_profile.is_none(), "discover courses using --origin before creating a profile");
            tokio::task::spawn_blocking(move || canvas::discover(&origin, cli.json)).await??;
            return Ok(true);
        }
        Command::SyncCanvas => {
            let path = cli.canvas_profile.as_deref().context("sync-canvas requires --canvas-profile")?;
            ensure!(cli.db != Path::new("demo.sqlite"), "sync-canvas requires --db pointing to a separate local database");
            let profile = canvas::LiveProfile::read(path)?;
            tokio::task::spawn_blocking(move || canvas::sync(&cli.db, profile, cli.json)).await??;
            return Ok(true);
        }
        Command::RemainingWork { course_id, snapshot, time_zone } => Request::Work(WorkArgs {
            course_id, snapshot_id: snapshot, time_zone,
        }),
        Command::CurrentGrade { course_id, snapshot } => {
            ensure!(cli.canvas_profile.is_some(), "current-grade requires a local --canvas-profile");
            Request::CurrentGrade { course_id, snapshot_id: snapshot }
        }
        Command::CachedCourses => {
            let path = cli.canvas_profile.as_deref().context("cached-courses requires --canvas-profile")?;
            let profile = canvas::LiveProfile::read(path)?;
            let scope = profile.scope();
            let db = storage::read_only(&cli.db)?;
            let tx = db.unchecked_transaction()?;
            storage::ensure_browser_scope(&tx, &scope)?;
            let courses: Vec<_> = storage::list_browser_courses(&tx, &scope)?.into_iter()
                .filter(|course| profile.all_visited_courses || profile.courses.contains(&course.course_id))
                .collect();
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&courses)?);
            } else {
                for course in courses {
                    println!("{}  {}", course.course_id, course.course_name);
                }
            }
            return Ok(true);
        }
        Command::Diffs { course_id, from_snapshot, to_snapshot, time_zone, scenario } => Request::Diff(DiffArgs {
            course_id, from_snapshot_id: from_snapshot, to_snapshot_id: to_snapshot, time_zone,
            scenario: scenario.as_deref().map(read_json).transpose()?,
        }),
        Command::PlanSemesterGpa { profile, target_gpa, snapshot, max_scenarios, selected_letters } => Request::Semester(SemesterArgs {
            profile: read_json(&profile)?, target_gpa, snapshot_id: snapshot, max_scenarios,
            selected_letters: selected_letters.as_deref().map(read_json).transpose()?,
        }),
        Command::PlanCourseGrade {
            course_id, snapshot, time_zone, target_percent, target_letter, assumed_letter_cutoff,
            score, solve_for, score_increment,
        } => {
            let supplied = score.len();
            let scores: BTreeMap<_, _> = score.into_iter().collect();
            ensure!(supplied == scores.len(), "supply at most one hypothetical score per assignment");
            Request::Plan(PlanArgs {
                course_id, snapshot_id: snapshot, time_zone, target_percent, target_letter,
                assumed_letter_cutoff, scores, solve_for, score_increment,
            })
        }
    };
    let answer = if let Some(path) = &cli.canvas_profile {
        let profile = canvas::LiveProfile::read(path)?;
        let scope = profile.scope();
        let allowed = if profile.all_visited_courses {
            storage::ensure_browser_scope(&storage::read_only(&cli.db)?, &scope)?;
            None
        } else {
            Some(&profile.courses)
        };
        operations::dispatch_scoped(&cli.db, &scope, allowed, request)?
    } else {
        operations::dispatch(&cli.db, None, request)?
    };
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&answer)?);
    } else {
        println!("{}", answer.summary);
    }
    Ok(!matches!(answer.status, "invalid_input" | "denied" | "not_found"))
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let file = File::open(path).with_context(|| format!("could not open {}", path.display()))?;
    serde_json::from_reader(file).with_context(|| format!("invalid JSON input at {}", path.display()))
}

fn score_arg(value: &str) -> Result<(String, Decimal), String> {
    let (id, points) = value.split_once('=').ok_or("expected ASSIGNMENT_ID=POINTS")?;
    if !model::scope_id(id) {
        return Err("invalid assignment ID".into());
    }
    let points = points.parse().map_err(|_| "expected a decimal number of points")?;
    Ok((id.into(), points))
}
