// The pure parts of the bridge: finding the usage query in the Gemini web
// app's bundles, and reading its answer. No browser APIs here, so Node can
// test it (gemini.test.mjs).
//
// The usage page at gemini.google.com/usage runs a persisted Relay query,
// UsagePageQuery. Its id changes with every deploy of the web app, so the
// bridge finds the current one. The usage page bundle
// (UsagePageSurface-<hash>.js) holds the query's params:
// {id:`2/...`, name:`UsagePageQuery`}. The bridge finds that bundle in one of
// two ways:
//
// - Since 2026-12-11: the page HTML loads the entry script
//   islands-<hash>.js. It loads the usage route, usage-<hash>.js, which loads
//   the usage page bundle and the shared chunk with the query's params.
// - Before: the import map in the page HTML named the usage page bundle
//   (UsagePageSurface-<hash>.js, and UsagePageLoading-<hash>.js before that).
//
// The query answers with getUsageInfo.pools: one pool per window, with
// poolType (GXU_FIVE_HOURLY, GXU_WEEKLY, OVERAGE_CREDITS), percentageUsed (a
// fraction, 0-1) and gxu.windowRefreshesAt (RFC 3339). getUsageInfo is under
// viewer.if_can_see_usage_limits.rpcs since 2026-12-11, and was under
// viewer.rpcs before.

export const ORIGIN = "https://gemini.google.com";
export const ASSET_BASE = "https://www.gstatic.com/bg3/boq-bard-web/islands/assets/";
export const QUERY_PATH = "/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery";

// The variables that the usage page sends with the query (from the "usage"
// route's preload in usage-<hash>.js). g1Request and workspaceRequest are
// non-null in the query.
export const QUERY_VARIABLES = {
  includeUsageLimits: true,
  g1Request: {
    entrypoints: [
      "GEMINI_USAGE_SETTINGS_UPGRADE_BANNER",
      "GEMINI_USAGE_SETTINGS_AI_CREDITS_UPSELL_CARD",
      "GEMINI_USAGE_SETTINGS_UPGRADE_AND_CREDITS_BANNER",
    ],
  },
  workspaceRequest: {
    recommendationsForSurfaceRequests: [
      {
        recommendationSurface: { rpOnramp: "GEMINI_CHAT_USAGE_LIMITS_UPSELL", version: "1" },
        maxRecommendationCount: 1,
      },
    ],
  },
};

/**
 * Returns candidate usage-page bundle file names from the page HTML's import
 * map, preferring UsagePageSurface / UsagePageLoading first and leaving
 * error-only bundles last so deploys that rename the bundle keep working.
 */
export function findUsageBundles(html) {
  const seen = new Set();
  for (const m of html.matchAll(/@messages\/assets\/(UsagePage[A-Za-z0-9_]*-[\w-]+\.js)/g)) {
    seen.add(m[1]);
  }
  return [...seen].sort((a, b) => usagePageRank(a) - usagePageRank(b));
}

/** Ranks a usage page bundle name: the page itself first, the error page last. */
function usagePageRank(name) {
  if (name.startsWith("UsagePageSurface-")) return 0;
  if (name.startsWith("UsagePageLoading-")) return 1;
  if (name.startsWith("UsagePageError-")) return 3;
  return 2;
}

const ASSET_SCRIPT = new RegExp(
  `<script\\b[^>]*\\bsrc="${ASSET_BASE.replace(/[.*+?^${}()|[\]\\/]/g, "\\$&")}([\\w-]+\\.js)"`,
  "g",
);

/**
 * Returns the file names of the scripts that the page HTML loads from
 * ASSET_BASE, islands-<hash>.js first. Message bundles (in subfolders such as
 * en/) and preloaded modules are left out.
 */
export function findEntryScripts(html) {
  const seen = new Set();
  for (const m of html.matchAll(ASSET_SCRIPT)) {
    seen.add(m[1]);
  }
  const rank = (name) => (name.startsWith("islands-") ? 0 : 1);
  return [...seen].sort((a, b) => rank(a) - rank(b));
}

