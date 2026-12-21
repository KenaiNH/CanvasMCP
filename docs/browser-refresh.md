# Refresh Canvas when you open a class

CanvasMCP Local Refresh is a Windows extension for Edge and Chrome. Enable it once for your own student account and up to five course IDs. When you open one of those courses, it reads the normal Grades page. If you open another course tab such as Modules, the extension briefly opens Grades in an inactive tab. Frequent visits to the same course are coalesced for one minute.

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

1. In that browser, open the selected Canvas course while signed into your own student account. Open **CanvasMCP Local Refresh**, click **Enable automatic refresh**, and approve site access for your Canvas host. The extension binds the local profile to the student account shown on Grades.
2. Check that the extension says **Saved a local Canvas Grades snapshot**. Wait one minute, then visit the class again to verify that a new capture time appears. Use **Refresh now** to check again immediately. **Pause** stops automatic refresh and keeps prior snapshots.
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
~~~

The `current-grade` command reports the percentage directly from Canvas, its capture time, and whether the Grades page included ungraded assignments. It works even when a final projection needs more inputs. For an existing installation, reload **CanvasMCP Local Refresh** on the browser’s Extensions page, then click **Refresh now** to capture the displayed total. Snapshots made before this update remain available for assignment history.

If a displayed due date has no machine-readable timestamp with a time zone, the cache retains the visible date label. If Canvas shows a What-If score, revert to actual scores in Canvas before retrying. Browser verification checks a real Grades layout. An unsupported layout or login screen leaves the previous cache in place. [Canvas Grades template](https://github.com/instructure/canvas-lms/blob/master/app/views/gradebooks/grade_summary.html.erb) · [Canvas Grades table rows](https://github.com/instructure/canvas-lms/blob/master/ui/features/grade_summary/react/GradeSummary/AssignmentTableRows/AssignmentRow.tsx)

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

Click **Refresh now** and run the local grade command again. New snapshots record that these rules were supplied by you. Existing snapshots keep their original coverage. The browser cache stays local to the CLI, and the Claude Desktop MCP demo continues to use synthetic fixtures.
