#!/usr/bin/env python3
"""Self-test for tools/mcp-debug/server.py against an in-memory stub device.

Starts a stub HTTP server (contract endpoints + the real /api/fs/* shapes
from src/drivers/wifi.rs) on 127.0.0.1:18099, spawns server.py as a
subprocess, drives it over stdio JSON-RPC, asserts behaviour, then tears
everything down. Exit code 0 iff all checks pass. Stdlib only.
"""

import base64
import json
import hashlib
import math
import os
import struct
import subprocess
import sys
import threading
import tempfile
import urllib.parse
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
PORT = 18099
TOKEN = "123456"

# --- stub device state -----------------------------------------------------

LOG_OLDEST = 1000
LOG_LINES = []
for i in range(450):
    seq = LOG_OLDEST + i
    if i == 120:
        text = "[WIFI] ERROR NEEDLE link down seq=%d" % seq
    elif i == 300:
        text = "[MP3] ERROR NEEDLE decoder stall seq=%d" % seq
    elif i % 97 == 0:
        text = "[MON] heap=62KiB seq=%d" % seq
    else:
        text = "[BOOT] routine line seq=%d" % seq
    LOG_LINES.append((seq, 1000 + i * 10, text))

def _current_log_head():
    return LOG_LINES[-1][0] + 1 if LOG_LINES else LOG_OLDEST

DEBUG_LOG_BYTES = ("\n".join(
    ["2025-01-01 sd boot ok"] +
    ["log line %03d routine" % i for i in range(1, 60)] +
    ["ERROR NEEDLE first hit here"] +
    ["after first %d" % i for i in range(5)] +
    ["log line %03d routine" % i for i in range(60, 140)] +
    ["ERROR NEEDLE second hit here"] +
    ["tail line %d" % i for i in range(10)] +
    [""]
)).encode("utf-8")

received = {"cmd": [], "reboot": 0, "fs_read": 0, "shot": 0, "memdump_reads": 0,
            "mic_reads": 0,
            "fs_mkdir": [], "fs_dirs": set(), "fs_files": {},
            "fs_chunk_sizes": [], "fs_abort": 0}
fs_write_state = {"path": None, "buf": bytearray(), "fail_chunk": False}

# Deterministic RGB565Swapped framebuffer: byte0 = high byte (big-endian
# u16, see server.py _png_from_rgb565 comment). First row is the canonical
# red/green/blue/white/black sequence; rest is a simple x/y pattern.
SHOT_W = SHOT_H = 360
_first_row = [0xF800, 0x07E0, 0x001F, 0xFFFF, 0x0000]
_pixels = []
for _y in range(SHOT_H):
    for _x in range(SHOT_W):
        if _y == 0 and _x < len(_first_row):
            _pixels.append(_first_row[_x])
        else:
            _pixels.append(((_x & 0x1F) << 11) | ((_y & 0x3F) << 5) | (_x & 0x1F))
SHOT_FRAME = struct.pack(">%dH" % len(_pixels), *_pixels)
shot_state = {"mode": "normal", "grab": 0, "chunk_in_grab": 0}

# --- synthetic MEMDUMP.BIN fixture (independent of server.py) --------------
MEMDUMP_BASE = 0x3FC90000
MEMDUMP_UPTIME_MS = 123456
memdump_state = {"data": None, "start": "", "done": ""}
MP3STAT_LINE = ("[MP3STAT] frames=4242 state=1 dec_max_us=5100 fill_max_us=900 "
                "tick_gap_max_us=41000 qfree_min=3 perr=0")
MP3STB_LINE = ("[MP3STB] zfill=7 qempty=2 feed_gap_max_us=38000 "
               "qdepth_min=1 fed=123456")

# --- synthetic mic capture fixture (independent of server.py) --------------
# mode: "normal" | "err" | "samples_off" | "peak_off"
mic_state = {"pcm": b"", "mode": "normal"}

