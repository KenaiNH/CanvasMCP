import {readGrades} from "./reader.js";

const HOST = "com.canvasmcp.browser_capture";
const QUIET_MS = 60_000;
const running = new Set();
let pendingWrites = Promise.resolve();

const siteAccess = origin => ({origins: ["https://" + new URL(origin).hostname + "/*"]});

function native(message) {
    // Keep snapshot writes ordered even when two selected courses finish loading together.
    const work = pendingWrites.then(() => chrome.runtime.sendNativeMessage(HOST, message));
    pendingWrites = work.catch(() => {});
    return work;
}

function selectedCourse(config, url) {
    if (!config || !url) return null;
    const page = new URL(url);
    if (page.origin !== config.origin ||
        [...page.searchParams.keys()].some(key => /^(as_user_id|student_id)$/i.test(key))) return null;
    const match = /^\/courses\/([1-9]\d*)(?:\/|$)/.exec(page.pathname);
    return match && config.courses.includes(match[1]) ? match[1] : null;
}

async function readPage(tabId, origin, course, identityOnly) {
    for (let attempt = 0; attempt < 9; attempt++) {
        const [entry] = await chrome.scripting.executeScript({
            target: {tabId}, world: "MAIN", func: readGrades, args: [origin, course, identityOnly],
        });
        const result = entry?.result;
        const waitingForTotal = !identityOnly && result?.status === "ready" &&
            !result.page.canvas_total && attempt < 3;
        if (result?.status !== "loading" && !waitingForTotal) return result || {status: "unrecognized_grades_layout"};
        await new Promise(resolve => setTimeout(resolve, 300));
    }
    return {status: "unrecognized_grades_layout"};
}

async function withGrades(tab, config, course, action) {
    const page = new URL(tab.url);
    const path = "/courses/" + course + "/grades";
    if (page.pathname.replace(/\/$/, "") === path && !page.search &&
        ["", "#assignments"].includes(page.hash)) return action(tab.id);

    // Open an ordinary first-party Grades view in an inactive tab. There are no extension HTTP requests.
    const child = await chrome.tabs.create({active: false, url: "about:blank", windowId: tab.windowId});
    let timeout;
    let observe;
    let closed;
    try {
        const ready = new Promise((resolve, reject) => {
            observe = (tabId, change, changedTab) => {
                if (tabId === child.id && change.status === "complete" && changedTab.url && changedTab.url !== "about:blank") {
                    const actual = changedTab.url && new URL(changedTab.url);
                    if (actual?.origin !== config.origin || actual.pathname.replace(/\/$/, "") !== path || actual.search) {
                        reject(new Error("unexpected_grades_page"));
                    } else {
                        resolve();
                    }
                }
            };
            closed = tabId => {
                if (tabId === child.id) reject(new Error("grades_tab_closed"));
            };
            chrome.tabs.onUpdated.addListener(observe);
            chrome.tabs.onRemoved.addListener(closed);
            timeout = setTimeout(() => reject(new Error("grades_timeout")), 12_000);
        });
        // Register update handling before navigation and attach a rejection handler immediately.
        await Promise.all([ready, chrome.tabs.update(child.id, {url: config.origin + path})]);
        return await action(child.id);
    } finally {
        clearTimeout(timeout);
        if (observe) chrome.tabs.onUpdated.removeListener(observe);
        if (closed) chrome.tabs.onRemoved.removeListener(closed);
        try {
            const state = await chrome.tabs.get(child.id);
            if (!state.active) await chrome.tabs.remove(child.id);
        } catch {
            // The user may have closed the temporary tab.
        }
    }
}

async function remember(result, course) {
    const previous = (await chrome.storage.local.get("lastCapture")).lastCapture;
    const status = {
        status: result.status, course, checked: new Date().toISOString(),
        lastSaved: result.as_of || previous?.lastSaved,
        lastSavedCourse: result.as_of ? course : previous?.lastSavedCourse,
        count: result.count ?? previous?.count,
        ready: result.grade_planning_ready ?? previous?.ready,
    };
    await chrome.storage.local.set({lastCapture: status});
    return status;
}

