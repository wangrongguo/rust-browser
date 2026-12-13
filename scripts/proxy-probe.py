#!/usr/bin/env python3
"""M3 验收用的最小 HTTP 代理：把每个请求行记到文件，并返回一个固定页面。

它不是真代理（不转发上游），但足够回答一个问题：
**浏览器有没有把请求送到我们配置的代理？**

用法：python3 scripts/proxy-probe.py <端口> <请求日志文件>
"""
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        with open(self.server.log_path, "a", encoding="utf-8") as f:
            f.write(self.requestline + "\n")
        body = b"<!doctype html><title>RB_PROXY_OK</title><h1>VIA_PROXY</h1>"
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


def main():
    port = int(sys.argv[1])
    Handler.log_path = sys.argv[2]
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    server.log_path = sys.argv[2]
    server.serve_forever()


if __name__ == "__main__":
    main()
