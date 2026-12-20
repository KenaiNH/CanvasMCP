const elements = Object.fromEntries(["scope", "status", "enable", "refresh", "pause", "last"]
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
    snapshot_write_failed: "Unable to save the snapshot to the local database.",
    unusable_page: "The Grades page did not contain a usable set of assignment rows.",
    too_many_rows: "This Grades view exceeds the local capture limit.",
    profile_mismatch: "The saved student profile does not match the bridge settings.",
    invalid_rules_file: "Check the browser capture rules file.",
};

let config;
let busy = false;
let enabled = false;

function buttons() {
    elements.enable.disabled = busy || config?.status !== "ready" || enabled;
    elements.refresh.disabled = busy || !enabled;
    elements.pause.disabled = busy || !enabled;
}

async function load() {
    const state = await chrome.runtime.sendMessage({action: "config"});
    config = state.host;
    enabled = !!state.enabled && config?.status === "ready";
    if (config?.status === "ready") {
        elements.scope.textContent = config.origin + " · Courses " + config.courses.join(", ");
        if (!elements.status.textContent) elements.status.textContent = enabled
            ? "Refresh is on for the selected courses." : "Open a selected course, then enable automatic refresh.";
    } else {
        elements.scope.textContent = "Local bridge unavailable.";
        elements.status.textContent = messages[config?.status] || messages.bridge_or_page_unavailable;
    }
    if (state.last?.lastSaved) {
        elements.last.textContent = "Last saved " + new Date(state.last.lastSaved).toLocaleString() +
            (state.last.lastSavedCourse ? " for course " + state.last.lastSavedCourse + "." : ".");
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
        const result = await chrome.runtime.sendMessage({action});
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
