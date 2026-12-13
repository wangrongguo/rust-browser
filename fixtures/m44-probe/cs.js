// M4.4 兼容矩阵探针：content script 侧（注入在 127.0.0.1:8765 页面）。
// 1) 回应 worker/probe 页的 rbPing（w.tabs.sendMessage 探针）；
// 2) 回应 m44cs 请求：探测 content script 能看到的 chrome.* 子集（cs.* 系列）
//    并把结果交给 probe 页合并上报；
// 3) 兜底：probe 页一直没来要结果时（8s），把 cs.* 结果自己写进 title。

const cs = {};

// cs 侧探测：MV3 content script 只有受限的 chrome.* 子集。
try {
  cs["cs.runtime"] = chrome.runtime && chrome.runtime.id ? chrome.runtime.id : "missing";
} catch {
  cs["cs.runtime"] = "missing";
}
try {
  chrome.storage.local.get("rb-nonexistent", () => {
    cs["cs.storage"] = chrome.runtime.lastError ? "missing" : "ok";
    maybeSelfReport();
  });
} catch {
  cs["cs.storage"] = "missing";
  maybeSelfReport();
}
cs["cs.i18n"] =
  typeof chrome.i18n === "object" && typeof chrome.i18n.getUILanguage === "function"
    ? chrome.i18n.getUILanguage()
    : "missing";
cs["cs.tabs"] = typeof chrome.tabs !== "undefined" ? "ok" : "missing";
cs["cs.scripting"] = typeof chrome.scripting !== "undefined" ? "ok" : "missing";

let reported = false;

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (msg && msg.rbPing === 1) {
    sendResponse({ rbPong: 1 });
    return;
  }
  if (msg && msg.m44cs === 1) {
    reported = true; // probe 页会合并上报，不再自报
    sendResponse({ cs });
  }
});

function maybeSelfReport() {
  if (reported) return;
  // 主动把 cs.* 推给扩展上下文（probe 页在监听 runtime 消息）。
  // 推送可能发生在 probe 页加载之前（两个标签并行启动）——没有 ack
  // 就重试，直到 probe 页就绪收下为止。
  let tries = 0;
  const push = () => {
    if (reported || tries >= 15) return;
    tries += 1;
    try {
      chrome.runtime.sendMessage({ m44cs: 1, cs }, (ack) => {
        if (!chrome.runtime.lastError && ack && ack.ok) {
          reported = true;
          return;
        }
        setTimeout(push, 1000);
      });
    } catch {
      setTimeout(push, 1000);
    }
  };
  push();
  // 兜底：probe 页根本没跑（重试 15 次都没 ack），自己写 title
  // （record_probe 只收第一条，此时只能报 cs 结果）。
  setTimeout(() => {
    if (reported) return;
    reported = true;
    document.title =
      "RBEXT:" + Object.entries(cs).map(([k, v]) => `${k}=${v}`).join(";");
  }, 25000);
}