def _synth_mic(duration_ms):
    """Deterministic 440 Hz sine, mono s16le at 16 kHz. Returns
    (pcm_bytes, peak, rms_floor_sqrt, clipped) mirroring the device
    stats contract (rms = isqrt(sum_sq // n), clipped = |s| > 32767)."""
    n = duration_ms * 16
    samples = [int(round(8000 * math.sin(2 * math.pi * 440 * i / 16000)))
               for i in range(n)]
    peak = max((abs(s) for s in samples), default=0)
    sum_sq = sum(s * s for s in samples)
    rms = math.isqrt(sum_sq // n) if n else 0
    clipped = sum(1 for s in samples if abs(s) > 32767)
    pcm = struct.pack("<%dh" % n, *samples) if n else b""
    return pcm, peak, rms, clipped

def _fixture_fnv1a32(data):
    h = 0x811C9DC5
    for b in data:
        h = ((h ^ b) * 0x01000193) & 0xFFFFFFFF
    return h

def _fixture_payload(tag, length):
    return bytes(((tag * 41 + j * 13 + 7) & 0xFF) for j in range(length))

def _default_memdump_regions():
    lengths = [16, 8, 64, 0, 32]
    names = ["dram_data", "dram_wifi", "dram_bss", "dram_noinit", "cpu0_stack"]
    regions = []
    addr = MEMDUMP_BASE
    for name, length in zip(names, lengths):
        regions.append((name, addr, length))
        addr += length
    regions.append(("dram2", 0x3FCDB700, 48))
    regions.append(("dram_dcache", 0x3FCF0000, 32))
    return regions

def _build_memdump(regions, uptime_ms=MEMDUMP_UPTIME_MS, bad_fnv_index=None):
    out = [struct.pack("<4sHHIII", b"MDMP", 1, len(regions), uptime_ms, 0, 0)]
    out.extend(struct.pack("<II12s", addr, length, name.encode("ascii"))
               for name, addr, length in regions)
    metas = []
    for i, (name, addr, length) in enumerate(regions):
        payload = _fixture_payload(i + 1, length)
        fnv = _fixture_fnv1a32(payload)
        if i == bad_fnv_index:
            fnv ^= 1
        out.append(payload + struct.pack("<I", fnv))
        metas.append({"name": name, "addr": addr, "len": length, "fnv_ok": True})
    return b"".join(out), metas

def _memdump_case(label, regions=None, bad_fnv_index=None, truncate=0, trailing=b"",
                  done_bytes_delta=0, done_errors=0, done_bytes=None,
                  start_ms=None, uptime_ms=MEMDUMP_UPTIME_MS,
                  bss_heap=None, dram2_heap=None, dram_dcache_heap=None):
    regions = list(regions) if regions is not None else _default_memdump_regions()
    data, metas = _build_memdump(regions, uptime_ms, bad_fnv_index)
    if truncate:
        data = data[:-truncate]
    data += trailing
    by_name = {m["name"]: m for m in metas}
    if bss_heap is None:
        bss_heap = (by_name["dram_bss"]["addr"] + 8, 32, 12)
    if dram2_heap is None:
        d2 = by_name["dram2"]
        dram2_heap = (d2["addr"], d2["len"], 20)
    if dram_dcache_heap is None:
        dc = by_name["dram_dcache"]
        dram_dcache_heap = (dc["addr"], dc["len"], 20)
    if start_ms is None:
        start_ms = uptime_ms
    if done_bytes is None:
        done_bytes = len(data) + done_bytes_delta
    start = ("[MEMDUMP] start regions=7 ms=%d dram2=0x%08x,%d,%d dram_bss=0x%08x,%d,%d dram_dcache=0x%08x,%d,%d"
             % (start_ms, dram2_heap[0], dram2_heap[1], dram2_heap[2],
                bss_heap[0], bss_heap[1], bss_heap[2],
                dram_dcache_heap[0], dram_dcache_heap[1], dram_dcache_heap[2]))
    done = "[MEMDUMP] done bytes=%d errors=%d" % (done_bytes, done_errors)
    return {"label": label, "data": data, "metas": metas, "start": start,
            "done": done, "uptime_ms": uptime_ms,
            "heaps": {"dram2": {"addr": dram2_heap[0], "len": dram2_heap[1], "free": dram2_heap[2]},
                      "dram_bss": {"addr": bss_heap[0], "len": bss_heap[1], "free": bss_heap[2]},
                      "dram_dcache": {"addr": dram_dcache_heap[0], "len": dram_dcache_heap[1], "free": dram_dcache_heap[2]}}}

def _set_memdump_case(case):
    memdump_state["data"] = case["data"]
    memdump_state["start"] = case["start"]
    memdump_state["done"] = case["done"]


class StubHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):  # keep test output clean
        pass

    def _send(self, code, body, ctype="application/json", extra=None):
        if isinstance(body, str):
            body = body.encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        for k, v in (extra or {}).items():
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)

    def _token_ok(self):
        return self.headers.get("X-Token") == TOKEN

    def _form(self):
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n).decode("utf-8") if n else ""
        return {k: v[0] for k, v in urllib.parse.parse_qs(raw).items()}

    def do_GET(self):
        parsed = urllib.parse.urlparse(self.path)
        q = {k: v[0] for k, v in urllib.parse.parse_qs(parsed.query).items()}
        path = parsed.path
        if path.startswith("/api/") and not self._token_ok():
            return self._send(401, '{"ok":false,"error":"unauthorized"}')
        if path == "/api/debug/status":
            return self._send(200, json.dumps({
                "state": 3, "ssid": "HomeNet", "ip": "192.168.1.50", "page": 2,
                "heap_kib": 62, "psram_kib": 7040, "psram_total_kib": 8192,
                "cpu0": 41, "cpu1": 12, "sd_present": True,
                "sd_free_mib": 15000, "sd_total_mib": 29141,
                "batt_mv": 4021, "batt_pct": 78, "uptime_s": 3600,
                "flash_used_kib": 1234, "flash_total_kib": 4096,
                "sd_fail": "", "mp3_state": 0, "mp3_pos_s": 0, "mp3_total_s": 0,
                "log_head_seq": _current_log_head(), "log_oldest_seq": LOG_OLDEST,
                "log_flushed_seq": 900, "sd_log_ok": True, "ring_on": True,
                "ntp_state": 2, "doro_ready": 1, "theme_loaded": 1,
            }))
        if path == "/api/debug/log":
            since = int(q.get("since", "0"))
            maximum = int(q.get("max", "200"))
            gap = 1 if since < LOG_OLDEST else 0
            start = LOG_OLDEST if gap else since
            rows = [r for r in LOG_LINES if r[0] >= start][:maximum]
            nxt = rows[-1][0] + 1 if rows else start
            body = "#next=%d gap=%d head=%d\n" % (nxt, gap, _current_log_head())
            body += "".join("%d %d %s\n" % r for r in rows)
            return self._send(200, body, "text/plain")
        if path == "/api/fs/list":
            items = [
                {"name": "DEBUG.LOG", "dir": 0, "size": len(DEBUG_LOG_BYTES)},
                {"name": "WIFI.CFG", "dir": 0, "size": 42},
                {"name": "MUSIC", "dir": 1, "size": 0},
            ]
            if memdump_state["data"] is not None:
                items.append({"name": "MEMDUMP.BIN", "dir": 0, "size": len(memdump_state["data"])})
            return self._send(200, json.dumps({"ok": True, "exfat": 0, "items": items}))
        if path == "/api/fs/read":
            req_path = q.get("path")
            if req_path == "MEMDUMP.BIN" and memdump_state["data"] is not None:
                received["memdump_reads"] += 1
                blob = memdump_state["data"]
            elif req_path == "DEBUG.LOG":
                received["fs_read"] += 1
                blob = DEBUG_LOG_BYTES
            else:
                return self._send(200, '{"ok":false,"error":"notfound"}')
            off = int(q.get("off", "0"))
            length = min(int(q.get("len", "8192")), 8192)
            chunk = blob[off:off + length]
            return self._send(200, chunk, "application/octet-stream")
        if path == "/api/debug/mic":
            received["mic_reads"] += 1
            blob = mic_state["pcm"]
            if not blob:
                return self._send(409, '{"ok":false,"error":"not_ready"}')
            off = int(q.get("off", "0"))
            length = min(int(q.get("len", "8192")), 8192)
            chunk = blob[off:off + length]
            return self._send(200, chunk, "application/octet-stream", extra={
                "X-Mic-Total": str(len(blob))})
        if path == "/api/debug/shot":
            received["shot"] += 1
            off = int(q.get("off", "0"))
            length = min(int(q.get("len", "8192")), 8192)
            if q.get("fresh") == "1":
                shot_state["grab"] += 1
                shot_state["chunk_in_grab"] = 0
            shot_state["chunk_in_grab"] += 1
            if shot_state["mode"] == "flip_once":
                # first grab: gen flips 41->42 after chunk0; restart grab is steady 42
                gen = 41 if (shot_state["grab"] == 1 and shot_state["chunk_in_grab"] <= 1) else 42
            else:
                gen = 7
            chunk = SHOT_FRAME[off:off + length]
            return self._send(200, chunk, "application/octet-stream", extra={
                "X-Shot-Gen": str(gen), "X-Shot-Total": str(len(SHOT_FRAME)),
                "X-Shot-W": str(SHOT_W), "X-Shot-H": str(SHOT_H)})
        return self._send(404, '{"ok":false,"error":"notfound"}')

    def do_POST(self):
        parsed = urllib.parse.urlparse(self.path)
        path = parsed.path
        if path.startswith("/api/") and not self._token_ok():
            return self._send(401, '{"ok":false,"error":"unauthorized"}')
        if path == "/api/debug/cmd":
            form = self._form()
            received["cmd"].append(form)
            if form.get("cmd") == "memdump" and memdump_state["data"] is not None:
                seq = _current_log_head()
                ts = LOG_LINES[-1][1] + 10 if LOG_LINES else 1000
                LOG_LINES.append((seq, ts, memdump_state["start"]))
                LOG_LINES.append((seq + 1, ts + 10, memdump_state["done"]))
            if form.get("cmd") == "mp3stat":
                seq = _current_log_head()
                ts = LOG_LINES[-1][1] + 10 if LOG_LINES else 1000
                LOG_LINES.append((seq, ts, MP3STAT_LINE))
                LOG_LINES.append((seq + 1, ts + 10, MP3STB_LINE))
            if form.get("cmd") == "doro_reload":
                seq = _current_log_head()
                ts = LOG_LINES[-1][1] + 10 if LOG_LINES else 1000
                nbytes = len(received["fs_files"].get("DORO/DORO.BIN", b""))
                LOG_LINES.append((seq, ts, "[DORO] loaded bytes=%d clips=3 frames=13" % nbytes))
            if form.get("cmd") == "theme_reload":
                seq = _current_log_head()
                ts = LOG_LINES[-1][1] + 10 if LOG_LINES else 1000
                blob = received["fs_files"].get("THEME.CFG", b"")
                keys = sum(1 for ln in blob.decode("utf-8", "replace").splitlines()
                           if "=" in ln and not ln.lstrip().startswith("#"))
                LOG_LINES.append((seq, ts, "[THEME] loaded bytes=%d keys=%d" % (len(blob), keys)))
            if form.get("cmd") == "mic":
                seq = _current_log_head()
                ts = LOG_LINES[-1][1] + 10 if LOG_LINES else 1000
                try:
                    ms = int(form.get("arg") or 2000)
                except (TypeError, ValueError):
                    ms = 2000
                if mic_state["mode"] == "err":
                    mic_state["pcm"] = b""
                    LOG_LINES.append((seq, ts, "[MIC] err code=1"))
                else:
                    pcm, peak, rms, clipped = _synth_mic(ms)
                    mic_state["pcm"] = pcm
                    samples_log = ms * 16 + (1 if mic_state["mode"] == "samples_off" else 0)
                    peak_log = peak + 1 if mic_state["mode"] == "peak_off" else peak
                    LOG_LINES.append((seq, ts,
                        "[MIC] done samples=%d peak=%d rms=%d clipped=%d" %
                        (samples_log, peak_log, rms, clipped)))
            return self._send(200, json.dumps({"ok": True, "cmd": form.get("cmd")}))
        if path == "/api/fs/mkdir":
            form = self._form()
            received["fs_mkdir"].append(form.get("path"))
            if form.get("path") in received["fs_dirs"]:
                return self._send(200, '{"ok":false,"error":"exists"}')
            received["fs_dirs"].add(form.get("path"))
            return self._send(200, '{"ok":true}')
        if path == "/api/fs/write/begin":
            form = self._form()
            fs_write_state["path"] = form.get("path")
            fs_write_state["buf"] = bytearray()
            return self._send(200, '{"ok":true}')
        if path == "/api/fs/write/chunk":
            n = int(self.headers.get("Content-Length") or 0)
            raw = self.rfile.read(n) if n else b""
            received["fs_chunk_sizes"].append(len(raw))
            if fs_write_state.get("fail_chunk"):
                return self._send(200, '{"ok":false,"error":"io"}')
            fs_write_state["buf"] += raw
            return self._send(200, '{"ok":true}')
        if path == "/api/fs/write/finish":
            self._form()
            received["fs_files"][fs_write_state["path"]] = bytes(fs_write_state["buf"])
            fs_write_state["path"] = None
            fs_write_state["buf"] = bytearray()
            return self._send(200, '{"ok":true}')
        if path == "/api/fs/write/abort":
            self._form()
            received["fs_abort"] += 1
            fs_write_state["path"] = None
            fs_write_state["buf"] = bytearray()
            return self._send(200, '{"ok":true}')
        if path == "/api/debug/reboot":
            form = self._form()
            if form.get("confirm") != "1":
                return self._send(400, '{"ok":false,"error":"confirm_required"}')
            received["reboot"] += 1
            return self._send(200, json.dumps({"ok": True, "rebooting": True}))
        return self._send(404, '{"ok":false,"error":"notfound"}')


