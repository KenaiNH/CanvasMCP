# Refresh Canvas when you open a class

CanvasMCP Local Refresh is a Windows extension for Edge and Chrome. Bind it to your own student account using a course you’re enrolled in. You can then enable refresh for every course you open on that Canvas site. When you open Modules, Assignments, or another course page, the extension loads Grades in a separate, unfocused window that starts minimized. It saves the visible data and capture time locally and closes the temporary window. Your current page stays in place. Windows can briefly show the minimized window in the taskbar. Visits to the same course are coalesced for one minute. [Chrome windows API](https://developer.chrome.com/docs/extensions/reference/api/windows/)

Only the selected course's visible title, assignment labels, due dates, points, grades, grading indicators, and displayed overall percentage are sent to a local executable over the browser’s native messaging pipe. It skips mismatched student views and declines to save a Grades page with active What-If inputs. The extension does not enter credentials, change scores, or request Canvas APIs. The cache and student binding are under `%LOCALAPPDATA%\CanvasMcp\BrowserCapture`. [Canvas student Grades guide](https://community.instructure.com/en/en/kb/articles/661305-unknown) · [Chrome native messaging](https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging) · [Edge native messaging](https://learn.microsoft.com/en-us/microsoft-edge/extensions/developer-guide/native-messaging)

## 1. Build and load the extension

Run this from the project folder in PowerShell 7. The browser bridge uses the release executable.

~~~powershell
cargo test --locked
cargo build --release --locked
(Resolve-Path .\browser-extension).Path
~~~

In Edge, go to **`edge://extensions`**. In Chrome, go to **`chrome://extensions`**. Turn on **Developer mode**, choose **Load unpacked**, and select the directory printed by the last command. Copy the extension’s **ID** from its details. If a managed browser blocks unpacked extensions, use the campus-approved browser distribution process.

## 2. Register the local bridge

Open the Canvas course you want to use. For an address like `https://school.instructure.com/courses/12345/modules`, enter only `https://school.instructure.com` as the origin and **12345** as the course ID. Use your own student account and course. Paste this block into the same PowerShell window:

~~~powershell
$browser = Read-Host 'Type Edge or Chrome'
$extensionId = Read-Host 'CanvasMCP extension ID from the browser extensions page'
$origin = Read-Host 'HTTPS origin from your Canvas course address'
$courseId = [uint64](Read-Host 'Course number from the URL')
& .\scripts\Install-BrowserCapture.ps1 -Browser $browser -ExtensionId $extensionId -CanvasOrigin $origin -CourseId $courseId
~~~

To select several courses on initial setup, pass a comma-separated list of numeric IDs with `-CourseId`. The setup registers one approved extension per browser choice in your Windows user profile.

## 3. Enable and verify automatic refresh

1. In that browser, open the selected Canvas course while signed into your own student account. Open **CanvasMCP Local Refresh**. Check **Refresh every course I open on this Canvas site** if you want automatic capture for newly visited courses. Click **Enable automatic refresh** and approve site access for your Canvas host. To change the setting on an existing installation, open an original selected course, click **Pause**, then set the checkbox and re-enable refresh.
2. Open a course page such as **Modules** and stay on that page. After a few seconds, the extension popup should show a new **Last saved** time and the course name. You can also use **Refresh now** to capture immediately. **Pause** stops automatic refresh and keeps prior snapshots.
3. To inspect the latest saved grades and dates locally, run:

~~~powershell
$cache = Join-Path $env:LOCALAPPDATA 'CanvasMcp\BrowserCapture'
$exe = (Resolve-Path .\target\release\canvas-mcp.exe).Path
$argsForCache = @('--db', (Join-Path $cache 'browser.sqlite'), '--canvas-profile', (Join-Path $cache 'profile.json'))
& $exe @argsForCache current-grade "$courseId"
$gradeRows = & $exe @argsForCache --json plan-course-grade "$courseId" --target-percent 0 | ConvertFrom-Json
$gradeRows.snapshot_id
$gradeRows.as_of
$gradeRows.data.assignments | Format-Table title, effective_due_at, display_due_text, posted_score, points_possible, state
$gradeRows.data.groups | Format-Table title, weight_percent
~~~

The `current-grade` command reports the percentage directly from Canvas, its capture time, and whether the Grades page included ungraded assignments. It works even when a final projection needs more inputs. For an existing installation, reload **CanvasMCP Local Refresh** on the browser’s Extensions page, then click **Refresh now** to capture the displayed total. Snapshots made before this update remain available for assignment history.

If a displayed due date has no machine-readable timestamp with a time zone, the cache retains the visible date label. If Canvas shows a What-If score, revert to actual scores in Canvas before retrying. Browser verification checks a real Grades layout. An unsupported layout or login screen leaves the previous cache in place. [Canvas Grades template](https://github.com/instructure/canvas-lms/blob/master/app/views/gradebooks/grade_summary.html.erb) · [Canvas Grades table rows](https://github.com/instructure/canvas-lms/blob/master/ui/features/grade_summary/react/GradeSummary/AssignmentTableRows/AssignmentRow.tsx)

Canvas can display an assignment grade as a percentage or letter. The cache keeps that value in `displayed_grade` and preserves `posted_score` for point scores. To compare a course projection with Canvas What-If, use a course that exposes posted points, points possible, and a displayed total, with a confirmed grading policy. [What-If comparison steps](live-canvas.md#4-compare-with-canvas-what-if-grades)

## Optional grading policy confirmation

Browser captures start as visibility-limited snapshots. The planner needs confirmation that the visible rows include every assignment to count and that your course uses standard total points or points within weighted groups. Only proceed if you have verified the model and confirmed that drops, extra credit, weighted grading periods, and automatic penalties do not affect this calculation. The browser still needs usable points and weighting on the visible page.

After you confirm those facts in Canvas or with the course owner, create a local `rules.json` in the cache directory. This example uses an explicitly verified 90% A cutoff. Replace it with the actual cutoff, or leave the cutoffs object empty to use percentage targets.

~~~powershell
$rules = @{}
$rules["$courseId"] = @{
    confirm_visible_assignment_set = $true
    confirm_standard_grading = $true
    letter_cutoffs = @{ A = 90 }
}
$rules | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $cache 'rules.json') -Encoding utf8
~~~

Click **Refresh now** and run the local grade command again. New snapshots record that these rules were supplied by you. Existing snapshots keep their original coverage.

## Optional Claude Desktop course lookup

The `canvas-mcp` entry in the demo reads synthetic fixtures. To share Canvas courses with Claude Desktop, add a separate `canvas-personal` entry. Use `current_grade` for the displayed total and `course_details` for assignment scores, group weights, and due dates. Use `assignment_details` for one assignment's instructions, submission requirements, rubric, and linked files, and `assignments_due_today` for work due on the current date in `America/New_York`. Both grade tools report the time and source of the latest browser capture and accept a Canvas course name or numeric ID. Claude may send these results to Anthropic when you use the tools. If automatic refresh is enabled for every course you open, Claude can read each newly captured course after that visit. You do not need to add another `--course` entry or restart Claude for that new class.

On the first Canvas visit of each Eastern calendar day, the extension opens assignment pages that are due that day in the same minimized background window used for Grades, saves the visible details locally, and closes the window. Asking Claude for `assignment_details` does the same lookup on demand. Keep Chrome open and signed in to Canvas for those captures. Dates without a machine-readable time zone count as today when the visible due label matches that day's date. Linked text files can include extracted text; other files keep the Canvas name and link.

From PowerShell in the project folder, run `cargo build --release --locked`, then list the locally captured courses. Set `$sharedIds` to the IDs you want to share.

~~~powershell
$cache = Join-Path $env:LOCALAPPDATA 'CanvasMcp\BrowserCapture'
$exe = (Resolve-Path .\target\release\canvas-mcp.exe).Path
$cacheArgs = @('--db', (Join-Path $cache 'browser.sqlite'), '--canvas-profile', (Join-Path $cache 'profile.json'))
& $exe @cacheArgs cached-courses
$sharedIds = @('12345', '67890')
$courseArgs = foreach ($sharedId in $sharedIds) { '--course'; $sharedId }
@{ 'canvas-personal' = @{
    command = $exe
    args = $cacheArgs + @('serve-personal-mcp') + $courseArgs
} } | ConvertTo-Json -Depth 4
~~~

Merge the generated entry into `mcpServers` in Claude Desktop’s config and fully quit and reopen Claude. Enable `canvas-personal` and ask “Show my grades, assignment-group weights, and due dates for Database Design.” You can also ask for one assignment by name, such as “Show the instructions and rubric for Homework 8 in AI 311,” or “What assignments are due today?” If Canvas stores a short course code in the cache, you can add a full name with `--course-name` and a single `12345=Database Design` argument for a shared ID. If two shared courses match, give the full Canvas name or numeric course ID. A missing weight or score means the capture has no value for it. Automatic capture saves newly visited courses locally. If the extension is set to refresh every course you open, those new captures become available to Claude after the visit. To stop sharing courses, turn that setting off or remove the `--course` entry and restart Claude. [Claude Desktop local MCP setup](https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop)
