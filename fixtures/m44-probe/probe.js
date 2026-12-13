// M4.4 兼容矩阵探针：扩展页面侧（probe.html，chrome-extension:// 上下文）。
// chrome.* 全量可用（CEF 158 --load-extension 不跑 MV3 service worker，
// 扩展页面就是探测 Top-20 API 的唯一可靠通道）。
//
// 流程：w.* 全部探测 → 向 content script（127.0.0.1 页面）要 cs.* 结果
// → 合并写 document.title（RBEXT: 通道）。

const R = {};

// cs 页会主动 runtime.sendMessage 推 cs.* 结果；监听必须在 w.* 探测
// 开始前就注册（探测要好几秒，晚注册会错过推送）。结果暂存。
let csRows = null;
let csResolve = null;
const csPromise = new Promise((resolve) => {
  csResolve = resolve;
});
chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (msg && msg.m44cs && !csRows) {
    csRows = msg.cs || null;
    if (csResolve) csResolve(csRows);
    sendResponse({ ok: 1 }); // ack：让 cs 页停止重试
  }
});

async function probe(k, fn) {
  try {
    R[k] = await fn();
  } catch (e) {
    R[k] = "err:" + String((e && e.message) || e).slice(0, 30);
  }
}

const exists = (ns, name) =>
  typeof chrome[ns] === "object" && typeof chrome[ns][name] === "function" ? "ok" : "missing";