async function refresh(tab, force = false) {
    const {captureConfig: config} = await chrome.storage.local.get("captureConfig");
    const course = selectedCourse(config, tab?.url);
    if (!config?.enabled || !course) return {status: "not_selected_course"};
    if (running.has(course)) return {status: "refresh_in_progress"};
    running.add(course);
    try {
        const key = "visit:" + course;
        const recent = (await chrome.storage.session.get(key))[key];
        if (!force && recent && Date.now() - recent < QUIET_MS) return {status: "recently_checked"};
        await chrome.storage.session.set({[key]: Date.now()});
        const response = await withGrades(tab, config, course, async tabId => {
            const result = await readPage(tabId, config.origin, course, false);
            if (result.status !== "ready") return result;
            if (result.page.identity.student !== config.student) return {status: "student_mismatch"};
            const current = (await chrome.storage.local.get("captureConfig")).captureConfig;
            if (!current?.enabled || selectedCourse(current, tab.url) !== course ||
                current.student !== config.student || current.origin !== config.origin) return {status: "paused"};
            return native({action: "save", page: result.page});
        });
        return remember(response, course);
    } catch {
        return remember({status: "refresh_failed"}, course);
    } finally {
        running.delete(course);
    }
}

chrome.tabs.onUpdated.addListener((_id, change, tab) => {
    if (tab.active && (change.status === "complete" || (change.url && tab.status === "complete"))) {
        void refresh(tab).catch(() => {});
    }
});
chrome.tabs.onActivated.addListener(({tabId}) => {
    void chrome.tabs.get(tabId).then(tab => {
        if (tab.status === "complete") return refresh(tab);
    }).catch(() => {});
});
chrome.permissions.onRemoved.addListener(() => {
    void (async () => {
        const {captureConfig: config} = await chrome.storage.local.get("captureConfig");
        if (config?.enabled && !await chrome.permissions.contains(siteAccess(config.origin))) {
            await chrome.storage.local.set({captureConfig: {...config, enabled: false}});
        }
    })().catch(() => {});
});

async function act(request) {
    if (request.action === "config") {
        const [local, host] = await Promise.all([
            chrome.storage.local.get(["captureConfig", "lastCapture"]), native({action: "config"}),
        ]);
        return {host, enabled: local.captureConfig?.enabled || false, last: local.lastCapture};
    }
    if (request.action === "pause") {
        const {captureConfig: config} = await chrome.storage.local.get("captureConfig");
        if (config) await chrome.storage.local.set({captureConfig: {...config, enabled: false}});
        return {status: "paused"};
    }
    const [tab] = await chrome.tabs.query({active: true, currentWindow: true});
    if (request.action === "refresh") return refresh(tab, true);
    if (request.action !== "enable") return {status: "invalid_request"};
    const config = await native({action: "config"});
    const course = selectedCourse(config, tab?.url);
    if (config.status !== "ready" || !course ||
        !await chrome.permissions.contains(siteAccess(config.origin))) {
        return {status: "open_selected_course"};
    }
    return withGrades(tab, config, course, async tabId => {
        const result = await readPage(tabId, config.origin, course, true);
        if (result.status !== "ready") return result;
        const binding = await native({action: "bind", page: result.identity});
        if (binding.status !== "bound") return binding;
        const student = result.identity.student;
        await chrome.storage.local.set({captureConfig: {
            enabled: true, origin: config.origin, student, courses: config.courses,
        }});
        const capture = await readPage(tabId, config.origin, course, false);
        if (capture.status !== "ready") return remember(capture, course);
        if (capture.page.identity.student !== student) return remember({status: "student_mismatch"}, course);
        return remember(await native({action: "save", page: capture.page}), course);
    });
}

chrome.runtime.onMessage.addListener((request, sender, reply) => {
    if (sender.id !== chrome.runtime.id || sender.url !== chrome.runtime.getURL("popup.html")) return false;
    act(request).then(reply, () => reply({status: "bridge_or_page_unavailable"}));
    return true;
});
