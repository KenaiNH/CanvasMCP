// Chrome serializes this function for execution on the course's Grades page.
export function readGrades(origin, course, identityOnly = false) {
    const route = "/courses/" + course + "/grades";
    if (location.origin !== origin || location.pathname.replace(/\/$/, "") !== route ||
        location.search || !["", "#assignments"].includes(location.hash)) {
        return {status: "not_own_grades_page"};
    }
    const env = window.ENV;
    const id = value => {
        if (typeof value === "number" && !Number.isSafeInteger(value)) return "";
        const text = String(value ?? "");
        return /^[1-9]\d{0,19}$/.test(text) ? text : "";
    };
    const student = id(env?.current_user_id);
    if (!student || !id(env?.student_id)) return {status: "loading"};
    if (student !== id(env.student_id) || id(env.course_id) !== course ||
        env.current_user_is_student !== true || env.current_user_is_masquerading ||
        env.real_user_id || document.querySelector('body.is-masquerading, #masquerade_bar, a[href*="stop_masquerad"]')) {
        return {status: "not_own_grades_page"};
    }
    const identity = {origin, course, student};
    if (identityOnly) return {status: "ready", identity};
    if (env.restrict_quantitative_data) return {status: "grades_restricted"};

    const visible = element => !!element && element.getClientRects().length > 0 &&
        getComputedStyle(element).visibility === "visible" && !element.closest("[hidden], [aria-hidden='true']");
    const text = element => visible(element) ? (element.innerText || "").trim() : "";
    const clean = (value, limit) => value.replace(/[\u0000-\u001f\u007f]/g, " ").replace(/\s+/g, " ").trim().slice(0, limit);
    const legacy = document.querySelector("#grades_summary");
    const modern = document.querySelector("#grade-summary-react table");
    const table = visible(legacy) ? legacy : visible(modern) ? modern : null;
    if (!table) return {status: "loading"};
    const classic = table === legacy;
    const hasWhatIf = visible(document.querySelector("#student-grades-revert")) ||
        !!table.querySelector(".grade.changed") ||
        [...table.querySelectorAll("input, button, a.revert_score_link")].some(element => {
            if (!visible(element)) return false;
            if (element.matches("a.revert_score_link, input:not([type=checkbox]):not([type=hidden])")) return true;
            return /revert (?:to )?(?:the )?(?:actual|original) score|revert what.if/i.test(
                (element.getAttribute("aria-label") || "") + " " + (element.title || "") + " " + text(element));
        });
    if (hasWhatIf) return {status: "what_if_active"};

    const rows = [...table.querySelectorAll(classic ? 'tr[id^="submission_"]' : '[data-testid="assignment-row"]')];
    if (rows.length === 0) return {status: "loading"};
    if (rows.length > 1000) return {status: "too_many_rows"};
    const numberPattern = "[+-]?(?:\\d{1,3}(?:,\\d{3})+|\\d+)(?:\\.\\d+)?";
    const divider = "\\s*(?:/|\\bout of\\b)\\s*";
    const number = new RegExp("^" + numberPattern + "$");
    const possible = new RegExp(divider + "(" + numberPattern + ")\\s*$", "i");
    const pair = new RegExp("^(" + numberPattern + ")" + divider + "(" + numberPattern + ")$", "i");
    const canonical = value => number.test(value) ? value.replace(/,/g, "").replace(/^\+/, "") : null;
    const ownTitle = cell => {
        if (!visible(cell)) return "";
        return Array.from(cell.childNodes).filter(node => node.nodeType === Node.TEXT_NODE)
            .map(node => node.textContent).join(" ").trim();
    };
    const scoreText = element => {
        if (!visible(element)) return "";
        const walk = node => {
            if (node.nodeType === Node.TEXT_NODE) return node.textContent;
            if (node.nodeType !== Node.ELEMENT_NODE || !visible(node) || node.matches(
                ".screenreader-only,.sr-only,.tooltip_wrap,[data-testid='grade-is-unread'],[role=tooltip],svg"
            )) return "";
            return Array.from(node.childNodes).map(walk).join(" ");
        };
        return clean(walk(element), 160);
    };
    // Canvas renders the overall total in both the sidebar and the grade table.
    // Prefer a visible percentage and withhold it if the visible copies disagree.
    const percentPattern = new RegExp("^(" + numberPattern + ")\\s*%$");
    const totalGrades = [
        ...document.querySelectorAll("#student-grades-right-content .final_grade .grade, div.student_assignment.final_grade .grade"),
        ...table.querySelectorAll("tr.final_grade .grade"),
    ];
    const totals = new Set(totalGrades.map(element =>
        canonical(percentPattern.exec(scoreText(element))?.[1] || ""),
    ).filter(value => value !== null));
    const letterPattern = /^[A-Z][+-]?$/;
    const totalLetter = text(document.getElementById("final_letter_grade_text"));
    const onlyGraded = document.getElementById("only_consider_graded_assignments");
    const canvasTotal = totals.size === 1 ? {
        percent: totals.values().next().value,
        letter: letterPattern.test(totalLetter) ? totalLetter : null,
        basis: visible(onlyGraded) && onlyGraded.type === "checkbox"
            ? onlyGraded.checked ? "graded_only" : "all_assignments"
            : "unspecified",
    } : null;
    const dueDate = cell => {
        const time = cell?.querySelector("time[datetime]");
        const iso = visible(time) ? time.getAttribute("datetime") : null;
        if (!iso || !/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/.test(iso)) return null;
        const instant = new Date(iso);
        return Number.isNaN(instant.getTime()) ? null : instant.toISOString();
    };
    const weightBox = [...document.querySelectorAll('[aria-label="Assignment Weights"]')].find(visible);
    let model = null;
    const weights = Object.create(null);
    const weightText = text(weightBox);
    if (/course assignments are not weighted/i.test(weightText)) model = "total_points";
    if (/assignments are weighted by group/i.test(weightText)) {
        let hasDuplicate = false;
        for (const row of weightBox.querySelectorAll("tbody tr")) {
            const label = clean(text(row.querySelector("th")), 180);
            const raw = text(row.querySelector("td")).replace(/\s*%$/, "").trim();
            const weight = canonical(raw);
            if (!label || label === "Total" || weight === null) continue;
            hasDuplicate ||= Object.hasOwn(weights, label);
            weights[label] = weight;
        }
        if (!hasDuplicate && Object.keys(weights).length > 0) model = "weighted_groups";
    }

    const periods = visible(document.querySelector("#grading_period_select_menu")) ||
        [...document.querySelectorAll("[aria-label]")].some(element =>
            visible(element) && /^grading period$/i.test(element.getAttribute("aria-label")));
    let limited = periods || !!document.querySelector('[data-testid="suppressed-assignment-notification"]');
    const output = new Map();
    for (const row of rows.filter(visible)) {
        const titleCell = classic ? row.querySelector(".title") : row.cells?.[0];
        const link = titleCell?.querySelector(classic ? 'a[href*="/assignments/"]' : '[data-testid="assignment-link"]');
        let assignment = classic ? id(row.id.replace(/^submission_/, "")) : "";
        if (visible(link)) {
            const url = new URL(link.href, origin);
            const match = url.origin === origin && /^\/courses\/([1-9]\d*)\/assignments\/([1-9]\d*)(?:\/submissions\/(?:[1-9]\d*)?)?\/?$/.exec(url.pathname);
            if (!match || match[1] !== course || (assignment && match[2] !== assignment)) {
                limited = true;
                continue;
            }
            assignment = id(match[2]);
        }
        const title = clean(text(link) || ownTitle(titleCell), 180);
        if (!assignment || !title || output.has(assignment)) {
            limited = true;
            continue;
        }
        const scoreCell = classic ? row.querySelector(".assignment_score") : row.cells?.[3];
        const scoreContainer = classic ? scoreCell?.querySelector(".grade") : scoreCell?.querySelector('[role="button"]');
        const dueCell = classic ? row.querySelector(".due") : row.cells?.[1];
        const statusCell = classic ? row.querySelector(".status") : row.cells?.[2];
        const status = clean(text(statusCell), 100);
        const statusLabel = (row.getAttribute("aria-label") || "") + " " + status;
        const score = row.dataset.muted === "true" ? "" : scoreText(scoreContainer);
        const split = pair.exec(score);
        const points = split ? canonical(split[2]) : canonical(
            possible.exec(classic ? scoreText(scoreContainer?.parentElement || scoreCell) : score)?.[1] || "",
        );
        const posted = split ? canonical(split[1]) : canonical(score);
        const percentage = percentPattern.exec(score);
        const displayedGrade = percentage ? canonical(percentage[1]) + "%" : letterPattern.test(score) ? score : null;
        const excused = /\bexcused\b/i.test(statusLabel) || /^(?:ex|excused)(?:\s*\/.*)?$/i.test(score);
        const excluded = excused || visible(row.querySelector(".toggle_final_grade_info")) ||
            /does not count toward (?:the )?final grade/i.test(statusLabel);
        const state = excused ? "excused" : posted !== null || displayedGrade !== null ? "graded" :
            /\bsubmitted\b/i.test(status) || text(row.querySelector(".submitted")) ? "submitted_ungraded" :
            /\bmissing\b/i.test(status) ? "unsubmitted" : "unknown";
        const otherTitleText = text(titleCell).split(/\n+/).map(value => value.trim()).filter(value => value && value !== title);
        const group = clean(classic ? text(titleCell.querySelector(".context")) :
            otherTitleText.length === 1 ? otherTitleText[0] : "", 180);
        const due = clean(text(dueCell), 120);
        output.set(assignment, {
            id: assignment, title, group: group || null, due_at: dueDate(dueCell),
            due_text: due || null, points_possible: points, posted_score: state === "graded" ? posted : null,
            displayed_grade: state === "graded" ? displayedGrade : null,
            state, excluded,
        });
    }
    if (output.size === 0) return {status: "unrecognized_grades_layout"};
    const header = document.querySelector('#breadcrumbs li a[href="/courses/' + course + '"]');
    const title = clean(text(header), 180) || "Canvas course " + course;
    return {status: "ready", page: {
        identity, title, items: [...output.values()], model, weights, limited, canvas_total: canvasTotal,
    }};
}
