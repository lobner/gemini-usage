// Run with: node --test extension/gemini.test.mjs
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  findEntryScripts,
  findLoadingBundle,
  findQueryChunks,
  findQueryId,
  findUsageBundles,
  findUsageRoutes,
  parseUsageResponse,
  queryUrl,
} from "./gemini.js";

test("finds the usage bundle in the import map", () => {
  // Trimmed from the live page on 2026-11-07 (UsagePageLoading).
  const oldHtml =
    '"@messages/assets/UsagePageError-CxxDQv1x.js":"https://www.gstatic.com/bg3/boq-bard-web/islands/assets/en/UsagePageError-messages-CkuiEkmg.js","@messages/assets/UsagePageLoading-M1vUY-Sc.js":"https://www.gstatic.com/bg3/boq-bard-web/islands/assets/en/UsagePageLoading-messages-x.js"';
  assert.equal(findLoadingBundle(oldHtml), "UsagePageLoading-M1vUY-Sc.js");
  assert.deepEqual(findUsageBundles(oldHtml), [
    "UsagePageLoading-M1vUY-Sc.js",
    "UsagePageError-CxxDQv1x.js",
  ]);

  // Trimmed from the live page on 2026-12-01 (renamed to UsagePageSurface).
  const newHtml =
    '"@messages/assets/UsagePageSurface-yKxo93ZD.js":"https://www.gstatic.com/bg3/boq-bard-web/islands/assets/en/UsagePageSurface-messages-BKAwFzEI.js"';
  assert.equal(findLoadingBundle(newHtml), "UsagePageSurface-yKxo93ZD.js");
  assert.deepEqual(findUsageBundles(newHtml), ["UsagePageSurface-yKxo93ZD.js"]);

  // Future rename: still discovered ahead of UsagePageError.
  const futureHtml =
    '"@messages/assets/UsagePageError-aaa.js":"x","@messages/assets/UsagePageRoot-bbb.js":"y"';
  assert.deepEqual(findUsageBundles(futureHtml), ["UsagePageRoot-bbb.js", "UsagePageError-aaa.js"]);

  assert.equal(findLoadingBundle("<html></html>"), "");
  assert.deepEqual(findUsageBundles("<html></html>"), []);

  // Since 2026-12-11 the import map names only message buckets.
  const bucketHtml =
    '"@messages/buckets/islands/usage.js":"https://www.gstatic.com/bg3/boq-bard-web/islands/assets/en/i18n-usage-messages-CuN7Kc4f.js"';
  assert.deepEqual(findUsageBundles(bucketHtml), []);
});

test("finds the entry script in the page HTML", () => {
  // Trimmed from the live page on 2026-12-11.
  const html =
    '<link rel="stylesheet" href="https://www.gstatic.com/bg3/boq-bard-web/islands/assets/islands-ZPYtlShz.css" nonce="n">' +
    '<link rel="modulepreload" href="https://www.gstatic.com/bg3/boq-bard-web/islands/assets/boot-shared-Dn2YaDx3.js" nonce="n">' +
    '"@messages/buckets/islands/usage.js":"https://www.gstatic.com/bg3/boq-bard-web/islands/assets/en/i18n-usage-messages-CuN7Kc4f.js"' +
    '<script type="module" async src="https://www.gstatic.com/bg3/boq-bard-web/islands/assets/other-AAA.js"></script>' +
    '<script type="module" async src="https://www.gstatic.com/bg3/boq-bard-web/islands/assets/islands-BeBHx7rV.js" nonce="n"></script>';
  assert.deepEqual(findEntryScripts(html), ["islands-BeBHx7rV.js", "other-AAA.js"]);
  assert.deepEqual(findEntryScripts("<html></html>"), []);
});

test("finds the usage route in the entry script", () => {
  // Trimmed from islands-BeBHx7rV.js.
  const js =
    'var v=Object.assign({"./__generated__/unavailable.ts":()=>import(`./unavailable-CIRg6z7B.js`),"./__generated__/usage.ts":()=>import(`./usage-vg9Au4rM.js`),"./__generated__/yourDay.ts":()=>import(`./yourDay-CyyB57vr.js`).then(e=>e.t)})';
  assert.deepEqual(findUsageRoutes(js), ["usage-vg9Au4rM.js"]);
  assert.deepEqual(findUsageRoutes("import(`./chat-6y5F5TZO.js`)"), []);
});

test("finds the chunks that can hold the query in the usage route", () => {
  // Trimmed from usage-vg9Au4rM.js.
  const js =
    'import{r as e}from"./rolldown-runtime-hePW80VL.js";import{Bn as t}from"./vendor-core-Bd1Z06U2.js";import{Vt as a}from"./app-core-Bd-BRhZv.js";import{i as d}from"./shared-5f436b3f-C5TdAyrn.js";import{o as f}from"./shared-d79dc02b-IEEZ5z8Z.js";b=u({root:l(()=>import(`./UsagePageSurface-BOUnSKcf.js`)),getPreloadProps:m(()=>({queries:{usage:{parameters:d}}}))})';
  // The usage page bundle first, then the shared chunks. The runtime and the
  // big vendor and app chunks cannot hold it.
  assert.deepEqual(findQueryChunks(js), [
    "UsagePageSurface-BOUnSKcf.js",
    "shared-5f436b3f-C5TdAyrn.js",
    "shared-d79dc02b-IEEZ5z8Z.js",
  ]);
});