/** Returns the file names of the chunks ("./name.js") that a bundle imports. */
function findImports(js) {
  const seen = new Set();
  for (const m of js.matchAll(/["'`]\.\/([\w-]+\.js)["'`]/g)) {
    seen.add(m[1]);
  }
  return [...seen];
}

/** Returns the usage route chunks (usage-<hash>.js) that an entry script loads. */
export function findUsageRoutes(js) {
  return findImports(js).filter((name) => /^usage-[\w-]+\.js$/.test(name));
}

/**
 * Returns the chunks that a usage route chunk imports and that can hold the
 * query's params, best first: the usage page bundle, then the shared chunks.
 * The runtime, vendor and app-core chunks are big and do not hold it.
 */
export function findQueryChunks(js) {
  const rank = (name) => {
    if (name.startsWith("UsagePage")) {
      return usagePageRank(name) === 3 ? 4 : usagePageRank(name);
    }
    return name.startsWith("shared-") ? 3 : -1;
  };
  return findImports(js)
    .filter((name) => rank(name) >= 0)
    .sort((a, b) => rank(a) - rank(b));
}

/** Returns the preferred usage-page bundle file name in the page HTML, or "". */
export function findLoadingBundle(html) {
  return findUsageBundles(html)[0] ?? "";
}

/** Returns the persisted id of UsagePageQuery in a bundle, or "". */
export function findQueryId(js) {
  const m = /id:(["'`])([^"'`]+)\1,metadata:\{[^}]*\},name:(["'`])UsagePageQuery\3/.exec(js);
  return m ? m[2] : "";
}

/** Builds the GET URL of the query, as the web app does for a query. */
export function queryUrl(queryId) {
  const params = new URLSearchParams({
    query_signature: queryId,
    variables: JSON.stringify(QUERY_VARIABLES),
  });
  return `${ORIGIN}${QUERY_PATH}?${params}`;
}

/**
 * Reads the query's answer: a ")]}'" guard, then a JSON array of payloads
 * (the first one has the data; later ones carry @defer parts). Returns
 * {tier, pools} with only the fields the app needs, or throws.
 */
export function parseUsageResponse(text) {
  const start = text.indexOf("[");
  if (start < 0) {
    throw new Error("the answer is not a GraphQL payload list");
  }
  let payloads;
  try {
    payloads = JSON.parse(text.slice(start));
  } catch (e) {
    throw new Error(`the answer is not JSON: ${e.message}`);
  }
  if (!Array.isArray(payloads)) {
    payloads = [payloads];
  }
  for (const p of payloads) {
    const info = findUsageInfo(p?.data);
    if (info) {
      return {
        tier: typeof info.subscriptionTier === "string" ? info.subscriptionTier : "",
        pools: info.pools
          .filter((pool) => typeof pool?.poolType === "string")
          .map((pool) => ({
            poolType: pool.poolType,
            percentageUsed: typeof pool.percentageUsed === "number" ? pool.percentageUsed : null,
            windowRefreshesAt: pool.gxu?.windowRefreshesAt ?? null,
          })),
      };
    }
  }
  const err = payloads.find((p) => Array.isArray(p?.errors))?.errors?.[0]?.message;
  throw new Error(err ? `Gemini said: ${err}` : "the answer has no usage info");
}

/**
 * Returns the getUsageInfo object with a pools list in the answer's data, or
 * null. The query puts getUsageInfo under aliased conditions, which change
 * between deploys, so this looks at every path. It prefers a non-empty pools
 * list.
 */
function findUsageInfo(data) {
  const found = [];
  const walk = (node, depth) => {
    if (!node || typeof node !== "object" || depth > 10) {
      return;
    }
    const info = node.getUsageInfo;
    if (info && Array.isArray(info.pools)) {
      found.push(info);
    }
    for (const value of Object.values(node)) {
      walk(value, depth + 1);
    }
  };
  walk(data, 0);
  return found.find((info) => info.pools.length > 0) ?? found[0] ?? null;
}