async function run() {
  // 实测边界（CEF 158 --load-extension）：
  // - 扩展页面（本页）跑得了绝大多数 chrome.* API；
  // - MV3 service worker 完全不启动；
  // - tabs.query/create 在扩展页返回空（CEF 未接线 tabs management）。
  // 所以依赖"目标 tabId"的探针（scripting/webNavigation/tabs.sendMessage）
  // 先尝试用 query({}) 定位，定位不到如实记 n/a:no-tabs。
  const PAGE = "http://127.0.0.1:8765/fixtures/tab-a.html";
  let targetId = null;
  try {
    const ts = await chrome.tabs.query({});
    const hit = (ts || []).find((t) => (t.url || "").startsWith(PAGE));
    if (hit && hit.id != null) targetId = hit.id;
  } catch {}

  // --- 有真实回读的实测 ----------------------------------------------------
  await probe("w.storage.local", async () => {
    await chrome.storage.local.set({ rb: "1" });
    const g = await chrome.storage.local.get("rb");
    await chrome.storage.local.remove("rb");
    return g.rb === "1" ? "ok" : "err:roundtrip";
  });

  await probe("w.storage.session", async () => {
    await chrome.storage.session.set({ rb: "1" });
    const g = await chrome.storage.session.get("rb");
    await chrome.storage.session.remove("rb");
    return g.rb === "1" ? "ok" : "err:roundtrip";
  });

  await probe("w.unlimitedStorage", async () => {
    const big = "x".repeat(6 * 1024 * 1024);
    await chrome.storage.local.set({ big });
    await chrome.storage.local.remove("big");
    return "ok";
  });

  await probe("w.i18n", async () => chrome.i18n.getUILanguage());

  await probe("w.tabs.query", async () => {
    const ts = await chrome.tabs.query({});
    return ts.length >= 1 ? "ok" : "err:empty";
  });

  await probe("w.tabs.create", async () => {
    const t = await chrome.tabs.create({ url: "about:blank", active: false });
    if (t && t.id != null) {
      await chrome.tabs.remove(t.id);
      return "ok";
    }
    return "n/a:create-no-tab";
  });

  await probe("w.scripting.executeScript", async () => {
    const [r] = await chrome.scripting.executeScript({
      target: { tabId: (await chrome.tabs.query({ active: true, currentWindow: true }))[0].id },
      func: () => 42,
    });
    return r.result === 42 ? "ok" : "err:" + r.result;
  });

  await probe("w.alarms", async () => {
    await chrome.alarms.create("rb-probe", { when: Date.now() + 60000 });
    const a = await chrome.alarms.get("rb-probe");
    await chrome.alarms.clear("rb-probe");
    return a ? "ok" : "err:nosuch";
  });

  await probe("w.webNavigation", async () => {
    if (targetId == null) return "n/a:no-tabs";
    await chrome.webNavigation.getFrame({ frameId: 0, tabId: targetId });
    return "ok";
  });

  await probe("w.cookies", async () => {
    await chrome.cookies.set({ url: "http://127.0.0.1:8765/", name: "rb", value: "1" });
    const c = await chrome.cookies.get({ url: "http://127.0.0.1:8765/", name: "rb" });
    await chrome.cookies.remove({ url: "http://127.0.0.1:8765/", name: "rb" });
    return c && c.value === "1" ? "ok" : "err:roundtrip";
  });

  await probe("w.contextMenus", async () => {
    await chrome.contextMenus.create({ id: "rb-probe", title: "rb", contexts: ["action"] });
    await chrome.contextMenus.removeAll();
    return "ok";
  });

  await probe("w.declarativeNetRequest", async () => {
    await chrome.declarativeNetRequest.updateDynamicRules({
      addRules: [
        {
          id: 990001,
          priority: 1,
          action: { type: "allow" },
          condition: { urlFilter: "rb-probe-noop", resourceTypes: ["main_frame"] },
        },
      ],
      removeRuleIds: [],
    });
    const rules = await chrome.declarativeNetRequest.getDynamicRules();
    await chrome.declarativeNetRequest.updateDynamicRules({ removeRuleIds: [990001] });
    return rules.some((r) => r.id === 990001) ? "ok" : "err:norule";
  });

  await probe("w.notifications", async () => {
    const id = await chrome.notifications.create({
      type: "basic",
      iconUrl: chrome.runtime.getURL("icons/16.png"),
      title: "rb",
      message: "probe",
    });
    await chrome.notifications.clear(id);
    return "ok";
  });

  await probe("w.downloads", async () => {
    const id = await chrome.downloads.download({
      url: "data:text/plain;base64,cmItcHJvYmU=",
      filename: "rb-probe.txt",
    });
    await chrome.downloads.erase({ id });
    return id >= 0 ? "ok" : "err:" + id;
  });

  await probe("w.idle", async () => chrome.idle.queryState(15));

  await probe("w.management", async () => {
    const me = await chrome.management.getSelf();
    return me && me.id ? "ok" : "err:self";
  });

  await probe("w.offscreen", async () => {
    await chrome.offscreen.createDocument({
      url: "offscreen.html",
      reasons: ["MATCH_MEDIA"],
      justification: "probe",
    });
    await chrome.offscreen.closeDocument();
    return "ok";
  });

  await probe("w.fontSettings", async () => {
    const f = await chrome.fontSettings.getFont({ genericFamily: "standard" });
    return f ? "ok" : "err:none";
  });

  await probe("w.commands", async () => {
    const cs = await chrome.commands.getAll();
    return Array.isArray(cs) ? "ok" : "err:list";
  });

  await probe("w.action", async () => {
    await chrome.action.setTitle({ title: "rb" });
    const t = await chrome.action.getTitle({});
    return t === "rb" ? "ok" : "err:" + t;
  });

  await probe("w.webRequest", async () => {
    const cb = () => {};
    chrome.webRequest.onBeforeRequest.addListener(cb, { urls: ["<all_urls>"] });
    chrome.webRequest.onBeforeRequest.removeListener(cb);
    return "ok";
  });

  await probe("w.tabs.sendMessage", async () => {
    if (targetId == null) return "n/a:no-tabs";
    const pong = await chrome.tabs.sendMessage(targetId, { rbPing: 1 });
    return pong && pong.rbPong === 1 ? "ok" : "err:pong";
  });

  // --- 存在性探测（调用会依赖登录/设备/宿主等环境，存在即算可用） ----------
  R["w.identity"] = exists("identity", "getProfileUserInfo");
  R["w.sidePanel"] = exists("sidePanel", "setOptions");
  R["w.search"] = exists("search", "query");
  R["w.nativeMessaging"] = exists("runtime", "sendNativeMessage");
  R["w.userScripts"] = typeof chrome.userScripts !== "undefined" ? "ok" : "missing";
  R["w.tabGroups"] = typeof chrome.tabGroups !== "undefined" ? "ok" : "missing";
  R["w.debugger"] = typeof chrome.debugger !== "undefined" ? "ok" : "missing";
  R["w.printerProvider"] = typeof chrome.printerProvider !== "undefined" ? "ok" : "missing";
  R["w.proxy"] = typeof chrome.proxy !== "undefined" ? "ok" : "missing";
  R["w.webAuthenticationProxy"] =
    typeof chrome.webAuthenticationProxy !== "undefined" ? "ok" : "missing";
  R["w.gcm"] = typeof chrome.gcm !== "undefined" ? "ok" : "missing";
  R["w.favicon"] = typeof chrome.runtime.getURL === "function" ? "ok" : "missing";

  // --- 收 cs.* 结果 --------------------------------------------------------
  // 等监听器收到的推送（15s 超时；cs 页带 ack 重试，最多重试 15 次）。
  let csFinal = csRows || (await Promise.race([
    csPromise,
    new Promise((r) => setTimeout(() => r(null), 15000)),
  ]));

  const all = { ...R, ...(csFinal || {}) };
  if (!csFinal) all["cs.report"] = "missing";
  const payload = Object.entries(all)
    .map(([k, v]) => `${k}=${v}`)
    .join(";");
  document.title = "RBEXT:" + payload;
}

run();