test("finds the persisted query id", () => {
  // Trimmed from UsagePageLoading-M1vUY-Sc.js.
  const js =
    "var y={kind:`PreloadableConcreteRequest`,params:{id:`2/XQ1vHn3HQ1hytWNw5je1Yd8LjWBMmGmoyAexmi1hYYk=`,metadata:{},name:`UsagePageQuery`,operationKind:`query`,text:null}}";
  assert.equal(findQueryId(js), "2/XQ1vHn3HQ1hytWNw5je1Yd8LjWBMmGmoyAexmi1hYYk=");
  assert.equal(
    findQueryId('params:{id:"2/double-quoted=",metadata:{},name:"UsagePageQuery"}'),
    "2/double-quoted=",
  );
  assert.equal(
    findQueryId("params:{id:'2/single-quoted=',metadata:{},name:'UsagePageQuery'}"),
    "2/single-quoted=",
  );
  assert.equal(findQueryId("id:`x`,metadata:{},name:`OtherQuery`"), "");

  // Trimmed from UsagePageSurface-BOUnSKcf.js on 2026-12-11.
  const surface =
    "params:{cacheID:`a650c4fe81b00f9e73c7a8403f543194`,id:`2/5lDNmBrHIZkSoin7wYb4bP/STTnKMgWgTsrorauoKeg=`,metadata:{},name:`UsagePageQuery`,operationKind:`query`,text:null}";
  assert.equal(findQueryId(surface), "2/5lDNmBrHIZkSoin7wYb4bP/STTnKMgWgTsrorauoKeg=");
});

test("builds the query URL", () => {
  const u = new URL(queryUrl("2/abc+def="));
  assert.equal(u.origin, "https://gemini.google.com");
  assert.equal(u.pathname, "/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery");
  assert.equal(u.searchParams.get("query_signature"), "2/abc+def=");
  // Both variables are non-null in UsagePageQuery; Google refuses the query
  // without workspaceRequest.
  const vars = JSON.parse(u.searchParams.get("variables"));
  // The usage route sends includeUsageLimits since 2026-12-11.
  assert.equal(vars.includeUsageLimits, true);
  assert.equal(vars.g1Request.entrypoints.length, 3);
  assert.equal(
    vars.workspaceRequest.recommendationsForSurfaceRequests[0].recommendationSurface.rpOnramp,
    "GEMINI_CHAT_USAGE_LIMITS_UPSELL",
  );
});

test("reads the pools from the answer", () => {
  const text = `)]}'
[{"data":{"viewer":{"rpcs":{"getUsageInfo":{"subscriptionTier":"TIER1","pools":[
  {"poolType":"GXU_FIVE_HOURLY","percentageUsed":0.42,"gxu":{"windowRefreshesAt":"2026-11-07T21:45:00Z"}},
  {"poolType":"GXU_WEEKLY","percentageUsed":0.1,"gxu":{"windowRefreshesAt":"2026-11-10T04:45:00Z"}},
  {"poolType":"OVERAGE_CREDITS","remainingCredits":"0"}
]}}}},"extensions":{"is_final":false}},
{"incremental":[],"extensions":{"is_final":true}}]`;
  assert.deepEqual(parseUsageResponse(text), {
    tier: "TIER1",
    pools: [
      { poolType: "GXU_FIVE_HOURLY", percentageUsed: 0.42, windowRefreshesAt: "2026-11-07T21:45:00Z" },
      { poolType: "GXU_WEEKLY", percentageUsed: 0.1, windowRefreshesAt: "2026-11-10T04:45:00Z" },
      { poolType: "OVERAGE_CREDITS", percentageUsed: null, windowRefreshesAt: null },
    ],
  });
});

test("reads the pools under an aliased condition", () => {
  // The shape of UsagePageQuery since 2026-12-11: the pools are under
  // viewer.if_can_see_usage_limits, and another getUsageInfo without pools
  // comes first.
  const text = `)]}'
[{"data":{"viewer":{
  "status":{"rejectionReason":null},
  "if_can_see_g1_interventions":{"rpcs":{"getUsageInfo":{"useOverageAiCredits":false}}},
  "if_can_see_usage_limits":{"rpcs":{"getUsageInfo":{"subscriptionTier":"TIER1","pools":[
    {"poolType":"GXU_FIVE_HOURLY","percentageUsed":0,"remainingCredits":null,"gxu":{"windowRefreshesAt":"2026-12-11T10:45:00Z"}},
    {"poolType":"GXU_WEEKLY","percentageUsed":0.03,"remainingCredits":null,"gxu":{"windowRefreshesAt":"2026-12-15T04:45:00Z"}}
  ]}}}
}},"extensions":{"is_final":true}}]`;
  assert.deepEqual(parseUsageResponse(text), {
    tier: "TIER1",
    pools: [
      { poolType: "GXU_FIVE_HOURLY", percentageUsed: 0, windowRefreshesAt: "2026-12-11T10:45:00Z" },
      { poolType: "GXU_WEEKLY", percentageUsed: 0.03, windowRefreshesAt: "2026-12-15T04:45:00Z" },
    ],
  });
});

test("reports a GraphQL error or a page that is not an answer", () => {
  assert.throws(
    () => parseUsageResponse(`)]}'\n[{"errors":[{"message":"PERSISTED_QUERY_NOT_FOUND"}]}]`),
    /PERSISTED_QUERY_NOT_FOUND/,
  );
  assert.throws(() => parseUsageResponse("<!doctype html><title>Sign in</title>"), /not a GraphQL/);
  assert.throws(() => parseUsageResponse(`)]}'\n[{"data":{"viewer":null}}]`), /no usage info/);
});
