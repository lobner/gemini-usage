// Gemini Usage bridge: once a minute, reads the Gemini app's usage windows
// with the browser's own Google login, and hands the numbers to the Gemini
// Usage menu-bar app on 127.0.0.1.
//
// It sends only the windows (pool type, fraction used, reset time) and the
// plan tier. No cookie, token or page content leaves the browser.

import {
  ASSET_BASE,
  ORIGIN,
  findEntryScripts,
  findQueryChunks,
  findQueryId,
  findUsageBundles,
  findUsageRoutes,
  parseUsageResponse,
  queryUrl,
} from "./gemini.js";

// Keep in step with DEFAULT_PORT in the app's src/web.rs.
const APP_URL = "http://127.0.0.1:47614/gemini-web-usage";
const ALARM = "poll";
const POLL_MINUTES = 1;
// Look for a new query id at least this often, even when the old one works.
const DISCOVER_MS = 6 * 60 * 60 * 1000;
const FETCH_TIMEOUT_MS = 15 * 1000;
const DELIVER_TIMEOUT_MS = 5 * 1000;
const ORIGIN_HOST = new URL(ORIGIN).host;

chrome.runtime.onInstalled.addListener(start);
chrome.runtime.onStartup.addListener(start);
chrome.alarms.onAlarm.addListener((a) => {
  if (a.name === ALARM) {
    poll();
  }
});
chrome.runtime.onMessage.addListener((msg, _sender, reply) => {
  if (msg === "poll") {
    (async () => {
      try {
        await poll();
      } finally {
        reply(true);
      }
    })();
    return true; // reply later
  }
  return false;
});

function start() {
  chrome.alarms.create(ALARM, { periodInMinutes: POLL_MINUTES, delayInMinutes: POLL_MINUTES });
  poll();
}

let running = null;

/** Runs one poll, or joins the one that is already running. */
function poll() {
  running ??= pollOnce().finally(() => {
    running = null;
  });
  return running;
}

async function pollOnce() {
  const at = new Date().toISOString();
  let report;
  try {
    const usage = await readUsage();
    report = { fetchedAt: at, tier: usage.tier, pools: usage.pools };
  } catch (e) {
    report = { fetchedAt: at, error: String(e?.message ?? e) };
  }
  const delivered = await deliver(report);
  await chrome.storage.local.set({ last: { ...report, delivered } });
}

/** Reads the usage windows, and finds a new query id once if the old one fails. */
async function readUsage() {
  let found = await queryId(false);
  try {
    return await runQuery(found.id);
  } catch (e) {
    if (e.signedOut) {
      throw e;
    }
    const fresh = await queryId(true);
    if (fresh.id === found.id) {
      throw e;
    }
    found = fresh;
    return await runQuery(found.id);
  }
}

function signedOutError(status) {
  const e = new Error(`not signed in to gemini.google.com (HTTP ${status})`);
  e.signedOut = true;
  return e;
}

function isSignedOut(resp) {
  return (
    resp.status === 401 ||
    resp.status === 403 ||
    (resp.url && new URL(resp.url).host !== ORIGIN_HOST)
  );
}

async function runQuery(id) {
  const resp = await fetch(queryUrl(id), {
    credentials: "include",
    headers: { Accept: "application/json" },
    signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
  });
  // Signed out, Google answers 401/403 or sends the request to its sign-in
  // page.
  if (isSignedOut(resp)) {
    throw signedOutError(resp.status);
  }
  if (!resp.ok) {
    throw new Error(`usage query HTTP ${resp.status}`);
  }
  return parseUsageResponse(await resp.text());
}

/**
 * Returns {id, bundle}: the cached query id, or a newly found one. bundle is
 * the file that the page HTML names and that led to the id. While the HTML
 * names the same file, the id is still good.
 */
async function queryId(force) {
  const { query } = await chrome.storage.local.get("query");
  if (!force && query?.id && Date.now() - query.foundAt < DISCOVER_MS) {
    return query;
  }
  const html = await fetchOriginText(`${ORIGIN}/app`);
  const bundles = findUsageBundles(html);
  const entries = findEntryScripts(html);
  const named = [...bundles, ...entries];
  if (named.length === 0) {
    throw new Error("cannot find the usage page bundle on gemini.google.com");
  }
  if (!force && query?.bundle && named.includes(query.bundle) && query.id) {
    const same = { ...query, foundAt: Date.now() };
    await chrome.storage.local.set({ query: same });
    return same;
  }
  const found = (await fromImportMap(bundles)) ?? (await fromEntryScripts(entries));
  if (!found) {
    throw new Error(`cannot find UsagePageQuery from ${named.join(", ")}`);
  }
  const stored = { ...found, foundAt: Date.now() };
  await chrome.storage.local.set({ query: stored });
  return stored;
}

/** The layout before 2026-12-11: the import map names the usage page bundle. */
async function fromImportMap(bundles) {
  for (const bundle of bundles) {
    const id = findQueryId(await fetchAssetText(ASSET_BASE + bundle));
    if (id) {
      return { id, bundle };
    }
  }
  return null;
}

/**
 * The layout since 2026-12-11: the page loads islands-<hash>.js. That loads
 * the usage route (usage-<hash>.js), which loads the usage page bundle and the
 * shared chunk with the query's params.
 */
async function fromEntryScripts(entries) {
  for (const entry of entries) {
    for (const route of findUsageRoutes(await fetchAssetText(ASSET_BASE + entry))) {
      const routeJs = await fetchAssetText(ASSET_BASE + route);
      const inRoute = findQueryId(routeJs);
      if (inRoute) {
        return { id: inRoute, bundle: entry };
      }
      for (const chunk of findQueryChunks(routeJs)) {
        const id = findQueryId(await fetchAssetText(ASSET_BASE + chunk));
        if (id) {
          return { id, bundle: entry };
        }
      }
    }
  }
  return null;
}

async function fetchOriginText(url) {
  const resp = await fetch(url, {
    credentials: "include",
    signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
  });
  if (isSignedOut(resp)) {
    throw signedOutError(resp.status);
  }
  if (!resp.ok) {
    throw new Error(`${url} HTTP ${resp.status}`);
  }
  return resp.text();
}

async function fetchAssetText(url) {
  const resp = await fetch(url, {
    credentials: "omit",
    signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
  });
  if (!resp.ok) {
    throw new Error(`${url} HTTP ${resp.status}`);
  }
  return resp.text();
}

/** Posts the report to the app. Returns false when the app is not running. */
async function deliver(report) {
  try {
    const resp = await fetch(APP_URL, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(report),
      signal: AbortSignal.timeout(DELIVER_TIMEOUT_MS),
    });
    return resp.ok;
  } catch {
    return false;
  }
}
