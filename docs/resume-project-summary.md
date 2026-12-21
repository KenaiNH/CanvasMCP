# CanvasMCP — Resume Project Summary

Local Model Context Protocol (MCP) server and browser-capture pipeline that lets an AI assistant answer course-grade, deadline, and assignment questions from a student’s own Canvas data.

## One-line description

Built a Windows-first Rust MCP server that caches signed-in Canvas Grades and assignment pages locally, then exposes scoped, source-attributed course data to Claude Desktop without Canvas API tokens.

## Resume bullets

- Designed and implemented a local MCP server in Rust that serves course grades, assignment details, and due-today work to Claude Desktop over stdio.
- Built a Chrome/Edge Manifest V3 extension and native-messaging host that capture a student’s visible Canvas Grades and assignment pages from the signed-in browser session.
- Stored captures in a local SQLite cache with schema migrations, snapshot history, and capture timestamps so later queries can report when the data was observed.
- Added background capture that opens Grades or assignment pages in a minimized window, keeps the active tab focused, and refreshes newly visited courses automatically.
- Implemented course lookup by Canvas name or numeric ID, including short codes such as `AI 311` and `DATA102`, and shared newly visited courses when the local profile allows every visited class.
- Added on-demand and daily assignment lookup for instructions, submission details, rubrics, and linked files, with extracted text for readable file types.
- Kept the personal connector read-oriented for grades and scoped to the bound student profile; the demo MCP server uses synthetic fixtures for grade planning, deadline diffs, and semester GPA scenarios.
- Wrote automated Rust tests for snapshot storage, course-scope checks, name matching, due-date rules, and CLI/MCP result parity.

## What the system does

CanvasMCP has two MCP surfaces that share one grade and snapshot engine:

1. **Personal Canvas lookup (`canvas-personal`)**  
   Reads the local browser cache for the signed-in student. Claude can ask for a current grade, full course details, one assignment, or work due today.

2. **Synthetic planning demo (`canvas-mcp`)**  
   Uses imported fixture snapshots to plan course grades, list remaining work, compare snapshot changes, and project semester GPA. This path is for local demonstration and does not use a live Canvas account.

A separate CLI uses the same SQLite database and calculation engine.

## Personal MCP capabilities

| Tool | What it returns |
| --- | --- |
| `current_grade` | Displayed Canvas total for one course, capture time, and whether ungraded work was included |
| `course_details` | Displayed total, assignment scores, points possible, group weights, due dates, and capture time |
| `assignment_details` | Instructions, submission details, rubric, linked files, due date, and capture time; can refresh the assignment page in the background |
| `assignments_due_today` | Assignments due on the current local date across shared courses, with cached details when the daily pull has already saved them |

Lookup accepts a Canvas course name, short code, or numeric course ID. Assignment lookup accepts an assignment name or ID.

## Capture and data capabilities

- Captures the student’s own Grades page: course title, assignment rows, posted scores, displayed grades, due labels, group weights, and the displayed overall percentage when Canvas shows one.
- Captures assignment pages for instructions, submission types, allowed attempts, availability, lock state, rubric rows, and Canvas file links.
- Extracts text from linked text, JSON, XML, or XHTML files; other files keep the Canvas name and link.
- Refreshes a course when the student opens it, including from Modules or the course home page.
- On the first Canvas visit of each Eastern calendar day, pulls assignment pages for work due that day.
- Coalesces repeat visits to the same course for one minute.
- Skips What-If grade views, masquerade sessions, and pages that are not the student’s own Grades view.
- Keeps the last successful snapshot if a later refresh fails.

## Planning demo capabilities

- `list_remaining_work` — future, overdue, or submitted work with effective dates, attributed claims, coverage, and deadline clusters
- `plan_course_grade` — target percent or letter, optional hypothetical scores, and the score needed on a selected assignment
- `list_diffs` — deadline, grade, rule, and coverage changes between snapshots, with prior and current projections
- `plan_semester_gpa` — credit-weighted GPA scenarios from a user-supplied semester profile

The grade engine supports total-points and weighted-group models, exact rational comparisons, excused or excluded work, and incomplete results when coverage or policy inputs are missing.

## Architecture

```text
Canvas in Chrome/Edge
        │
        ▼
CanvasMCP Local Refresh extension
        │  native messaging
        ▼
canvas-mcp.exe  →  local SQLite cache
        │
        ▼
Claude Desktop MCP tools
```

- **Language / runtime:** Rust, Tokio, SQLite
- **Browser:** Chrome or Edge Manifest V3 extension, native messaging host
- **Assistant integration:** MCP over stdio for Claude Desktop
- **Storage:** local cache under `%LOCALAPPDATA%\CanvasMcp\BrowserCapture`
- **Time zone default:** `America/New_York`

## Design constraints worth mentioning

- Personal lookup uses the student’s signed-in browser session and does not require a Canvas API token.
- Captured data stays in a local cache; Claude may receive tool results when the user asks a question.
- The personal connector is bound to one student profile and one Canvas origin.
- Missing scores, weights, totals, or assignment details are reported as unavailable rather than invented.
- The demo MCP server is limited to synthetic courses and opens its database read-only.

## Suggested resume project entry

**CanvasMCP — Local Canvas MCP Server and Browser Capture**  
Rust · SQLite · Chrome Extensions · MCP · Claude Desktop

Built a local MCP server that lets Claude Desktop answer grade, deadline, and assignment questions from a student’s Canvas courses. Implemented a browser extension and native host that capture signed-in Grades and assignment pages into SQLite, then exposed scoped tools for current grades, course details, assignment lookup, and due-today work. Added automatic refresh for newly visited courses, background capture that leaves the active tab in place, and tests for storage, scope, and name matching.

## Interview talking points

- Why native messaging and a local cache were used instead of a Canvas API token
- How course scope, student binding, and read-only MCP queries limit what the assistant can see
- How background capture preserves the user’s current tab while still refreshing Grades
- How snapshot timestamps and source IDs keep answers tied to a specific capture
- How the synthetic demo and the personal connector share one engine but different data boundaries
