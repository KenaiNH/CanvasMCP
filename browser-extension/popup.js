const elements = Object.fromEntries(["scope", "status", "enable", "refresh", "pause", "last", "all-courses"]
    .map(id => [id, document.getElementById(id)]));
const messages = {
    saved: "Saved a local Canvas Grades snapshot.",
    paused: "Automatic refresh is paused.",
    student_mismatch: "The signed-in student differs from the local profile.",
    not_own_grades_page: "Open your own student Grades page in the selected course.",
    grades_restricted: "Canvas restricts numeric grades in this view.",
    what_if_active: "This page shows What-If scores. The earlier snapshot is still available.",
    unrecognized_grades_layout: "CanvasMCP could not read this Grades layout.",
    out_of_scope: "The page is outside the configured course scope.",
    open_selected_course: "Open one of the selected Canvas courses before enabling refresh.",
    not_selected_course: "Open a selected Canvas course to refresh it.",
    bridge_or_page_unavailable: "The local bridge or Canvas page is unavailable. Check the setup guide.",
    refresh_failed: "Unable to refresh. The last saved snapshot is still available.",
    capture_window_unavailable: "Unable to open the background Grades window. The last saved snapshot is still available.",
    capture_timeout: "Canvas Grades did not finish loading in the background window. The last saved snapshot is still available.",
    unexpected_capture_page: "The background window did not stay on your Grades page. The last saved snapshot is still available.",
    capture_tab_closed: "The background Grades window closed before capture finished. The last saved snapshot is still available.",
    native_disconnected: "The local bridge disconnected during refresh. The last saved snapshot is still available.",
    snapshot_write_failed: "Unable to save the snapshot to the local database.",
    unusable_page: "The Grades page did not contain a usable set of assignment rows.",
    too_many_rows: "This Grades view exceeds the local capture limit.",
    profile_mismatch: "The saved student profile does not match the bridge settings.",
    profile_write_failed: "Could not save the local refresh settings.",
    invalid_rules_file: "Check the browser capture rules file.",
};

let config;
let busy = false;
let enabled = false;

function buttons() {
    elements["all-courses"].disabled = busy || config?.status !== "ready" || enabled;
    elements.enable.disabled = busy || config?.status !== "ready" || enabled;
    elements.refresh.disabled = busy || !enabled;
    elements.pause.disabled = busy || !enabled;
}

async function load() {
    const state = await chrome.runtime.sendMessage({action: "config"});
    config = state.host;
    enabled = !!state.enabled && config?.status === "ready";
    if (config?.status === "ready") {
        elements["all-courses"].checked = !!config.all_visited_courses;
        elements.scope.textContent = config.origin + (config.all_visited_courses
            ? " · All visited courses" : " · Courses " + config.courses.join(", "));
        if (!elements.status.textContent) elements.status.textContent = enabled
            ? "Automatic refresh is on." : "Open a selected course, then enable automatic refresh.";
    } else {
        elements.scope.textContent = "Local bridge unavailable.";
        elements.status.textContent = messages[config?.status] || messages.bridge_or_page_unavailable;
    }
    if (state.last?.lastSaved) {
        const course = state.last.lastSavedTitle || state.last.lastSavedCourse;
        elements.last.textContent = "Last saved " + new Date(state.last.lastSaved).toLocaleString() +
            (course ? " for " + course + "." : ".");
    }
    buttons();
}

async function run(action, permission) {
    if (busy) return;
    busy = true;
    buttons();
    try {
        if (permission && !await permission) {
            elements.status.textContent = "Site access was declined.";
            return;
        }
        elements.status.textContent = "Checking Canvas…";
        const result = await chrome.runtime.sendMessage({action, allVisitedCourses: elements["all-courses"].checked});
        elements.status.textContent = messages[result.status] || "Canvas refresh status: " + result.status.replaceAll("_", " ") + ".";
        await load();
    } catch {
        elements.status.textContent = messages.bridge_or_page_unavailable;
    } finally {
        busy = false;
        buttons();
    }
}

elements.enable.addEventListener("click", () => {
    if (!config || busy) return;
    const pattern = new URL(config.origin).hostname;
    void run("enable", chrome.permissions.request({origins: ["https://" + pattern + "/*"]}));
});
elements.refresh.addEventListener("click", () => void run("refresh"));
elements.pause.addEventListener("click", () => void run("pause"));
void load().catch(() => { elements.status.textContent = messages.bridge_or_page_unavailable; });
