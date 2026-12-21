import {readAssignment, readGrades} from "./reader.js";

const HOST = "com.canvasmcp.browser_capture";
const QUIET_MS = 60_000;
const running = new Set();
const captureWindows = new Set();
const capturingAssignments = new Set();
let pendingWrites = Promise.resolve();
let nativePort = null;
let nextNativeId = 1;
const nativeWaiters = new Map();

const siteAccess = origin => ({origins: ["https://" + new URL(origin).hostname + "/*"]});

function connectNative() {
    if (nativePort) return nativePort;
    nativePort = chrome.runtime.connectNative(HOST);
    nativePort.onMessage.addListener(message => {
        if (message?.push === "capture_assignment") {
            void captureAssignment(message.course_id, message.assignment_id, message.request_id).catch(() => {});
            return;
        }
        const waiter = nativeWaiters.get(message?.id);
        if (!waiter) return;
        nativeWaiters.delete(message.id);
        waiter.resolve(message);
    });
    nativePort.onDisconnect.addListener(() => {
        void chrome.runtime.lastError;
        nativePort = null;
        for (const waiter of nativeWaiters.values()) waiter.reject(new Error("native_disconnected"));
        nativeWaiters.clear();
    });
    return nativePort;
}

function native(message) {
    const work = pendingWrites.then(() => new Promise((resolve, reject) => {
        const port = connectNative();
        const id = nextNativeId++;
        nativeWaiters.set(id, {resolve, reject});
        port.postMessage({id, ...message});
    }));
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

async function readAssignmentPage(tabId, origin, course, assignment) {
    for (let attempt = 0; attempt < 9; attempt++) {
        const [entry] = await chrome.scripting.executeScript({
            target: {tabId}, world: "MAIN", func: readAssignment, args: [origin, course, assignment],
        });
        const result = entry?.result;
        if (result?.status !== "loading") return result || {status: "unrecognized_assignment_layout"};
        await new Promise(resolve => setTimeout(resolve, 300));
    }
    return {status: "unrecognized_assignment_layout"};
}

async function withCanvasPage(origin, path, expectedPath, incognito, action) {
    const opener = await chrome.windows.getLastFocused().catch(() => null);
    let capture;
    try {
        capture = await chrome.windows.create({
            url: "about:blank", type: "popup", focused: false, state: "minimized", incognito: !!incognito,
        });
    } catch {
        capture = await chrome.windows.create({
            url: "about:blank", type: "popup", focused: false, incognito: !!incognito,
        });
    }
    const windowId = capture?.id;
    if (windowId == null) throw new Error("capture_window_unavailable");
    let childId = capture.tabs?.[0]?.id;
    if (childId == null) {
        const [tab] = await chrome.tabs.query({windowId, active: true});
        childId = tab?.id;
    }
    captureWindows.add(windowId);
    let focusedByUser = false;
    let watchUserFocus = false;
    const focused = id => { if (watchUserFocus && id === windowId) focusedByUser = true; };
    chrome.windows.onFocusChanged.addListener(focused);
    let timeout;
    let observe;
    let closed;
    try {
        if (childId == null) throw new Error("capture_window_unavailable");
        if (opener?.id != null && opener.id !== windowId) {
            try { await chrome.windows.update(opener.id, {focused: true}); } catch {}
        }
        try {
            const current = await chrome.windows.get(windowId);
            if (current.state !== "minimized") {
                await chrome.windows.update(windowId, {focused: false, state: "minimized"});
            }
        } catch {
            // Capture can continue if Chrome leaves the helper window restored.
        }
        watchUserFocus = true;
        const ready = new Promise((resolve, reject) => {
            observe = (tabId, change, changedTab) => {
                if (tabId === childId && change.status === "complete" && changedTab.url && changedTab.url !== "about:blank") {
                    const actual = changedTab.url && new URL(changedTab.url);
                    if (changedTab.windowId !== windowId || actual.origin !== origin ||
                        actual.pathname.replace(/\/$/, "") !== expectedPath || actual.search) {
                        reject(new Error("unexpected_capture_page"));
                    } else {
                        resolve();
                    }
                }
            };
            closed = tabId => {
                if (tabId === childId) reject(new Error("capture_tab_closed"));
            };
            chrome.tabs.onUpdated.addListener(observe);
            chrome.tabs.onRemoved.addListener(closed);
            timeout = setTimeout(() => reject(new Error("capture_timeout")), 12_000);
        });
        await Promise.all([ready, chrome.tabs.update(childId, {url: origin + path})]);
        return await action(childId);
    } finally {
        clearTimeout(timeout);
        if (observe) chrome.tabs.onUpdated.removeListener(observe);
        if (closed) chrome.tabs.onRemoved.removeListener(closed);
        try {
            const state = await chrome.windows.get(windowId, {populate: true});
            const tabs = state.tabs || [];
            if (!focusedByUser && tabs.length === 1 && tabs[0].id === childId) {
                await chrome.windows.remove(windowId);
            }
        } catch {
            // The user may have closed the temporary window.
        } finally {
            chrome.windows.onFocusChanged.removeListener(focused);
            captureWindows.delete(windowId);
            if (opener?.id != null && opener.id !== windowId) {
                try { await chrome.windows.update(opener.id, {focused: true}); } catch {}
            }
        }
    }
}

async function withGrades(tab, config, course, action) {
    const page = new URL(tab.url);
    const path = "/courses/" + course + "/grades";
    if (page.pathname.replace(/\/$/, "") === path && !page.search &&
        ["", "#assignments"].includes(page.hash)) return action(tab.id);
    return withCanvasPage(config.origin, path, path, tab.incognito, action);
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

async function collectFileDetails(origin, files) {
    const detailed = [];
    for (const file of files.slice(0, 12)) {
        const next = {...file};
        try {
            const response = await fetch(file.url, {credentials: "include", redirect: "follow"});
            const finalUrl = new URL(response.url);
            if (!response.ok || finalUrl.origin !== origin) {
                next.status = "unavailable";
            } else {
                const type = (response.headers.get("content-type") || "").split(";")[0].trim();
                next.content_type = type || null;
                if (/^(text\/|application\/(json|xml|xhtml\+xml))/.test(type)) {
                    next.text = (await response.text()).replace(/\u0000/g, " ").trim().slice(0, 8000) || null;
                    next.status = next.text ? "extracted" : "linked";
                } else {
                    next.status = "linked";
                }
            }
        } catch {
            next.status = "unavailable";
        }
        detailed.push(next);
    }
    return detailed;
}

async function captureAssignment(course, assignment, requestId) {
    const key = course + ":" + assignment;
    if (capturingAssignments.has(key)) return {status: "refresh_in_progress"};
    capturingAssignments.add(key);
    try {
        const {captureConfig: config} = await chrome.storage.local.get("captureConfig");
        if (!config?.enabled) return finishLookup(requestId, "paused");
        const host = await native({action: "config"});
        if (host.status !== "ready" || host.origin !== config.origin || host.student !== config.student) {
            return finishLookup(requestId, host.status || "profile_mismatch");
        }
        if (!allowsCourse(host, course)) return finishLookup(requestId, "out_of_scope");
        const path = "/courses/" + course + "/assignments/" + assignment;
        const saved = await withCanvasPage(config.origin, path, path, false, async tabId => {
            const result = await readAssignmentPage(tabId, config.origin, course, assignment);
            if (result.status !== "ready") return result;
            if (result.page.identity.student !== config.student) return {status: "student_mismatch"};
            result.page.files = await collectFileDetails(config.origin, result.page.files || []);
            return native({action: "save_assignment", page: result.page, request_id: requestId || null});
        });
        if (saved.status !== "saved") await finishLookup(requestId, saved.status || "refresh_failed");
        return saved;
    } catch {
        await finishLookup(requestId, "refresh_failed");
        return {status: "refresh_failed"};
    } finally {
        capturingAssignments.delete(key);
    }
}

async function finishLookup(requestId, status) {
    if (!requestId) return {status};
    try {
        await native({action: "finish_lookup", request_id: requestId, status});
    } catch {
        // The Claude request can time out after the browser capture ends.
    }
    return {status};
}

function easternDate() {
    return new Intl.DateTimeFormat("en-CA", {timeZone: "America/New_York", year: "numeric", month: "2-digit", day: "2-digit"}).format(new Date());
}

async function pullDueToday() {
    const today = easternDate();
    const stored = await chrome.storage.local.get(["dailyAssignmentPull", "captureConfig"]);
    if (!stored.captureConfig?.enabled || stored.dailyAssignmentPull === today) return;
    const due = await native({action: "due_today", time_zone: "America/New_York"});
    if (due.status !== "ready") return;
    for (const item of due.assignments || []) {
        await captureAssignment(item.course_id, item.assignment_id, null);
    }
    await chrome.storage.local.set({dailyAssignmentPull: today});
}

async function processPendingLookups() {
    const pending = await native({action: "pending_lookups"});
    for (const request of pending.requests || []) {
        await captureAssignment(request.course_id, request.assignment_id, request.id);
    }
}

async function refresh(tab, force = false) {
    const {captureConfig: config} = await chrome.storage.local.get("captureConfig");
    const course = courseFromUrl(config?.origin, tab?.url);
    if (!config?.enabled || !course) return {status: "not_selected_course"};
    if (running.has(course)) return {status: "refresh_in_progress"};
    running.add(course);
    try {
        connectNative();
        const key = "visit:" + course;
        const recent = (await chrome.storage.session.get(key))[key];
        if (!force && recent && Date.now() - recent < QUIET_MS) {
            try {
                await pullDueToday();
                await processPendingLookups();
            } catch {
                // A recent Grades snapshot is enough for this visit.
            }
            return {status: "recently_checked"};
        }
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
        try {
            await pullDueToday();
            await processPendingLookups();
        } catch {
            // Keep a successful Grades snapshot even if assignment lookup fails.
        }
        return remember(response, course);
    } catch (error) {
        const detail = String(error?.message || "");
        const status = [
            "capture_window_unavailable", "capture_timeout", "unexpected_capture_page",
            "capture_tab_closed", "native_disconnected",
        ].includes(detail) ? detail : "refresh_failed";
        return remember({status}, course);
    } finally {
        running.delete(course);
    }
}

chrome.runtime.onStartup.addListener(() => { connectNative(); });
chrome.runtime.onInstalled.addListener(() => { connectNative(); });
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
        const saved = remember(await native({action: "save", page: capture.page}), course);
        try { await pullDueToday(); } catch {}
        return saved;
    });
}

chrome.runtime.onMessage.addListener((request, sender, reply) => {
    if (sender.id !== chrome.runtime.id || sender.url !== chrome.runtime.getURL("popup.html")) return false;
    act(request).then(reply, () => reply({status: "bridge_or_page_unavailable"}));
    return true;
});

void chrome.storage.local.get("captureConfig").then(({captureConfig}) => {
    if (captureConfig?.enabled) connectNative();
}).catch(() => {});
