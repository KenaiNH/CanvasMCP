import {readGrades} from "./reader.js";

const HOST = "com.canvasmcp.browser_capture";
const QUIET_MS = 60_000;
const running = new Set();
const captureWindows = new Set();
let pendingWrites = Promise.resolve();

const siteAccess = origin => ({origins: ["https://" + new URL(origin).hostname + "/*"]});

function native(message) {
    // Keep snapshot writes ordered even when two selected courses finish loading together.
    const work = pendingWrites.then(() => chrome.runtime.sendNativeMessage(HOST, message));
    pendingWrites = work.catch(() => {});
    return work;
}

function courseFromUrl(origin, url) {
    if (!origin || !url) return null;
    const page = new URL(url);
    if (page.origin !== origin ||
        [...page.searchParams.keys()].some(key => /^(as_user_id|student_id)$/i.test(key))) return null;
    return /^\/courses\/([1-9]\d{0,19})(?:\/|$)/.exec(page.pathname)?.[1] || null;
}

const allowsCourse = (host, course) => host.all_visited_courses || host.courses.includes(course);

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

    // Keep normal Canvas navigation in its own minimized window so the user's tab strip stays put.
    const capture = await chrome.windows.create({
        url: "about:blank", type: "popup", focused: false, state: "minimized", incognito: tab.incognito,
    });
    const windowId = capture?.id;
    if (windowId == null) throw new Error("grades_window_unavailable");
    const childId = capture.tabs?.[0]?.id;
    captureWindows.add(windowId);
    let focusedByUser = false;
    const focused = id => { if (id === windowId) focusedByUser = true; };
    chrome.windows.onFocusChanged.addListener(focused);
    let timeout;
    let observe;
    let closed;
    try {
        if (childId == null || capture.state !== "minimized" || capture.focused) {
            throw new Error("grades_window_unavailable");
        }
        const ready = new Promise((resolve, reject) => {
            observe = (tabId, change, changedTab) => {
                if (tabId === childId && change.status === "complete" && changedTab.url && changedTab.url !== "about:blank") {
                    const actual = changedTab.url && new URL(changedTab.url);
                    if (changedTab.windowId !== windowId || actual.origin !== config.origin ||
                        actual.pathname.replace(/\/$/, "") !== path || actual.search) {
                        reject(new Error("unexpected_grades_page"));
                    } else {
                        resolve();
                    }
                }
            };
            closed = tabId => {
                if (tabId === childId) reject(new Error("grades_tab_closed"));
            };
            chrome.tabs.onUpdated.addListener(observe);
            chrome.tabs.onRemoved.addListener(closed);
            timeout = setTimeout(() => reject(new Error("grades_timeout")), 12_000);
        });
        // Register update handling before navigation and attach a rejection handler immediately.
        await Promise.all([ready, chrome.tabs.update(childId, {url: config.origin + path})]);
        return await action(childId);
    } finally {
        clearTimeout(timeout);
        if (observe) chrome.tabs.onUpdated.removeListener(observe);
        if (closed) chrome.tabs.onRemoved.removeListener(closed);
        try {
            const state = await chrome.windows.get(windowId, {populate: true});
            const tabs = state.tabs || [];
            if (!focusedByUser && !state.focused && state.state === capture.state &&
                tabs.length === 1 && tabs[0].id === childId) {
                await chrome.windows.remove(windowId);
            }
        } catch {
            // The user may have closed the temporary window.
        } finally {
            chrome.windows.onFocusChanged.removeListener(focused);
            captureWindows.delete(windowId);
        }
    }
}

async function remember(result, course) {
    const previous = (await chrome.storage.local.get("lastCapture")).lastCapture;
    const status = {
        status: result.status, course, checked: new Date().toISOString(),
        lastSaved: result.as_of || previous?.lastSaved,
        lastSavedCourse: result.as_of ? course : previous?.lastSavedCourse,
        lastSavedTitle: result.as_of ? result.course_title : previous?.lastSavedTitle,
        count: result.count ?? previous?.count,
        ready: result.grade_planning_ready ?? previous?.ready,
    };
    await chrome.storage.local.set({lastCapture: status});
    return status;
}

async function refresh(tab, force = false) {
    const {captureConfig: config} = await chrome.storage.local.get("captureConfig");
    const course = courseFromUrl(config?.origin, tab?.url);
    if (!config?.enabled || !course) return {status: "not_selected_course"};
    if (running.has(course)) return {status: "refresh_in_progress"};
    running.add(course);
    try {
        const key = "visit:" + course;
        const recent = (await chrome.storage.session.get(key))[key];
        if (!force && recent && Date.now() - recent < QUIET_MS) return {status: "recently_checked"};
        const host = await native({action: "config"});
        if (host.status !== "ready") return remember(host, course);
        if (host.origin !== config.origin || host.student !== config.student) {
            return remember({status: "profile_mismatch"}, course);
        }
        if (!allowsCourse(host, course)) return {status: "not_selected_course"};
        const response = await withGrades(tab, config, course, async tabId => {
            const result = await readPage(tabId, config.origin, course, false);
            if (result.status !== "ready") return result;
            if (result.page.identity.student !== config.student) return {status: "student_mismatch"};
            const current = (await chrome.storage.local.get("captureConfig")).captureConfig;
            if (!current?.enabled || current.student !== config.student ||
                current.origin !== config.origin) return {status: "paused"};
            return native({action: "save", page: result.page});
        });
        if (response.status === "saved") await chrome.storage.session.set({[key]: Date.now()});
        return remember(response, course);
    } catch {
        return remember({status: "refresh_failed"}, course);
    } finally {
        running.delete(course);
    }
}

chrome.tabs.onUpdated.addListener((_id, change, tab) => {
    if (!captureWindows.has(tab.windowId) && tab.active &&
        (change.status === "complete" || (change.url && tab.status === "complete"))) {
        void refresh(tab).catch(() => {});
    }
});
chrome.tabs.onActivated.addListener(({tabId, windowId}) => {
    if (captureWindows.has(windowId)) return;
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
    const course = courseFromUrl(config.origin, tab?.url);
    if (config.status !== "ready" || !course || !allowsCourse(config, course) ||
        (!request.allVisitedCourses && !config.courses.includes(course)) ||
        !await chrome.permissions.contains(siteAccess(config.origin))) {
        return {status: "open_selected_course"};
    }
    return withGrades(tab, config, course, async tabId => {
        const result = await readPage(tabId, config.origin, course, true);
        if (result.status !== "ready") return result;
        const binding = await native({action: "bind", page: result.identity,
            all_visited_courses: request.allVisitedCourses === true});
        if (binding.status !== "bound") return binding;
        const student = result.identity.student;
        await chrome.storage.local.set({captureConfig: {
            enabled: true, origin: config.origin, student,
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
