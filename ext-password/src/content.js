// M0 验证用 content script（isolated world，all_frames）。
//
// 它要回答三个问题（开发文档 P2 / V2 + V4）：
// 1. content script 是否真的注入到了 frame 里；
// 2. isolated world 是否真的隔离（页面能否看到我们的全局标记）；
// 3. worker 侧的 chrome.* API 覆盖面如何。
//
// 结果通过 `document.title = "RBEXT:v1;..."` 回传给主进程：
// CEF 侧用 DisplayHandler::on_title_change 接收。刻意不用 JSON，
// 主进程就不必引入 serde；也刻意不建 native messaging 通道（那是 M2 的事）。
//
// 发布时机是**单点、固定延迟**：主进程那边对同一标签只认第一份探针结果，
// 早发一份不完整的会让整次测量作废。
//
// 填充逻辑不在这一步实现：先证明"注入 + 通信"成立，再谈填充。

(function () {
  // 只挂在 isolated world 的闭包里，**不写进 DOM、不挂 window**，
  // 页面脚本无法通过遍历全局对象发现它。
  const MARK = "__rbProbeMarker";
  const PUBLISH_AT_MS = 1800;
  const entries = [];
  let workerState = "pending";

  const push = (k, v) => entries.push(k + "=" + String(v).replace(/[;=\n\r]/g, " "));

  // —— content script 侧能力 ——
  const has = (o) => (typeof o !== "undefined" && o !== null ? "ok" : "missing");
  push("cs.chrome.runtime", has(chrome.runtime));
  push("cs.chrome.storage", has(chrome.storage));
  push("cs.chrome.i18n", has(chrome.i18n));
  // content script 里预期拿不到 tabs / scripting（权限隔离），这里如实记录
  push("cs.chrome.tabs", has(chrome.tabs));
  push("cs.chrome.scripting", has(chrome.scripting));
  push("cs.passwordFields", document.querySelectorAll('input[type="password"]').length);
  push("cs.urlOrigin", location.origin);

  // —— worker 侧能力 ——
  if (typeof chrome !== "undefined" && chrome.runtime && chrome.runtime.sendMessage) {
    try {
      chrome.runtime.sendMessage({ type: "probe" }, (res) => {
        const err = chrome.runtime.lastError;
        if (err) {
          push("w.probe", "error: " + err.message);
          workerState = "error";
          return;
        }
        if (!res || !res.ok) {
          push("w.probe", "error: no-response");
          workerState = "empty";
          return;
        }
        for (const [k, v] of Object.entries(res.api || {})) push(k, v);
        workerState = "ok";
      });
    } catch (e) {
      push("w.probe", "error: " + e.message);
      workerState = "threw";
    }
  } else {
    push("w.probe", "missing");
    workerState = "no-runtime";
  }

  // —— 单点发布 ——
  // 等页面侧写完 isolated-world 判定（测试页在 1.2s 写），再一次性发出。
  setTimeout(() => {
    // 页面脚本往 #rb-page-probe 的 data-value 写结论：
    // 能看见我们的全局标记就是 iso-leak。
    const pageMark = document.getElementById("rb-page-probe");
    push("cs.iso", pageMark && pageMark.dataset.value ? pageMark.dataset.value : "n/a");
    push("cs.worker", workerState);
    try {
      document.title = "RBEXT:v1;" + entries.join(";");
    } catch (_e) {
      // 页面已卸载时写不进去，忽略
    }
  }, PUBLISH_AT_MS);

  // 保留手动探测入口（isolated world 的 console 不污染页面）
  if (!window[MARK]) {
    Object.defineProperty(window, MARK, {
      value: () => entries.slice(),
      enumerable: false,
      configurable: false,
    });
  }
})();
