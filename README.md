# Canvas MCP course planner

This Windows-first Rust demo plans course grades and semester GPA from synthetic snapshots and a user-supplied semester profile. It calculates score targets, shows deadlines with their sources, and explains what changed between snapshots. The CLI and the MCP `stdio` server use the same SQLite data and grade engine and can run locally after setup.

## Build and import

Install current stable Rust and the Visual Studio C++ build tools for the Windows MSVC target. The manifest requires Rust 1.89 or later. Run these commands in PowerShell from the project folder. [Rust installation](https://rust-lang.org/tools/install/)

```powershell
cargo build --release
$courseOpsExe = (Resolve-Path .\target\release\canvas-mcp.exe).Path
$courseOpsDb = Join-Path (Get-Location).Path 'demo.sqlite'
& $courseOpsExe --db $courseOpsDb sync-fixture .\fixtures\snapshot-1.json
& $courseOpsExe --db $courseOpsDb sync-fixture .\fixtures\snapshot-2.json
```

`sync-fixture` is the write entry point. Each import commits the snapshot and its coverage together. Importing the same snapshot again reports that it is already imported. An existing snapshot ID with different fixture data is rejected. Query commands default to the latest imported snapshot for the selected course. Add `--json` to see the structured result with snapshot-scoped source IDs, source excerpts, assumptions, and coverage.

## CLI walkthrough and expected results

```powershell
& $courseOpsExe --db $courseOpsDb plan-course-grade points-demo --snapshot s2 --target-letter A
& $courseOpsExe --db $courseOpsDb plan-course-grade points-demo --snapshot s2 --target-letter A --score project=80 --solve-for final
& $courseOpsExe --db $courseOpsDb plan-course-grade points-demo --snapshot s2 --target-letter A --score project=60 --solve-for final
& $courseOpsExe --db $courseOpsDb diffs points-demo s1 s2
& $courseOpsExe --db $courseOpsDb remaining-work points-demo --snapshot s2 --time-zone America/New_York
& $courseOpsExe --db $courseOpsDb plan-course-grade weighted-demo --target-percent 90 --solve-for weighted-final
& $courseOpsExe --db $courseOpsDb --json remaining-work partial-demo
& $courseOpsExe --db $courseOpsDb plan-course-grade partial-demo --target-letter A
```

| Scenario | Expected result |
| --- | --- |
| Introduction to Design, 90% A cutoff | 270 of 300 points are posted. An A needs 270 more of the 300 remaining points. The equal-percentage scenario is 90 on the project and 180 on the final. |
| 80/100 on the project | The final requires **190/200 (95%)** in both snapshots. |
| 60/100 on the project | The final would require **210/200**. The highest reachable course percentage is about 88.33%. |
| Move from `s1` to `s2` | The final moves from January 22 at 9 p.m. to January 15 at 7 p.m. Eastern, one hour before the project. The syllabus retains the earlier date, and the project rubric is inaccessible in `s2`. Use the effective date for the final. |
| Applied Statistics | The 40% lab group contributes 31.2 percentage points because 78 of 100 points are posted. The 60% exam group needs to contribute 58.8 percentage points, so the final requires **98/100** for a 90% course grade. The excused lab is excluded. |
| Field Research in `s2` | The latest assignment scan is incomplete. Field Observations retains its original `s1` source and timestamp, and the worksheet is awaiting grading. The course projection returns `incomplete`. |

## Claude Desktop on Windows

In Claude Desktop, open **Settings → Desktop app → Extensions → Manage** and choose **Edit config** under **Local MCP servers**. Older layouts expose **Edit Config** under **Settings → Developer**. The Windows configuration file is typically `%APPDATA%\Claude\claude_desktop_config.json`. After importing the fixtures, generate your Windows launch entry in the same PowerShell session. [Claude Desktop extensions](https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop) · [MCP local server setup](https://modelcontextprotocol.io/docs/2026-07-28/develop/connect-local-servers)

```powershell
@{
    mcpServers = @{
        'canvas-mcp' = @{
            command = $courseOpsExe
            args = @('serve-mcp', '--db', $courseOpsDb)
        }
    }
} | ConvertTo-Json -Depth 5
```

Merge the `canvas-mcp` entry into the existing `mcpServers` object. This preserves other server entries. Fully quit and reopen Claude Desktop. Approve tool use through the host when it prompts you. The default course scope includes the three shipped courses. Add `--course points-demo` to the launch arguments to limit it to that course. Repeat `--course` to select more than one course.

Confirm that Claude Desktop lists `canvas-mcp` as **Running**. In the new layout, **Explore → Plugins → canvas-mcp** lists the four read-only tools. In the demo chat, open **+ → Plugins → Connectors** and confirm `canvas-mcp` is enabled. Under **Tool access**, choose **Tools already loaded** to preload the tools for this conversation. A successful walkthrough includes a visible tool call and a matching snapshot and source ID. [Claude tool access](https://support.claude.com/en/articles/13730515-manage-claude-s-tool-access)

1. “Use the `canvas-mcp` tool `plan_course_grade` with `{"course_id":"points-demo","snapshot_id":"s2","target_letter":"A","scores":{"project":80},"solve_for":"final"}`. Report the required score and cite the grading-policy source ID. If you can’t call the tool, tell me.”
2. “Use `canvas-mcp` and call `list_diffs` for `points-demo` from `s1` to `s2`. Which final date should I plan around, and which assignment comes first?”
3. “Use `canvas-mcp` and call `plan_course_grade` for `partial-demo` in `s2` with an A target. Explain the assignment coverage.”

If Claude asks for syllabus data or answers from memory, the reply does not establish that the tool ran. Retry with the explicit first prompt and approve the single call if prompted. Verify the same request in MCP Inspector if Claude reports that the tool is unavailable.

## Run verification

Fully quit Claude Desktop and stop Inspector before running `cargo test` from the project folder if either host uses `target\debug\canvas-mcp.exe`. Windows can keep that executable open, and Cargo rebuilds it during the integration suite. The tests create temporary databases, check the course and semester calculations, and compare CLI results with direct MCP calls. They also cover score increments, stale provenance, repeated imports, missing GPA inputs, and denial of calls outside the server's course scope.

After building and importing, launch MCP Inspector. The current Inspector requires Node.js 24.22.1 or later on the Node 24 line. [MCP Inspector setup](https://modelcontextprotocol.io/docs/tools/inspector)

```powershell
npx.cmd -y @modelcontextprotocol/inspector "$courseOpsExe" serve-mcp --db "$courseOpsDb"
```

Connect over `stdio` in Inspector and list the tools. Call each tool with the JSON arguments below. Check both the readable result and `structuredContent`, including the snapshot, coverage, and source IDs.

| Tool | Arguments |
| --- | --- |
| `list_remaining_work` | `{"course_id":"points-demo","snapshot_id":"s2","time_zone":"America/New_York"}` |
| `plan_course_grade` | `{"course_id":"points-demo","snapshot_id":"s2","target_letter":"A","scores":{"project":80},"solve_for":"final"}` |
| `list_diffs` | `{"course_id":"points-demo","from_snapshot_id":"s1","to_snapshot_id":"s2"}` |

The Milestone 1 suite passed on Windows, and Claude Desktop returned 190/200 with the expected grading-policy source ID. The semester and grade-impact checks below cover Milestone 2.

## Semester GPA and grade impact

The semester profile lists every course that should be considered, whether it counts, its credit hours, and the semester's letter-to-grade-point scale. Set `canvas_course_id` for a linked fixture course. For a manually entered course, supply `projected_letter`. For an excluded course, set `inclusion` to `exclude` and supply an `exclusion_reason`. This is how the profile represents a pass/fail course, withdrawal, or repeat exclusion when applicable.

The shipped profile has two three-credit courses. Humanities Seminar is held at a projected B worth 3.0. To reach a 3.50 GPA, Introduction to Design needs a confirmed A target worth 4.0. In `s2`, that still requires **190/200 on the final** with a hypothetical 80/100 project. The decision uses the exact credit-weighted GPA. Display rounding does not turn a GPA below the target into a passing scenario.

```powershell
& $courseOpsExe --db $courseOpsDb --json plan-semester-gpa .\fixtures\semester-profile.json --snapshot s2 --target-gpa 3.50
& $courseOpsExe --db $courseOpsDb sync-fixture .\fixtures\snapshot-3.json
& $courseOpsExe --db $courseOpsDb --json diffs points-demo s2 s3 --scenario .\fixtures\grade-impact-scenario.json
```

The third snapshot leaves the final's deadline in place and changes the posted coursework from 270/300 to 282/300 and the A cutoff from 90% to 91%. With the same 80-point project assumption, the comparison should show **190/200 in `s2` and 184/200 in `s3`**, with each snapshot's policy source. The calculation for `s3` is `0.91 × 600 − 282 − 80 = 184`. Omit `--scenario` to compare the two achievable course-grade ranges without fixing hypothetical scores.

For MCP, call `plan_semester_gpa` with `snapshot_id` set to `s2`, `target_gpa` set to `3.5`, and the contents of [the semester profile](fixtures/semester-profile.json) as the `profile` object. Call `list_diffs` with `course_id` set to `points-demo`, `from_snapshot_id` to `s2`, `to_snapshot_id` to `s3`, and [the grade scenario](fixtures/grade-impact-scenario.json) as the `scenario` object.

Check that `plan_semester_gpa` returns a selected 3.50 scenario, the linked course's assignment targets, and a deadline-ordered action list. The action list shows each assignment's available course percentage points and any supplied effort estimate. Submitted work awaiting grading can influence the scenario and stays out of the action list. To check the error path, remove a credit value or the grade scale from a copy of the profile. Expect `incomplete` with the affected courses and missing inputs identified.

By default the planner returns up to three examples. Use `max_scenarios` or `--max-scenarios` to request up to ten. The search examines at most 10,000 combinations and partial combinations and reports when it hits a limit. For a specific set of letters, pass `selected_letters` on MCP or use `--selected-letters` with a JSON file such as `{"design":"A","humanities":"B"}`. A linked course needs a feasible, confirmed cutoff before the planner derives assignment targets.

## Grading and data boundaries

Milestone 3 adds a separate, local CLI path for an authorized Canvas test course. See the [Windows live proof](docs/live-canvas.md) for token entry, profile setup, supported endpoints, and the Canvas What-If comparison. The shareable MCP demo uses synthetic data. You can separately enable a [personal Claude Desktop course lookup](docs/browser-refresh.md#optional-claude-desktop-course-lookup) for browser-captured grades, weights, and due dates from the courses you visit.

For an approved browser-based workflow, [CanvasMCP Local Refresh](docs/browser-refresh.md) can cache your own visible Grades page automatically when you visit a selected course in Edge or Chrome. The same extension can open assignment pages in the background, on request or for work due that day, and keep the captured instructions, submission details, rubrics, and linked files in the local cache.

- Total-points grading divides earned points by all included possible points. Weighted groups apply each confirmed group weight to that group's points percentage. Positive-weight groups require included points and all group weights must total 100%.
- The engine uses exact rational arithmetic for comparisons. Hypothetical scores use the requested increment from zero, one point by default. Explicitly recorded rounding can apply half-up rounding to the course percentage. A posted zero contributes zero points. An unknown posted score requires confirmation or an explicit hypothetical score. Excused and excluded assignments are omitted from the calculation. Submitted work awaiting a grade can affect a scenario while staying out of the action order.
- The supported rules require complete assignment and grading coverage. Drop rules, extra credit, weighted grading periods, and unverified penalties require a different or confirmed model. The fixture declares such limitations through `unsupported_rules` or incomplete coverage. A user-supplied cutoff is available for a letter absent from the recorded policy. The output labels that cutoff and every supplied score as hypothetical.
- Results use the snapshot capture time for due-date status. Dates are shown in the requested IANA time zone, Eastern by default. The effective Canvas date, syllabus claim, and local planning override each retain their attribution. The planning override affects the action order and deadline clusters.
- The fixture importer accepts the synthetic instance and student IDs. The MCP dispatcher checks its course allowlist on every call, including linked courses inside a semester profile, and opens the database read-only. Course excerpts are attributed tool data. Local MCP results and any semester profiles you submit in the chat are available to the desktop host, which may send them to its model provider. Keep the desktop demo synthetic. The CLI reads profile files locally, and the server does not persist the profile in SQLite.
- MCP keeps `stdout` for protocol traffic and writes versioned trace events to `stderr`. Events contain the tool, resolved snapshot ID, policy decision, status, and timing. Tool arguments, scores, assignment titles, and source excerpts are excluded from the trace events.
- A query with missing credits, inclusion decisions, cutoffs, or assignment coverage can return `incomplete` with the inputs to confirm. A complete calculation that cannot reach the requested target returns `infeasible`. The GPA search can return valid examples even when some lower letter cutoffs are unknown. If the available cutoffs or search bounds leave the result uncertain, no definitive maximum is claimed. A malformed query or a linked course outside the configured scope returns an error.

## Recovery and cleanup

If the server cannot open the database, check that Claude Desktop uses the absolute path shown by `$courseOpsDb` and import both fixtures. If you get a snapshot ID conflict, import the supplied fixtures into a fresh database path or give the revised fixture a new snapshot ID and capture time. For a missing course, check the selected course ID and any `--course` launch arguments.

To remove the local demo data, quit Claude Desktop and Inspector, then delete the demo SQLite file and any SQLite sidecars with the same basename. Remove the `canvas-mcp` entry from the Claude Desktop config to stop launching the server.
