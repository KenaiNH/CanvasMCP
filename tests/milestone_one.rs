use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::Duration,
};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_canvas-mcp");

struct DemoDb {
    _temp: tempfile::TempDir,
    path: PathBuf,
}

impl DemoDb {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("demo.sqlite");
        let result = Self { _temp: temp, path };
        for fixture in ["fixtures/snapshot-1.json", "fixtures/snapshot-2.json"] {
            assert_eq!(result.cli(&["sync-fixture", fixture])["created"], true);
        }
        result
    }

    fn cli(&self, args: &[&str]) -> Value {
        let output = Command::new(BIN).arg("--db").arg(&self.path).arg("--json").args(args)
            .current_dir(env!("CARGO_MANIFEST_DIR")).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn plan(&self, snapshot: &str, project: &str) -> Value {
        self.cli(&[
            "plan-course-grade", "points-demo", "--snapshot", snapshot, "--target-letter", "A",
            "--score", project, "--solve-for", "final",
        ])
    }
}

#[test]
fn total_points_and_weighted_groups() {
    let demo = DemoDb::new();
    for snapshot in ["s1", "s2"] {
        let result = demo.plan(snapshot, "project=80");
        let minimum = &result["data"]["grade"]["plan"]["minimum"];
        assert_eq!(result["status"], "ok");
        assert_eq!(minimum["score"]["points"].as_f64(), Some(190.0));
        assert_eq!(minimum["required_percent_of_item"].as_f64(), Some(95.0));
        assert_eq!(minimum["score"]["hypothetical"], true);
    }
    let result = demo.plan("s2", "project=60");
    assert_eq!(result["status"], "infeasible");
    assert_eq!(result["data"]["grade"]["plan"]["minimum"]["score"]["points"].as_f64(), Some(210.0));

    let result = demo.cli(&[
        "plan-course-grade", "weighted-demo", "--target-percent", "90", "--solve-for", "weighted-final",
    ]);
    assert_eq!(result["data"]["grade"]["plan"]["minimum"]["score"]["points"].as_f64(), Some(98.0));

    let rounded = demo.cli(&[
        "plan-course-grade", "points-demo", "--target-percent", "90.01", "--score",
        "project=80", "--solve-for", "final", "--score-increment", "0.5",
    ]);
    assert_eq!(rounded["data"]["grade"]["plan"]["minimum"]["score"]["points"].as_f64(), Some(190.5));
}

#[test]
fn date_change_and_stale_observations() {
    let demo = DemoDb::new();
    assert_eq!(demo.cli(&["sync-fixture", "fixtures/snapshot-2.json"])["created"], false);
    let diff = demo.cli(&["diffs", "points-demo", "s1", "s2"]);
    assert_eq!(diff["data"]["prior_action_order"], json!(["project", "final"]));
    assert_eq!(diff["data"]["current_action_order"], json!(["final", "project"]));
    assert_eq!(diff["data"]["deadline_clusters"].as_array().unwrap().len(), 1);
    assert!(diff["source_ids"].as_array().unwrap().contains(&json!("s2/points-demo/syllabus/final")));

    let partial = demo.cli(&["remaining-work", "partial-demo", "--snapshot", "s2"]);
    assert_eq!(partial["status"], "partial");
    assert_eq!(partial["data"]["items"][0]["state"], "awaiting_grade");
    assert_eq!(partial["data"]["items"][1]["stale"], true);
    assert_eq!(partial["data"]["items"][1]["source_ids"][0], "s1/partial-demo/assignment/missing-lab");
    let diff = demo.cli(&["diffs", "partial-demo", "s1", "s2"]);
    assert_eq!(diff["data"]["changes"][0]["kind"], "observation_missing");
    let plan = demo.cli(&["plan-course-grade", "partial-demo", "--target-letter", "A"]);
    assert_eq!(plan["status"], "incomplete");
    assert!(plan["data"]["grade"].get("plan").is_none());
}

struct McpProcess {
    child: Child,
    responses: Receiver<String>,
}

impl McpProcess {
    fn start(path: &Path) -> Self {
        let mut child = Command::new(BIN).arg("--db").arg(path)
            .args(["serve-mcp", "--course", "points-demo"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, responses) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, responses }
    }

    fn send(&mut self, message: Value) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, id: u32, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let raw = self.responses.recv_timeout(Duration::from_secs(10)).expect("MCP response");
        let reply: Value = serde_json::from_str(&raw).expect("stdout is reserved for protocol traffic");
        assert_eq!(reply["id"], id);
        assert!(reply.get("error").is_none(), "{reply}");
        reply["result"].clone()
    }
}

