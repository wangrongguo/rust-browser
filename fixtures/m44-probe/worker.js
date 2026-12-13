// M4.4 兼容矩阵探针：service worker 侧只做一件事——
// 打开 probe.html（chrome-extension:// 页面 = 完整扩展上下文）。
// CEF 158 的 --load-extension 路径不启动 MV3 service worker
// （实测：worker 顶层脚本完全不执行，连 console 都没有），
// 而扩展页面可以跑全部 chrome.* API——这也是 M0 32 项探针
// 收集 w.* 结果的真实通道。
chrome.tabs.create({ url: chrome.runtime.getURL("probe.html") });
