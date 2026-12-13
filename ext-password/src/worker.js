// M0 验证用 service worker（V2：扩展 API 覆盖率）。
//
// 目的不是实现功能，而是**逐项探明 CEF 的 Chrome 运行时里哪些 chrome.* API 真的可用**。
// 返回值一律是字符串：`ok` / `missing` / `error: ...` / 具体值。
//
// 注意：这是扩展的 service worker，属于 isolated world，页面脚本无法访问这里的变量。

/** 探测表：name -> 无副作用的探测函数。 */
const PROBES = {
  "w.runtime.id": () => {
    const id = chrome.runtime && chrome.runtime.id;
    return id ? id : "missing";
  },
  "w.runtime.getManifest": () => {
    const m = chrome.runtime && chrome.runtime.getManifest;
    return m ? "mv" + m().manifest_version : "missing";
  },
  "w.runtime.onMessage": () => (chrome.runtime && chrome.runtime.onMessage ? "ok" : "missing"),
  "w.runtime.connect": () =>
    chrome.runtime && typeof chrome.runtime.connect === "function" ? "ok" : "missing",
  "w.runtime.sendNativeMessage": () =>
    chrome.runtime && typeof chrome.runtime.sendNativeMessage === "function" ? "ok" : "missing",
  "w.tabs.query": () =>
    chrome.tabs && typeof chrome.tabs.query === "function" ? "ok" : "missing",
  "w.tabs.create": () =>
    chrome.tabs && typeof chrome.tabs.create === "function" ? "ok" : "missing",
  "w.tabs.sendMessage": () =>
    chrome.tabs && typeof chrome.tabs.sendMessage === "function" ? "ok" : "missing",
  "w.scripting.executeScript": () =>
    chrome.scripting && typeof chrome.scripting.executeScript === "function" ? "ok" : "missing",
  "w.storage.local": () =>
    chrome.storage && chrome.storage.local ? "ok" : "missing",
  "w.storage.session": () =>
    chrome.storage && chrome.storage.session ? "ok" : "missing",
  "w.declarativeNetRequest": () =>
    chrome.declarativeNetRequest &&
    typeof chrome.declarativeNetRequest.getDynamicRules === "function"
      ? "ok"
      : "missing",
  "w.alarms": () => (chrome.alarms && typeof chrome.alarms.create === "function" ? "ok" : "missing"),
  "w.webNavigation": () => (chrome.webNavigation ? "ok" : "missing"),
  "w.cookies": () => (chrome.cookies ? "ok" : "missing"),
  "w.identity": () => (chrome.identity ? "ok" : "missing"),
  "w.sidePanel": () => (chrome.sidePanel ? "ok" : "missing"),
  "w.offscreen": () => (chrome.offscreen ? "ok" : "missing"),
  "w.contextMenus": () => (chrome.contextMenus ? "ok" : "missing"),
};

/** 带实际调用的探测：证明"链路通"，而不只是"函数存在"。 */
async function runtimeProbes(out) {
  try {
    const tabs = await chrome.tabs.query({});
    out["w.tabs.query.count"] = String(tabs.length);
  } catch (e) {
    out["w.tabs.query.count"] = "error: " + e.message;
  }
  try {
    await chrome.storage.local.set({ probe_at: Date.now() });
    const got = await chrome.storage.local.get("probe_at");
    out["w.storage.roundtrip"] = got.probe_at != null ? "ok" : "missing";
  } catch (e) {
    out["w.storage.roundtrip"] = "error: " + e.message;
  }
  try {
    const rules = await chrome.declarativeNetRequest.getDynamicRules();
    out["w.dnr.getDynamicRules"] = Array.isArray(rules) ? "ok" : "missing";
  } catch (e) {
    out["w.dnr.getDynamicRules"] = "error: " + e.message;
  }
  try {
    const got = await chrome.cookies.getAll({ url: "http://127.0.0.1/" });
    out["w.cookies.getAll"] = Array.isArray(got) ? "ok" : "missing";
  } catch (e) {
    out["w.cookies.getAll"] = "error: " + e.message;
  }
}

async function runProbes() {
  const out = {};
  for (const [name, fn] of Object.entries(PROBES)) {
    try {
      out[name] = String(fn());
    } catch (e) {
      out[name] = "error: " + e.message;
    }
  }
  await runtimeProbes(out);
  return out;
}

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (msg && msg.type === "probe") {
    runProbes().then((api) => sendResponse({ ok: true, api }));
    return true; // 异步响应
  }
  return false;
});

chrome.runtime.onInstalled.addListener(() => {
  runProbes().then((api) => console.log("[ext] API 覆盖：", api));
});