# --- MCP stdio client ------------------------------------------------------

class McpClient:
    def __init__(self, env, cache_dir):
        self.proc = subprocess.Popen(
            [sys.executable, "-c",
             "import sys, server; server.CACHE_DIR = sys.argv[1]; server.main()",
             cache_dir],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True, encoding="utf-8", env=env, bufsize=1,
            cwd=SCRIPT_DIR)
        self._id = 0

    def request(self, method, params=None):
        self._id += 1
        rid = self._id
        frame = {"jsonrpc": "2.0", "id": rid, "method": method}
        if params is not None:
            frame["params"] = params
        self.proc.stdin.write(json.dumps(frame) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError("server closed stdout (exit=%s)" % self.proc.poll())
        resp = json.loads(line)
        assert resp.get("id") == rid, "id mismatch: req=%s resp=%s" % (rid, resp)
        return resp

    def notify(self, method):
        self.proc.stdin.write(json.dumps(
            {"jsonrpc": "2.0", "method": method, "params": {}}) + "\n")
        self.proc.stdin.flush()

    def call(self, name, arguments=None):
        resp = self.request("tools/call", {"name": name, "arguments": arguments or {}})
        result = resp.get("result") or {}
        text = ""
        for part in result.get("content", []):
            text += part.get("text", "")
        return bool(result.get("isError")), text, resp

    def close(self):
        try:
            if self.proc.stdin:
                self.proc.stdin.close()
        except Exception:
            pass
        try:
            self.proc.wait(timeout=5)
        except Exception:
            self.proc.kill()
            self.proc.wait(timeout=5)


# --- assertions ------------------------------------------------------------

FAILURES = []


def check(label, cond, detail=""):
    status = "PASS" if cond else "FAIL"
    print("[%s] %s%s" % (status, label, (" -- " + str(detail)[:200]) if detail and not cond else ""))
    if not cond:
        FAILURES.append(label)


def seqs_in(text):
    out = []
    for line in text.splitlines():
        parts = line.split(None, 2)
        if len(parts) == 3 and parts[0].isdigit() and parts[1].isdigit():
            out.append(int(parts[0]))
    return out


def touch_count():
    return len([c for c in received["cmd"] if c.get("cmd") == "touch"])


def mic_cmd_count():
    return len([c for c in received["cmd"] if c.get("cmd") == "mic"])


def decode_png(png):
    """Return (w, h, first_row_rgb_triples) for a filter-0 RGB PNG."""
    assert png[:8] == b"\x89PNG\r\n\x1a\n", png[:8]
    assert png[12:16] == b"IHDR"
    w, h = struct.unpack(">II", png[16:24])
    idat = b""
    pos = 8
    while pos < len(png):
        ln, tag = struct.unpack(">I4s", png[pos:pos + 8])
        if tag == b"IDAT":
            idat += png[pos + 8:pos + 8 + ln]
        pos += 12 + ln
    raw = zlib.decompress(idat)
    stride = 1 + w * 3
    assert all(raw[y * stride] == 0 for y in range(h)), "filter bytes"
    row = raw[1:1 + w * 3]
    triples = [tuple(row[i:i + 3]) for i in range(0, min(w, 5) * 3, 3)]
    return w, h, triples

def main():
    stub = ThreadingHTTPServer(("127.0.0.1", PORT), StubHandler)
    thread = threading.Thread(target=stub.serve_forever, daemon=True)
    thread.start()
    client = None
    cache_tmp = None
    try:
        env = dict(os.environ)
        # dead host first: exercises failover to the stub host
        env["MIRUI_DEBUG_HOSTS"] = "127.0.0.1:1,127.0.0.1:%d" % PORT
        env["MIRUI_DEBUG_TOKEN"] = TOKEN
        env.pop("http_proxy", None)
        env.pop("https_proxy", None)
        env["http_proxy"] = "http://127.0.0.1:9"  # server must clear this itself
        cache_tmp = tempfile.TemporaryDirectory(prefix="mirui-debug-selftest-")
        cache_dir = cache_tmp.name
        cache_file = os.path.join(cache_dir, "DEBUG.LOG")
        client = McpClient(env, cache_dir)

        resp = client.request("initialize", {
            "protocolVersion": "2025-03-26", "capabilities": {},
            "clientInfo": {"name": "selftest", "version": "0"}})
        res = resp.get("result") or {}
        check("initialize echoes requested protocolVersion",
              res.get("protocolVersion") == "2025-03-26", res)
        check("initialize serverInfo mirui-debug/0.1",
              (res.get("serverInfo") or {}).get("name") == "mirui-debug" and
              (res.get("serverInfo") or {}).get("version") == "0.1", res)
        check("initialize capabilities.tools present",
              isinstance((res.get("capabilities") or {}).get("tools"), dict), res)

        client.notify("notifications/initialized")
        # next response must be the ping reply: proves notification got none
        resp = client.request("ping")
        check("ping -> {} (notification was ignored)", resp.get("result") == {}, resp)

        resp = client.request("tools/list")
        names = [t.get("name") for t in (resp.get("result") or {}).get("tools", [])]
        check("tools/list has the 13 debug tools",
              names == ["debug_status", "debug_logs", "debug_cmd",
                        "debug_restart", "debug_logfile_search", "debug_memdump",
                        "debug_mic", "debug_mp3stat",
                        "debug_tap", "debug_drag", "debug_screenshot",
                        "debug_doro_upload", "debug_theme_upload"], names)

        is_err, text, _ = client.call("debug_status")
        check("debug_status ok via 2nd host (failover) + X-Token sent",
              not is_err and "192.168.1.50" in text and "log_head_seq" in text and
              "sd_log_ok" in text and "ntp_state" in text and
              "doro_ready" in text and "theme_loaded" in text, text[:300])

        is_err, text, _ = client.call("debug_logs", {"max_lines": 200})
        s1 = seqs_in(text)
        check("debug_logs page1: gap from since=0 reported explicitly",
              not is_err and "gap=1" in text and "oldest" in text and
              s1 and s1[0] == LOG_OLDEST, text[:300])
        check("debug_logs page1: 200 lines from oldest", len(s1) == 200, len(s1))

        is_err, text, _ = client.call("debug_logs", {"max_lines": 200})
        s2 = seqs_in(text)
        check("debug_logs page2: session continuation, no dup/gap",
              not is_err and "gap=0" in text and s2 and
              s1 and s2[0] == s1[-1] + 1, (s1[-1:] , s2[:1], text[:200]))

        is_err, text, _ = client.call("debug_logs",
                                      {"since": LOG_OLDEST, "contains": "NEEDLE", "max_lines": 10})
        s3 = seqs_in(text)
        check("debug_logs explicit since + contains filter finds NEEDLE seqs",
              not is_err and s3 == [LOG_OLDEST + 120, LOG_OLDEST + 300], s3)

        cmds_before = len(received["cmd"])
        is_err, text, _ = client.call("debug_cmd", {"cmd": "shell", "arg": 1})
        check("debug_cmd rejects non-whitelisted cmd without sending",
              is_err and len(received["cmd"]) == cmds_before, text[:200])

        is_err, text, _ = client.call("debug_cmd", {"cmd": "page", "arg": 2})
        check("debug_cmd page arg=2 reaches device",
              not is_err and received["cmd"][-1].get("cmd") == "page" and
              received["cmd"][-1].get("arg") == "2", (text[:200], received["cmd"]))

        is_err, text, _ = client.call("debug_restart", {})
        check("debug_restart without confirm refused, no request sent",
              is_err and received["reboot"] == 0, text[:200])
        is_err, text, _ = client.call("debug_restart", {"confirm": False})
        check("debug_restart confirm=false refused, no request sent",
              is_err and received["reboot"] == 0, text[:200])
        is_err, text, _ = client.call("debug_restart", {"confirm": True})
        check("debug_restart confirm=true reaches device",
              not is_err and received["reboot"] == 1, (text[:200], received["reboot"]))

        is_err, text, _ = client.call("debug_logfile_search",
                                      {"keyword": "NEEDLE", "context": 1, "max_hits": 20})
        check("debug_logfile_search finds both hits with context",
              not is_err and "ERROR NEEDLE first hit" in text and
              "ERROR NEEDLE second hit" in text and "L61:" in text and
              "after first 0" in text, text[:400])
        check("debug_logfile_search downloaded via /api/fs/read chunks",
              received["fs_read"] >= 1 and os.path.isfile(cache_file),
              received["fs_read"])

        reads_before = received["fs_read"]
        is_err, text, _ = client.call("debug_logfile_search", {"keyword": "NEEDLE"})
        check("debug_logfile_search reuses cache on size match",
              not is_err and "reused" in text and received["fs_read"] == reads_before,
              (text[:200], received["fs_read"], reads_before))

        # --- touch injection -------------------------------------------------
        expected_first = [(255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 255), (0, 0, 0)]

        tc_before = touch_count()
        for bad in ({"x": 360, "y": 0}, {"x": -1, "y": 0}, {"x": True, "y": 0}, {"x": "12", "y": 0}):
            is_err, text, _ = client.call("debug_tap", bad)
            check("debug_tap rejects x=%r without sending" % (bad["x"],),
                  is_err and touch_count() == tc_before, text[:200])
        is_err, text, _ = client.call("debug_drag",
                                      {"x0": 0, "y0": 0, "x1": 10, "y1": 10, "fling_vy": 2601})
        check("debug_drag rejects fling_vy=2601 without sending",
              is_err and touch_count() == tc_before, text[:200])

        is_err, text, _ = client.call("debug_tap", {"x": 10, "y": 20})
        check("debug_tap reaches stub with exact fields",
              not is_err and received["cmd"][-1] == {"cmd": "touch", "x": "10", "y": "20"},
              (text[:200], received["cmd"][-1:]))

        is_err, text, _ = client.call("debug_drag", {"x0": 1, "y0": 2, "x1": 30, "y1": 40})
        check("debug_drag (no fling) reaches stub without fling field",
              not is_err and received["cmd"][-1] ==
              {"cmd": "touch", "x": "1", "y": "2", "x2": "30", "y2": "40"},
              (text[:200], received["cmd"][-1:]))

        is_err, text, _ = client.call("debug_drag",
                                      {"x0": 1, "y0": 2, "x1": 30, "y1": 40, "fling_vy": -1200})
        check("debug_drag with fling_vy=-1200 sends fling=-1200",
              not is_err and received["cmd"][-1] ==
              {"cmd": "touch", "x": "1", "y": "2", "x2": "30", "y2": "40", "fling": "-1200"},
              (text[:200], received["cmd"][-1:]))

        # --- screenshot ------------------------------------------------------
        shots_before = received["shot"]
        is_err, text, _ = client.call("debug_screenshot", {"max_w": 89})
        check("debug_screenshot rejects max_w=89 without sending",
              is_err and received["shot"] == shots_before, text[:200])

        resp = client.request("tools/call", {"name": "debug_screenshot", "arguments": {}})
        result = resp.get("result") or {}
        content = result.get("content") or []
        ok_blocks = (len(content) == 2 and content[0].get("type") == "text" and
                     content[1].get("type") == "image" and content[1].get("mimeType") == "image/png")
        check("debug_screenshot -> text+image content blocks", not result.get("isError") and ok_blocks, result.get("isError"))
        summary = content[0].get("text", "") if content else ""
        check("debug_screenshot summary has page/gen/coords",
              "page=2" in summary and "gen=7" in summary and "360x360" in summary and
              "coords=panel-360-space" in summary, summary)
        try:
            png = base64.b64decode(content[1]["data"])
            pw, ph, first = decode_png(png)
            check("debug_screenshot PNG is 360x360 with expected first row",
                  (pw, ph) == (360, 360) and first == expected_first, (pw, ph, first))
        except Exception as e:
            check("debug_screenshot PNG decodes", False, repr(e))

        resp = client.request("tools/call", {"name": "debug_screenshot", "arguments": {"max_w": 180}})
        result = resp.get("result") or {}
        content = result.get("content") or []
        try:
            png = base64.b64decode(content[1]["data"])
            pw, ph, first = decode_png(png)
            # NN 180-wide: out x=1 samples source x=2 (blue)
            check("debug_screenshot max_w=180 -> 180x180 PNG, NN first row",
                  not result.get("isError") and (pw, ph) == (180, 180) and
                  first[0] == (255, 0, 0) and first[1] == (0, 0, 255), (pw, ph, first))
        except Exception as e:
            check("debug_screenshot max_w=180 PNG decodes", False, repr(e))

        # gen flips mid-grab: implementation restarts assembly (fresh=1) and wins
        shot_state["mode"] = "flip_once"
        shot_state["grab"] = 0
        shot_state["chunk_in_grab"] = 0
        resp = client.request("tools/call", {"name": "debug_screenshot", "arguments": {}})
        result = resp.get("result") or {}
        content = result.get("content") or []
        shot_state["mode"] = "normal"
        try:
            png = base64.b64decode(content[1]["data"])
            pw, ph, first = decode_png(png)
            summary = content[0].get("text", "") if content else ""
            check("debug_screenshot gen-flip mid-grab restarts and succeeds (gen=42)",
                  not result.get("isError") and "gen=42" in summary and
                  (pw, ph) == (360, 360) and first == expected_first, (summary, pw, ph, first))
        except Exception as e:
            check("debug_screenshot gen-flip restart succeeds", False, repr(e))

        # --- memdump (synthetic fixture, isolated cache) --------------------
        ok_case = _memdump_case("valid")
        _set_memdump_case(ok_case)
        is_err, text, _ = client.call("debug_memdump", {})
        try:
            dump = json.loads(text)
        except Exception:
            dump = {}
        dump_path = dump.get("path") or ""
        try:
            with open(dump_path, "rb") as fh:
                dumped = fh.read()
        except OSError:
            dumped = b""
        check("debug_memdump valid fixture succeeds with exact regions/heaps/uptime/file",
              not is_err and dump.get("regions") == ok_case["metas"] and
              dump.get("heaps") == ok_case["heaps"] and
              dump.get("uptime_ms") == ok_case["uptime_ms"] and
              dump.get("size") == len(ok_case["data"]) and
              dump.get("sha256") == hashlib.sha256(ok_case["data"]).hexdigest() and
              dumped == ok_case["data"],
              (text[:300], dump.get("heaps"), dump.get("uptime_ms")))
        check("debug_memdump writes only inside isolated temp cache",
              bool(dump_path) and
              os.path.dirname(os.path.abspath(dump_path)) == os.path.abspath(cache_dir),
              dump_path)

        _base_regions = _default_memdump_regions()
        _bss_addr = _base_regions[2][1]
        _dram2_addr = _base_regions[5][1]
        _dcache_addr = _base_regions[6][1]
        _old_regions = (_base_regions[:5]
                        + [("dram2", 0x3FF80000, 48), _base_regions[6]])
        _overlap_regions = list(_base_regions)
        _overlap_regions[1] = ("dram_wifi", _base_regions[1][1] - 4, _base_regions[1][2])
        _missing_regions = _base_regions[:4] + _base_regions[5:]
        _swapped_regions = list(_base_regions)
        _swapped_regions[0] = ("dram_wifi", _base_regions[0][1], _base_regions[0][2])
        _swapped_regions[1] = ("dram_data", _base_regions[1][1], _base_regions[1][2])
        _dcache_outside_regions = list(_base_regions)
        _dcache_outside_regions[6] = ("dram_dcache", _base_regions[0][1], 32)

        error_cases = [
            _memdump_case("old address 0x3FF80000 with valid FNV", regions=_old_regions),
            _memdump_case("overlap", regions=_overlap_regions),
            _memdump_case("missing region", regions=_missing_regions),
            _memdump_case("wrong heap interval", bss_heap=(_bss_addr + 48, 32, 12)),
            _memdump_case("wrong dram2 heap triplet", dram2_heap=(_dram2_addr + 4, 48, 20)),
            _memdump_case("wrong dram_dcache heap triplet",
                          dram_dcache_heap=(_dcache_addr + 4, 32, 20)),
            _memdump_case("dram_dcache outside cache span",
                          regions=_dcache_outside_regions),
            _memdump_case("swapped region names", regions=_swapped_regions),
            _memdump_case("heap free exceeds len", dram2_heap=(_dram2_addr, 48, 49)),
            _memdump_case("bad FNV", bad_fnv_index=2),
            _memdump_case("truncation", truncate=3),
            _memdump_case("trailing byte", trailing=b"\x00"),
            _memdump_case("done errors>0", done_errors=1),
            _memdump_case("done byte mismatch", done_bytes_delta=16),
            _memdump_case("stale timestamp", start_ms=MEMDUMP_UPTIME_MS + 5000),
        ]
        for case in error_cases:
            _set_memdump_case(case)
            reads_before = received["memdump_reads"]
            is_err, text, _ = client.call("debug_memdump", {})
            check("debug_memdump rejects %s via isError (server alive)" % case["label"],
                  is_err and client.proc.poll() is None, text[:300])
            if case["label"] == "done errors>0":
                check("debug_memdump done errors>0 does not download stale data",
                      received["memdump_reads"] == reads_before,
                      (received["memdump_reads"], reads_before))

        # --- mp3stat ----------------------------------------------------
        is_err, text, _ = client.call("debug_mp3stat", {})
        try:
            stat = json.loads(text)
        except Exception:
            stat = {}
        check("debug_mp3stat ok=true frames=4242 zfill=7 qdepth_min=1 "
              "qempty=2 feed_gap_max_us=38000",
              not is_err and stat.get("ok") is True and
              stat.get("frames") == 4242 and stat.get("zfill") == 7 and
              stat.get("qdepth_min") == 1 and stat.get("qempty") == 2 and
              stat.get("feed_gap_max_us") == 38000, text[:300])

        # --- mic ----------------------------------------------------------
        mic_state["mode"] = "normal"
        reads_before = received["mic_reads"]
        is_err, text, _ = client.call("debug_mic", {"duration_ms": 250})
        try:
            mic = json.loads(text)
        except Exception:
            mic = {}
        wav_path = mic.get("path") or ""
        try:
            with open(wav_path, "rb") as fh:
                wav = fh.read()
        except OSError:
            wav = b""
        dev_stats = mic.get("device") or {}
        meas_stats = mic.get("measured") or {}
        check("debug_mic duration_ms=250 succeeds with JSON fields and "
              "matching device/measured peak/rms",
              not is_err and mic.get("samples") == 4000 and
              mic.get("duration_ms") == 250 and
              mic.get("sample_rate") == 16000 and mic.get("channels") == 1 and
              mic.get("bits") == 16 and mic.get("pcm_bytes") == 8000 and
              mic.get("size") == len(wav) == 8044 and
              dev_stats.get("peak") == meas_stats.get("peak") and
              isinstance(meas_stats.get("rms"), (int, float)) and
              abs(meas_stats["rms"] - dev_stats.get("rms", 10 ** 9)) <= 2.0 and
              bool(mic.get("pcm_sha256")) and bool(mic.get("wav_sha256")) and
              mic.get("pcm_sha256") == hashlib.sha256(wav[44:]).hexdigest() and
              mic.get("wav_sha256") == hashlib.sha256(wav).hexdigest() and
              (mic.get("done_line") or "").startswith("[MIC] done samples=4000") and
              received["mic_reads"] >= reads_before + 1,
              (text[:300], received["mic_reads"], reads_before))
        wav_fmt = struct.unpack("<IHHIIHH", wav[16:36]) if len(wav) >= 44 else ()
        wav_data_len = struct.unpack("<I", wav[40:44])[0] if len(wav) >= 44 else -1
        check("debug_mic WAV under temp cache: 44B RIFF/WAVE/fmt/data header, "
              "16000 Hz mono 16-bit, 44+8000 bytes",
              bool(wav_path) and
              os.path.dirname(os.path.abspath(wav_path)) == os.path.abspath(cache_dir) and
              os.path.basename(wav_path).startswith("mic-") and
              wav_path.endswith(".wav") and len(wav) == 44 + 250 * 16 * 2 and
              wav[:4] == b"RIFF" and struct.unpack("<I", wav[4:8])[0] == 36 + 8000 and
              wav[8:12] == b"WAVE" and wav[12:16] == b"fmt " and
              wav_fmt == (16, 1, 1, 16000, 32000, 2, 16) and
              wav[36:40] == b"data" and wav_data_len == 8000,
              (wav_path, len(wav), wav_fmt, wav_data_len))

        mic_state["mode"] = "err"
        reads_before = received["mic_reads"]
        is_err, text, _ = client.call("debug_mic", {"duration_ms": 250})
        check("debug_mic [MIC] err code=1 -> isError, no /api/debug/mic read",
              is_err and "[MIC] err code=1" in text and
              received["mic_reads"] == reads_before and client.proc.poll() is None,
              (text[:300], received["mic_reads"], reads_before))

        mic_state["mode"] = "samples_off"
        reads_before = received["mic_reads"]
        is_err, text, _ = client.call("debug_mic", {"duration_ms": 250})
        check("debug_mic done samples off by one -> isError, no download",
              is_err and received["mic_reads"] == reads_before and
              client.proc.poll() is None,
              (text[:300], received["mic_reads"], reads_before))
        mic_state["mode"] = "normal"

        cmds_before = mic_cmd_count()
        is_err, text, _ = client.call("debug_mic", {"duration_ms": 100})
        check("debug_mic rejects duration_ms=100 without sending cmd=mic",
              is_err and mic_cmd_count() == cmds_before, text[:200])

        mic_state["mode"] = "peak_off"
        wav_files_before = [n for n in os.listdir(cache_dir)
                            if n.startswith("mic-") and n.endswith(".wav")]
        is_err, text, _ = client.call("debug_mic", {"duration_ms": 250})
        check("debug_mic stats mismatch (done peak != PCM peak) -> isError, no WAV written",
              is_err and
              len([n for n in os.listdir(cache_dir)
                   if n.startswith("mic-") and n.endswith(".wav")]) == len(wav_files_before) and
              client.proc.poll() is None,
              text[:300])
        mic_state["mode"] = "normal"

        reads_before = received["mic_reads"]
        is_err, text, _ = client.call("debug_mic", {"duration_ms": 250})
        try:
            mic = json.loads(text)
        except Exception:
            mic = {}
        check("debug_mic valid capture still succeeds after error cases (server alive)",
              not is_err and mic.get("samples") == 4000 and
              bool(mic.get("path")) and os.path.isfile(mic.get("path") or "") and
              received["mic_reads"] >= reads_before + 1 and client.proc.poll() is None,
              text[:300])

        # --- doro/theme upload -----------------------------------------
        doro_blob = bytes(((i * 7 + 11) & 0xFF) for i in range(7000))
        doro_host = os.path.join(cache_dir, "DORO.BIN")
        with open(doro_host, "wb") as fh:
            fh.write(doro_blob)
        is_err, text, _ = client.call("debug_doro_upload", {})
        try:
            doro_res = json.loads(text)
        except Exception:
            doro_res = {}
        check("debug_doro_upload without path -> ok=false JSON (no request)",
              not is_err and doro_res.get("ok") is False and
              "path" in (doro_res.get("error") or ""), text[:300])

        is_err, text, _ = client.call("debug_doro_upload", {"path": doro_host})
        try:
            doro_res = json.loads(text)
        except Exception:
            doro_res = {}
        check("debug_doro_upload uploads DORO/DORO.BIN in <=3000B chunks, "
              "mkdir DORO, reloads and polls [DORO] loaded",
              not is_err and doro_res.get("ok") is True and
              doro_res.get("remote") == "DORO/DORO.BIN" and
              doro_res.get("bytes") == len(doro_blob) and
              doro_res.get("reloaded") is True and
              (doro_res.get("log") or "").startswith("[DORO] loaded bytes=7000") and
              received["fs_files"].get("DORO/DORO.BIN") == doro_blob and
              received["fs_mkdir"] == ["DORO"] and
              received["fs_chunk_sizes"] and
              max(received["fs_chunk_sizes"]) <= 3000, text[:300])

        cmds_before = len(received["cmd"])
        is_err, text, _ = client.call("debug_doro_upload",
                                      {"path": doro_host, "reload": False})
        try:
            doro_res = json.loads(text)
        except Exception:
            doro_res = {}
        check("debug_doro_upload second run ignores mkdir exists, "
              "reload=false sends no cmd",
              not is_err and doro_res.get("ok") is True and
              doro_res.get("reloaded") is False and
              received["fs_mkdir"] == ["DORO", "DORO"] and
              len(received["cmd"]) == cmds_before, text[:300])

        theme_text = "surface=#101010\nprimary=FFA6CF\n# comment\nbadline\n"
        is_err, text, _ = client.call("debug_theme_upload", {"text": theme_text})
        try:
            theme_res = json.loads(text)
        except Exception:
            theme_res = {}
        check("debug_theme_upload text uploads THEME.CFG, reloads and "
              "polls [THEME] loaded",
              not is_err and theme_res.get("ok") is True and
              theme_res.get("remote") == "THEME.CFG" and
              theme_res.get("bytes") == len(theme_text.encode("utf-8")) and
              theme_res.get("reloaded") is True and
              (theme_res.get("log") or "").startswith("[THEME] loaded bytes=") and
              received["fs_files"].get("THEME.CFG") == theme_text.encode("utf-8"),
              text[:300])

        is_err, text, _ = client.call("debug_theme_upload", {})
        try:
            theme_res = json.loads(text)
        except Exception:
            theme_res = {}
        check("debug_theme_upload without path/text -> ok=false JSON",
              not is_err and theme_res.get("ok") is False, text[:300])

        is_err, text, _ = client.call("debug_theme_upload",
                                      {"path": doro_host, "text": "x=1\n"})
        try:
            theme_res = json.loads(text)
        except Exception:
            theme_res = {}
        check("debug_theme_upload with both path and text -> ok=false JSON",
              not is_err and theme_res.get("ok") is False, text[:300])

        fs_write_state["fail_chunk"] = True
        aborts_before = received["fs_abort"]
        is_err, text, _ = client.call("debug_theme_upload",
                                      {"text": "surface=000000\n", "reload": False})
        fs_write_state["fail_chunk"] = False
        try:
            theme_res = json.loads(text)
        except Exception:
            theme_res = {}
        check("debug_theme_upload chunk failure aborts write, ok=false",
              not is_err and theme_res.get("ok") is False and
              received["fs_abort"] == aborts_before + 1, text[:300])

        is_err, text, _ = client.call("debug_cmd", {"cmd": "doro_reload"})
        check("debug_cmd accepts doro_reload (whitelist)",
              not is_err and "doro_reload" in text, text[:200])

        unknown_name = "no_such_tool_é"
        is_err, text, _ = client.call(unknown_name)
        check("unknown tool -> isError text (server alive)", is_err and unknown_name in text, text[:200])

        resp = client.request("bogus/method")
        check("unknown method -> JSON-RPC error -32601 (server alive)",
              (resp.get("error") or {}).get("code") == -32601, resp)
    except Exception as e:
        import traceback
        traceback.print_exc()
        FAILURES.append("exception: %r" % e)
    finally:
        if client is not None:
            client.close()
        stub.shutdown()
        stub.server_close()
        if cache_tmp is not None:
            cache_tmp.cleanup()

    print("=" * 60)
    if FAILURES:
        print("FAIL (%d): %s" % (len(FAILURES), "; ".join(FAILURES)))
        return 1
    print("PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
