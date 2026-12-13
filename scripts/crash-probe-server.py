"""崩溃隔离探针服务：给 DoD-3「单 Tab 崩溃不影响其余」提供**可自动判定**的证据。

核心手法：让幸存的标签**持续轮询**服务端，崩溃的标签停止轮询。
于是"崩溃之后服务端还在持续收到 ping"就等于"其它标签活着"，
不需要人眼看截图。

端点：
  /alive?tag=N  → 返回一个每秒 fetch('/ping?tag=N') 的页面（幸存者的心跳）
  /ping?tag=N   → 记录一次心跳（服务端日志里能看到时间戳）
  /crash        → 返回一个 800ms 后跳 chrome://kill 的页面（把渲染进程干掉）

为什么三个端点**必须同源**（都挂在 127.0.0.1:8766 下）：
同源 = 同一个站点 = Chromium 的 site isolation **可能**把它们放进同一个
渲染进程。这正是最难的情形，也是"单页崩溃可能带走全部"真正会发生的地方。
跨站点测出来的不算证据。

用法：python3 scripts/crash-probe-server.py 8767
"""

import sys
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

START = time.time()
PINGS = []


def stamp() -> str:
    return f"t+{time.time() - START:6.2f}s"


class CrashProbeHandler(BaseHTTPRequestHandler):
    def do_GET(self):  # noqa: N802 - BaseHTTPRequestHandler 的约定名
        path = self.path.split("?")[0]
        query = self.path.split("?")[1] if "?" in self.path else ""
        tag = "?"
        if "tag=" in query:
            tag = query.split("tag=")[1].split("&")[0]

        if path == "/ping":
            PINGS.append((stamp(), tag))
            print(f"[{stamp()}] ping tag={tag}", flush=True)
            body = b"pong"
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        if path == "/oom":
            # 由网页内容触发的**真实渲染进程崩溃**：不断分配大数组直到
            # V8 堆爆掉，渲染进程被 OOM 杀掉（termination status = 内存不足）。
            #
            # 为什么不用 chrome://kill：web 内容导航到 chrome:// 会被 Chromium
            # 拦截（实测无效），而且**浏览器发起的** chrome://kill 导航会把
            # 标签切到另一个渲染进程——那样测的是"标签换进程"，不是
            # "同渲染进程里的兄弟标签会不会被带走"。
            # OOM 崩溃留在原地，才测得到真正的传播问题。
            body = (
                "<!DOCTYPE html><html lang='zh-CN'><head><meta charset='utf-8'>"
                "<title>OOM 崩溃样本</title></head><body>"
                "<h1>正在耗尽渲染进程内存</h1>"
                "<script>"
                "var a=[];"
                "// 同步分配：不能用 setTimeout——后台标签的定时器会被节流到 1 次/秒，"
                "// 根本跑不出 OOM。同步循环会一直占着渲染进程直到 V8 堆爆掉。"
                "for(var i=0;i<1000000;i++){ a.push(new Array(1e6).fill(0)); }"
                "</script></body></html>"
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        if path == "/crash":
            body = (
                "<!DOCTYPE html><html lang='zh-CN'><head><meta charset='utf-8'>"
                "<title>崩溃样本</title></head><body>"
                "<h1>即将强杀渲染进程</h1>"
                "<script>setTimeout(function(){location.href='chrome://kill';},800);</script>"
                "</body></html>"
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        # /alive：每秒心跳一次，直到这个标签的渲染进程死掉
        body = (
            "<!DOCTYPE html><html lang='zh-CN'><head><meta charset='utf-8'>"
            "<title>存活探针</title></head><body>"
            f"<h1>存活探针 tag={tag}</h1>"
            "<p id='n'>0</p>"
            "<script>"
            "var n=0;"
            "setInterval(function(){"
            f"fetch('/ping?tag={tag}').then(function(){{n++;document.getElementById('n').textContent=n;}});"
            "},1000);"
            "</script></body></html>"
        ).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, fmt, *args):
        pass


def main() -> int:
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8767
    # 绑定 0.0.0.0 才能用 127.0.0.2/127.0.0.3… 这些不同的**站点**。
    # （127.0.0.0/8 整段都是回环，端口不同不算不同站点。）
    bind = sys.argv[2] if len(sys.argv) > 2 else "0.0.0.0"
    srv = HTTPServer((bind, port), CrashProbeHandler)
    print(f"崩溃隔离探针已启动：http://127.0.0.1:{port}/alive （与 /crash 同源）", flush=True)
    srv.serve_forever()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
