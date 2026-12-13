"""Cookie 共享探针服务：给"崩溃隔离改造没有破坏存储共享"这条验收提供证据。

背景：M1.9 给每个标签派生了**专属**的 `CefRequestContext`，目的是拿到
CEF 层面的渲染进程隔离（"不同 request context 的浏览器绝不会被托管到同一
渲染进程"）。但派生用的是 `CreateContextShared`——**共享存储**，
所以 cookie / localStorage 仍应在标签间互通，保持 Chrome 语义。

怎么验：
  GET /set   → 服务端种一个 Cookie，并回显"这次请求带没带 cookie"
  GET /echo  → 回显"这次请求带没带 cookie"（不带 = 存储没共享）
  GET /same  → 回显请求头里的 User-Agent 片段与进程无关，仅作辅助

用法：python3 scripts/cookie-server.py 8766
"""

import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

COOKIE_NAME = "rb_probe"
COOKIE_VALUE = "shared-ok"


class CookieHandler(BaseHTTPRequestHandler):
    def do_GET(self):  # noqa: N802 - BaseHTTPRequestHandler 的约定名
        raw = self.headers.get("Cookie")
        has_cookie = raw is not None and COOKIE_NAME in raw

        if self.path.startswith("/set"):
            body = (
                "<!DOCTYPE html><html lang='zh-CN'><head><meta charset='utf-8'>"
                "<title>种 cookie</title></head><body>"
                "<h1>已种 cookie</h1>"
                f"<p id='probe'>本次请求携带 cookie：{'是' if has_cookie else '否'}</p>"
                f"<p>cookie 内容：{raw or '(无)'}</p>"
                "</body></html>"
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Set-Cookie", f"{COOKIE_NAME}={COOKIE_VALUE}; Path=/")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        if self.path.startswith("/seq"):
            # 延迟 5 秒再跳 /echo：用来消除"cookie 还没提交就发下一个请求"的竞态。
            # 三个标签几乎同时加载时，第二个标签的请求可能在第一个标签的
            # Set-Cookie 落库之前就发出去了——那样的结果是**假阴性**。
            body = (
                "<!DOCTYPE html><html lang='zh-CN'><head><meta charset='utf-8'>"
                "<title>延迟读取 cookie</title></head><body>"
                "<h1>5 秒后读取 cookie</h1>"
                "<script>setTimeout(function(){location.href='/echo';},5000);</script>"
                "</body></html>"
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        body = (
            "<!DOCTYPE html><html lang='zh-CN'><head><meta charset='utf-8'>"
            "<title>读 cookie</title></head><body>"
            "<h1>读取 cookie</h1>"
            f"<p id='probe'>本次请求携带 cookie：{'是' if has_cookie else '否'}</p>"
            f"<p>cookie 内容：{raw or '(无)'}</p>"
            "<p>判据：显示「是」说明标签间<b>存储共享</b>成立。</p>"
            "</body></html>"
        ).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, fmt, *args):
        # 这里**要**打印：验收要靠"服务端看到了什么"来判断存储是否共享。
        raw = self.headers.get("Cookie")
        print(f"[{self.path}] Cookie={raw or '(无)'}", flush=True)


def main() -> int:
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8766
    srv = HTTPServer(("127.0.0.1", port), CookieHandler)
    print(f"cookie 探针已启动：http://127.0.0.1:{port}/set （与 /echo）")
    srv.serve_forever()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())


if __name__ == "__main__":
    raise SystemExit(main())
