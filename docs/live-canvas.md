# Live Canvas proof on Windows

Use an authorized Canvas test course and an account with active student access. Confirm that your Canvas instance permits a personal access token for developer testing. Instructure documents manual tokens for personal testing and OAuth for applications used by other people. At UT Knoxville, use Online@UT guidance or ask the Canvas Support Team about token availability. Campus restrictions and What-If parity are recorded only after you test them. [Canvas authentication](https://developerdocs.instructure.com/services/canvas/oauth2/file.oauth) · [UT Canvas support](https://oit.utk.edu/news/use-ut-canvas-support-documentation/)

## 1. Build and test

From the project folder in PowerShell 7, fully quit Claude Desktop and stop Inspector first if either is running the project’s debug executable.

~~~powershell
cargo test --locked
cargo build --locked
$canvasExe = (Resolve-Path .\target\debug\canvas-mcp.exe).Path
~~~

These commands use synthetic test data. They do not need a Canvas token. Keep the same PowerShell window for the remaining steps.

## 2. Discover your student and course IDs

If your campus permits personal tokens and you do not have one yet, open Canvas **Account → Settings → Approved Integrations → New Access Token**. For **Purpose**, enter `CanvasMCP personal read-only proof`. Set an expiration just after your planned test. Generate the token and copy it for the hidden terminal prompt. If **New Access Token** is absent, ask campus Canvas support about developer-testing access. [Instructure token settings](https://community.instructure.com/en/instructure/kb/articles/662901-how-do-i-manage-api-access-tokens-in-my-user-account)

Open your authorized test course in Canvas. Use the HTTPS origin of the course page, meaning the address up through the host name. For an address such as `https://school.instructure.com/courses/123`, enter `https://school.instructure.com`.

~~~powershell
$canvasOrigin = Read-Host 'Canvas HTTPS origin'
& $canvasExe canvas-courses --origin $canvasOrigin
~~~

At the **Canvas access token (input hidden)** prompt, paste the personal testing token and press Enter. The program displays the signed-in Canvas student ID and confirmed active student courses. Use the ID of the authorized test course. If Canvas blocks token generation or authentication, stop the live proof for that instance and use the synthetic demo. A redirect requires checking the canonical Canvas origin before attempting another request.

## 3. Create the profile and sync the selected course

Paste this block. It asks for the two IDs shown in step 2 and keeps the profile and database under your Windows local app data.

~~~powershell
$studentId = [uint64](Read-Host 'Signed-in Canvas student ID from step 2')
$courseId = [uint64](Read-Host 'Authorized active Canvas course ID from step 2')
$liveFolder = Join-Path $env:LOCALAPPDATA "CanvasMcp\LiveProof-$([guid]::NewGuid())"
New-Item -ItemType Directory -Path $liveFolder | Out-Null
$liveProfile = Join-Path $liveFolder 'profile.json'
$liveDb = Join-Path $liveFolder 'canvas.sqlite'

@{
    origin = $canvasOrigin
    student_id = $studentId
    courses = @(@{ id = $courseId })
} | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $liveProfile -Encoding utf8

$liveArgs = @('--db', $liveDb, '--canvas-profile', $liveProfile)
& $canvasExe @liveArgs sync-canvas
& $canvasExe @liveArgs remaining-work "$courseId"
~~~

Enter the same token at the hidden prompt. Keep it out of the profile, chat, terminal commands, and test notes. A course outside the profile is denied. If a different user signs in with the token, the connector stops before importing. If a selected course is no longer confirmed active, the connector records limited coverage and keeps earlier observations dated to their original snapshots.

If all assignments were read but only the late policy or grading periods are restricted, use course documentation or an authorized course owner to establish the applicable rules. Independently confirmed rules can go in the profile. A confirmation cannot override an observed Canvas rule, a network failure, or an incomplete assignment scan.

~~~powershell
$profileEdit = Get-Content -LiteralPath $liveProfile -Raw | ConvertFrom-Json -AsHashtable
# Uncomment only the statement for each rule you independently confirmed.
# $profileEdit.courses[0]['confirm_no_late_or_missing_deductions'] = $true
# $profileEdit.courses[0]['confirm_single_grading_period'] = $true
$profileEdit | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $liveProfile -Encoding utf8
& $canvasExe @liveArgs sync-canvas
~~~

## 4. Compare with Canvas What-If Grades

Read the result without fixing any hypothetical scores. The 0% target is used here to show the range and the inputs, so it does not require an exposed letter cutoff.

~~~powershell
$baseline = & $canvasExe @liveArgs --json plan-course-grade "$courseId" --target-percent 0 | ConvertFrom-Json
$baseline.status
$baseline.coverage.sources | ConvertTo-Json -Depth 6
$baseline.data.grade.inputs_to_confirm
~~~

Proceed if the result is `ok`. In Canvas **Grades**, clear any previous What-If inputs for this comparison and enter a hypothetical point score for every assignment the block below asks about. Use the same values in PowerShell. Leave recorded grades as posted and turn off **Calculate based only on graded assignments** so Canvas includes all eligible work. Pick an authorized course with ungraded work and a visible final-total display. [Canvas What-If Grades](https://community.instructure.com/en/instructure/kb/articles/661309-how-do-i-approximate-my-assignment-scores-using-the-what-if-grades-feature)

~~~powershell
if ($baseline.status -ne 'ok') { throw 'Review coverage before making a What-If comparison.' }
$scoreArgs = @()
foreach ($property in $baseline.data.grade.plan.remaining_grade_impact.PSObject.Properties) {
    $assignmentId = $property.Name
    $assignment = $baseline.data.assignments | Where-Object { $_.assignment_id -eq $assignmentId }
    $score = Read-Host ("Hypothetical points for {0} (out of {1})" -f $assignment.title, $assignment.points_possible)
    $scoreArgs += @('--score', "$assignmentId=$score")
}
$projection = & $canvasExe @liveArgs --json plan-course-grade "$courseId" --snapshot $baseline.snapshot_id --target-percent 0 --score-increment 0.01 @scoreArgs | ConvertFrom-Json
$projection.status
$projection.data.grade.plan | Select-Object achievable_min_percent, achievable_max_percent
~~~

Use a dot for decimal scores and at most two decimal places with this increment. Both local bounds should be the same with all hypothetical inputs supplied. Compare that value with Canvas at its displayed precision. Repeat for a standard weighted-group course if you have authorized access to one. Clear the What-If values in Canvas when done. The connector makes only GET requests.

Record the model, coverage status, whether Canvas and the local calculation agreed at displayed precision, and any campus permission limitation. Keep the record free of the student ID, course ID, real grades, and token if sharing it.

| Model | Coverage | What-If match | Permission or rule limitation |
| --- | --- | --- | --- |
| Total points | Pending | Pending | Pending |
| Points within weighted groups | Pending | Pending | Pending |

## Endpoint coverage

| Documented GET | Data used |
| --- | --- |
| `/api/v1/users/self/profile` | Own Canvas ID to bind the token to the local profile. [Users API](https://developerdocs.instructure.com/services/canvas/resources/users) |
| `/api/v1/courses` | Active student courses and the course weighting switch. Courses with unconfirmed or mixed active role metadata are skipped. No course grade summaries are requested. [Courses API](https://developerdocs.instructure.com/services/canvas/resources/courses) |
| `/api/v1/courses/:id/assignments` | Visible assignments with effective overrides and the requesting student's submission metadata. Posted scores require a posting timestamp. An included assignment with an unconfirmed score remains unknown unless supplied as an explicit hypothesis in the plan. [Assignments API](https://developerdocs.instructure.com/services/canvas/resources/assignments) · [Submissions API](https://developerdocs.instructure.com/services/canvas/resources/submissions) |
| `/api/v1/courses/:id/assignment_groups` | Group weights and drop rules. [Assignment Groups API](https://developerdocs.instructure.com/services/canvas/resources/assignment_groups) |
| `/api/v1/courses/:id/grading_standards/:standard_id` | Percentage-to-letter cutoffs when a supported course standard is visible. A hidden or unsupported standard leaves percentage targets available when the remaining grade inputs are complete. [Grading Standards API](https://developerdocs.instructure.com/services/canvas/resources/grading_standards) |
| `/api/v1/courses/:id/grading_periods` and `/api/v1/courses/:id/late_policy` | Detect weighted or multiple periods and automatic late or missing deductions. Campus permissions may restrict these reads. [Grading Periods API](https://developerdocs.instructure.com/services/canvas/resources/grading_periods) · [Late Policy API](https://developerdocs.instructure.com/services/canvas/resources/late_policy) |

Rubrics, LTI content, submission bodies, comments, attachments, account-level settings, other learners' records, and unneeded fields are excluded from storage. The CLI never follows redirects. It follows same-origin HTTPS Canvas pagination links for the original endpoint. Incomplete pages stay marked as incomplete. Requests are sequential, with at most three attempts for throttling, 5xx, or transport failures. A long `Retry-After` ends the current attempt rather than retrying early. [Canvas pagination](https://developerdocs.instructure.com/services/canvas/basics/file.pagination) · [Canvas throttling](https://developerdocs.instructure.com/services/canvas/basics/file.throttling)

Drop rules, extra credit, out-of-bounds scores, GPA-scale assignments, weighted or multiple grading periods, conflicting weights, and automatic late or missing deductions can suppress a definitive projection. Unpublished assignments and instructor changes can affect the grade even when the captured API inputs are complete.

## Privacy and cleanup

Only the local CLI reads the live profile and database. Claude Desktop, Inspector, MCP, and semester GPA planning continue to use the fixture demo. The live connector accepts the token through a hidden terminal prompt and sends it in the authorization header to the configured Canvas HTTPS origin. It does not store it. Live CLI report output may include real assignment titles, grades, dates, and source links.

After the proof, revoke the personal testing token in Canvas if it is no longer needed. Close processes using the live database and delete the specific proof directory shown by `$liveFolder` to remove the profile, SQLite file, and any sidecars.