impl Drop for McpProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_results_match_cli_and_dispatcher_scopes_direct_calls() {
    let demo = DemoDb::new();
    let mut mcp = McpProcess::start(&demo.path);
    mcp.request(1, "initialize", json!({
        "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture-test","version":"1"}
    }));
    mcp.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    let tools = mcp.request(2, "tools/list", json!({}));
    assert_eq!(tools["tools"].as_array().unwrap().len(), 4);
    assert!(tools["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "plan_semester_gpa"));
    let result = mcp.request(3, "tools/call", json!({"name":"plan_course_grade","arguments":{
        "course_id":"points-demo","snapshot_id":"s2","target_letter":"A","scores":{"project":80},"solve_for":"final"
    }}));
    assert_eq!(result["structuredContent"], demo.plan("s2", "project=80"));
    assert!(result["content"][0]["text"].as_str().unwrap().contains("190 of 200"));
    let denied = mcp.request(4, "tools/call", json!({"name":"list_remaining_work","arguments":{
        "course_id":"weighted-demo"
    }}));
    assert_eq!(denied["isError"], true);
    assert_eq!(denied["structuredContent"]["status"], "denied");

    let mut profile: Value = serde_json::from_str(include_str!("../fixtures/semester-profile.json")).unwrap();
    let result = mcp.request(5, "tools/call", json!({"name":"plan_semester_gpa","arguments":{
        "profile": profile, "snapshot_id":"s2", "target_gpa":3.5
    }}));
    assert_eq!(result["structuredContent"], demo.cli(&[
        "plan-semester-gpa", "fixtures/semester-profile.json", "--snapshot", "s2", "--target-gpa", "3.5",
    ]));
    profile["courses"][0]["canvas_course_id"] = json!("weighted-demo");
    let denied = mcp.request(6, "tools/call", json!({"name":"plan_semester_gpa","arguments":{
        "profile": profile, "snapshot_id":"s2", "target_gpa":3.5
    }}));
    assert_eq!(denied["isError"], true);
    assert_eq!(denied["structuredContent"]["status"], "denied");
}

#[test]
fn semester_gpa_requires_explicit_inputs_and_uses_exact_target_comparison() {
    let demo = DemoDb::new();
    let result = demo.cli(&[
        "plan-semester-gpa", "fixtures/semester-profile.json", "--snapshot", "s2", "--target-gpa", "3.5",
    ]);
    let selected = &result["data"]["selected"];
    assert_eq!(result["status"], "ok");
    assert_eq!(selected["projected_gpa"].as_f64(), Some(3.5));
    assert_eq!(selected["letters"][0]["letter"], "A");
    assert_eq!(selected["letters"][1]["letter"], "B");
    assert_eq!(selected["assignment_targets"][0]["plan"]["minimum"]["score"]["points"].as_f64(), Some(190.0));
    assert_eq!(selected["action_order"][0]["assignment_id"], "final");
    assert_eq!(selected["action_order"][0]["effort_minutes"], 120);
    assert!(selected["action_order"][1]["effort_minutes"].is_null());

    let impossible = demo.cli(&[
        "plan-semester-gpa", "fixtures/semester-profile.json", "--snapshot", "s2", "--target-gpa", "3.5001",
    ]);
    assert_eq!(impossible["status"], "infeasible");
    assert!(impossible["data"]["selected"].is_null());

    let temp = tempfile::tempdir().unwrap();
    let profile_path = temp.path().join("incomplete-profile.json");
    let mut profile: Value = serde_json::from_str(include_str!("../fixtures/semester-profile.json")).unwrap();
    profile["grade_scale"] = Value::Null;
    profile["courses"][0]["credit_hours"] = Value::Null;
    std::fs::write(&profile_path, serde_json::to_vec(&profile).unwrap()).unwrap();
    let incomplete = demo.cli(&[
        "plan-semester-gpa", profile_path.to_str().unwrap(), "--snapshot", "s2", "--target-gpa", "3.5",
    ]);
    assert_eq!(incomplete["status"], "incomplete");
    assert!(incomplete["data"]["selected"].is_null());
    assert_eq!(incomplete["data"]["omitted_courses"].as_array().unwrap().len(), 2);
    assert_eq!(incomplete["data"]["omitted_courses"][0]["inputs_to_confirm"].as_array().unwrap().len(), 2);
}

#[test]
fn compares_prior_and_current_grade_plans_without_rewriting_original_snapshots() {
    let demo = DemoDb::new();
    assert_eq!(demo.cli(&["sync-fixture", "fixtures/snapshot-3.json"])["created"], true);
    let change = demo.cli(&[
        "diffs", "points-demo", "s2", "s3", "--scenario", "fixtures/grade-impact-scenario.json",
    ]);
    let data = &change["data"];
    let impact = &data["grade_impact"];
    assert_eq!(impact["prior"]["plan"]["minimum"]["score"]["points"].as_f64(), Some(190.0));
    assert_eq!(impact["current"]["plan"]["minimum"]["score"]["points"].as_f64(), Some(184.0));
    assert_eq!(impact["delta_required_points"].as_f64(), Some(-6.0));
    assert_eq!(impact["current"]["grading_policy_source_id"], "s3/points-demo/grading_policy/policy");
    let changes = data["changes"].as_array().unwrap();
    assert!(changes.iter().any(|item| item["kind"] == "recorded_grade_changed"));
    assert!(changes.iter().any(|item| item["kind"] == "grading_rules_changed"));

    let incomplete = demo.cli(&["diffs", "partial-demo", "s1", "s2"]);
    assert_eq!(incomplete["data"]["grade_impact"]["prior"]["status"], "ok");
    assert_eq!(incomplete["data"]["grade_impact"]["current"]["status"], "incomplete");
    assert!(incomplete["data"]["grade_impact"]["delta_max_percentage_points"].is_null());

    let temp = tempfile::tempdir().unwrap();
    let selected = temp.path().join("selected.json");
    std::fs::write(&selected, br#"{"design":"A","humanities":"B"}"#).unwrap();
    let result = demo.cli(&[
        "plan-semester-gpa", "fixtures/semester-profile.json", "--snapshot", "s3", "--target-gpa", "3",
        "--max-scenarios", "1", "--selected-letters", selected.to_str().unwrap(),
    ]);
    assert_eq!(result["data"]["scenarios"].as_array().unwrap().len(), 1);
    assert_eq!(result["data"]["scenarios"][0]["projected_gpa"].as_f64(), Some(3.0));
    assert_eq!(result["data"]["search"]["truncated"], true);
    assert_eq!(result["data"]["selected"]["projected_gpa"].as_f64(), Some(3.5));
    assert_eq!(result["data"]["selected"]["assignment_targets"][0]["plan"]["minimum"]["score"]["points"].as_f64(), Some(184.0));
}
