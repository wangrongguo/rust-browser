#!/usr/bin/env python3
# M6.4 崩溃上报接收端（.ips 方案）。
#
# 职责：
#   1. 接收 POST /upload（raw .ips 崩溃报告 + X-RB-Version/X-RB-Dump-Hash 头）；
#   2. **去重落盘**：按 (version, sha256) 存 store/<version>/<hash>.ips，
#      重复内容不再落盘、只在日志里记 duplicate=true；
#   3. GET /summary：日报——按崩溃签名聚合的计数（Top 10）。
#
# 签名口径：`procName | exception.type | exception.signal | termination`，
# 从 .ips 正文 JSON 解析（第一行是 header JSON，其余是 body JSON）。
# 符号化（崩溃栈回溯）需要 dSYM + 工具链，待签名/公证后补齐。
#
# 用法：python3 scripts/crash-upload-server.py <port> <store_dir>
#   存储布局：<store_dir>/<version>/<hash>.ips + <store_dir>/received.log(JSONL)
import hashlib
import json
import os
import sys
import time
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 8779
STORE = os.path.abspath(sys.argv[2]) if len(sys.argv) > 2 else "/tmp/rb-crash-store"
LOG_PATH = os.path.join(STORE, "received.log")


def parse_ips_signature(data: bytes):
    """从 .ips 提取崩溃签名；解析失败返回 None。

    .ips 格式：第一行 JSON header，其余是 body JSON
    （procName / exception.type / exception.signal / termination.indicator）。
    """
    try:
        text = data.decode("utf-8", errors="replace")
        parts = text.split("\n", 1)
        if len(parts) < 2:
            return None
        body = json.loads(parts[1])
        exc = body.get("exception") or {}
        term = body.get("termination") or {}
        proc = body.get("procName") or body.get("app_name") or "unknown"
        etype = exc.get("type") or "unknown"
        esig = exc.get("signal") or ""
        term = term.get("indicator") or ""
        return f"{proc} | {etype} | {esig} | {term}".strip()
    except (json.JSONDecodeError, ValueError, IndexError):
        return None


class CrashHandler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):  # 静默默认访问日志，事件都走 received.log
        pass

    def do_POST(self):
        if self.path != "/upload":
            self.send_error(404)
            return
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            self.send_error(400)
            return
        if length <= 0 or length > 20 * 1024 * 1024:  # 20 MB 上限（.ips 很小）
            self.send_error(400)
            return
        body = self.rfile.read(length)
        version = self.headers.get("X-RB-Version", "unknown")
        digest = hashlib.sha256(body).hexdigest()

        vdir = os.path.join(STORE, version)
        os.makedirs(vdir, exist_ok=True)
        dst = os.path.join(vdir, f"{digest}.ips")
        duplicate = os.path.exists(dst)
        if not duplicate:
            with open(dst, "wb") as f:
                f.write(body)

        sig = parse_ips_signature(body)
        entry = {
            "ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "version": version,
            "hash": digest,
            "bytes": len(body),
            "duplicate": duplicate,
            "signature": sig,
        }
        with open(LOG_PATH, "a") as f:
            f.write(json.dumps(entry, ensure_ascii=False) + "\n")
        print(f"[upload] {version} {digest[:12]} bytes={len(body)} dup={duplicate} "
              f"sig={sig}", flush=True)
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.end_headers()
        self.wfile.write(b"ok\n")

    def do_GET(self):
        if self.path != "/summary":
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.end_headers()
        self.wfile.write(build_summary().encode("utf-8"))


def load_entries():
    if not os.path.exists(LOG_PATH):
        return []
    entries = []
    with open(LOG_PATH) as f:
        for line in f:
            line = line.strip()
            if line:
                try:
                    entries.append(json.loads(line))
                except json.JSONDecodeError:
                    pass
    return entries


def build_summary():
    """日报：总数 / 去重数 / Top 崩溃签名。"""
    entries = load_entries()
    if not entries:
        return "崩溃日报：暂无上报\n"
    per_sig_count = Counter()
    per_version = Counter()
    for e in entries:
        sig = e.get("signature") or "未解析签名"
        per_sig_count[(e["version"], sig)] += 1
        per_version[e["version"]] += 1

    lines = ["===== 崩溃日报 =====",
             f"上报总数：{len(entries)}（去重后 {len(set(e['hash'] for e in entries))} 种）"]
    lines.append("按版本：")
    for v, c in sorted(per_version.items()):
        lines.append(f"  {v}: {c}")
    lines.append("Top 崩溃签名（version | 签名 | 次数）：")
    for (v, sig), c in per_sig_count.most_common(10):
        lines.append(f"  {v} | {sig} | {c}")
    lines.append("====================")
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    os.makedirs(STORE, exist_ok=True)
    print(f"崩溃上报端：http://127.0.0.1:{PORT}/upload  存储目录：{STORE}", flush=True)
    ThreadingHTTPServer(("127.0.0.1", PORT), CrashHandler).serve_forever()
