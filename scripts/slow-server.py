"""慢速 HTTP 服务：给"加载中 ⟳ 变 ✕"这条验收提供足够长的加载窗口。

为什么要慢：本地 file:// 几乎瞬间加载完，`on_loading_state_change` 的
"加载中"状态一闪而过，抓不到。按住 6 秒再返回，验收窗口足够宽。

用法：python3 scripts/slow-server.py 8765
然后浏览器打开 http://127.0.0.1:8765/slow
"""

import sys
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

DELAY_SECONDS = 6.0


class SlowHandler(BaseHTTPRequestHandler):
    def do_GET(self):  # noqa: N802 - BaseHTTPRequestHandler 的约定名
        time.sleep(DELAY_SECONDS)
        body = (
            "<!DOCTYPE html><html lang='zh-CN'><head><meta charset='utf-8'>"
            "<title>慢加载样本</title></head><body>"
            "<h1>慢加载样本</h1>"
            f"<p>服务端故意延迟 {DELAY_SECONDS:.0f} 秒才返回。</p>"
            "<p>用途：验收 M1.8 的「加载中 ⟳ 变 ✕」。</p>"
            "</body></html>"
        ).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, fmt, *args):  # 静音：验收日志要干净
        pass


def main() -> int:
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8765
    srv = HTTPServer(("127.0.0.1", port), SlowHandler)
    print(f"慢速服务已启动：http://127.0.0.1:{port}/slow （延迟 {DELAY_SECONDS:.0f}s）")
    srv.serve_forever()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
