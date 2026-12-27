#!/usr/bin/env python3
"""mirui-debug: stdio MCP server bridging an LLM to a mirui ESP32-S3 board.

Polling HTTP only, mirroring the device endpoints in src/drivers/wifi.rs
(file manager) and the /api/debug/* contract (Wave2). Stdlib only.

Transport: newline-delimited JSON-RPC 2.0 over stdin/stdout (MCP stdio).
All diagnostics go to stderr; stdout carries protocol frames only. Tool
failures are reported as isError text content and never kill the process.

Config (first match wins per field):
  env MIRUI_DEBUG_HOSTS (comma separated) / MIRUI_DEBUG_TOKEN
  > tools/mcp-debug/mcp.local.json {"hosts": [...], "token": "..."}
  > defaults hosts=["192.168.4.1"], token=""
"""

import base64
import binascii
import hashlib
import json
import os
import math
import struct
import sys
import re
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib

# Windows proxy hijack: a system/user HTTP proxy happily swallows requests
# to 192.168.* LAN addresses. Clear proxy env at startup and force an empty
# ProxyHandler so the board is always reached directly.
for _k in ("http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY",
           "all_proxy", "ALL_PROXY"):
    os.environ.pop(_k, None)
os.environ["no_proxy"] = "*"
os.environ["NO_PROXY"] = "*"

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
CACHE_DIR = os.path.join(SCRIPT_DIR, ".cache")
TIMEOUT_S = 6
LOGFILE_NAME = "DEBUG.LOG"
LOGFILE_CAP = 1024 * 1024
FS_CHUNK = 8192  # device /api/fs/read caps len at 8192
FS_WRITE_CHUNK = 3000  # device /api/fs/write/chunk bodies are capped (~3000 B)
DORO_REMOTE = "DORO/DORO.BIN"
THEME_REMOTE = "THEME.CFG"
DORO_MARKERS = ("[DORO] loaded", "[DORO] load failed")
THEME_MARKERS = ("[THEME] loaded", "[THEME] defaults", "[THEME] read failed")
MEMDUMP_NAME = "MEMDUMP.BIN"
MEMDUMP_CAP = 2 * 1024 * 1024  # internal SRAM total is ~450 KiB; cap download at 2 MiB
MEMDUMP_POLL_TIMEOUT_S = 90
MEMDUMP_DONE = "[MEMDUMP] done "
MEMDUMP_START = "[MEMDUMP] start "
MEMDUMP_ERR = "[MEMDUMP] err "
MEMDUMP_REGION_NAMES = ("dram_data", "dram_wifi", "dram_bss", "dram_noinit",
                        "cpu0_stack", "dram2", "dram_dcache")
MEMDUMP_DRAM_LO = 0x3FC88000
MEMDUMP_DRAM_HI = 0x3FCF0000
MEMDUMP_DCACHE_LO = 0x3FCF0000
MEMDUMP_DCACHE_HI = 0x3FD00000
_MEMDUMP_START_RE = re.compile(
    r"\[MEMDUMP\] start regions=(\d+) ms=(\d+) "
    r"dram2=0x([0-9a-fA-F]{8}),(\d+),(\d+) "
    r"dram_bss=0x([0-9a-fA-F]{8}),(\d+),(\d+) "
    r"dram_dcache=0x([0-9a-fA-F]{8}),(\d+),(\d+)")
_MEMDUMP_DONE_RE = re.compile(r"\[MEMDUMP\] done bytes=(\d+) errors=(\d+)")
MP3STAT_POLL_TIMEOUT_S = 10
MP3STAT_MARKER = "[MP3STAT] "
MP3STB_MARKER = "[MP3STB] "
MP3STB_GRACE_S = 2.0

SHOT_W = 360
SHOT_H = 360
SHOT_TOTAL = 259200  # 360*360*2 RGB565 bytes
SHOT_CHUNK = 8192  # device /api/debug/shot caps len at 8192
MIC_SAMPLE_RATE_HZ = 16000
MIC_SAMPLES_PER_MS = 16
MIC_DEFAULT_MS = 2000
MIC_MIN_MS = 250
MIC_MAX_MS = 5000
MIC_POLL_TIMEOUT_S = 20
MIC_CHUNK = 8192  # device /api/debug/mic caps len at 8192
_MIC_DONE_RE = re.compile(
    r"\[MIC\] done samples=(\d+) peak=(\d+) rms=(\d+) clipped=(\d+)")
_MIC_ERR_RE = re.compile(r"\[MIC\] err code=(\d+)")

SERVER_NAME = "mirui-debug"
SERVER_VERSION = "0.1"
DEFAULT_PROTOCOL = "2024-11-05"

DEBUG_CMDS = ("page", "mp3", "ap", "loglevel", "clearlog", "memdump", "diag",
              "mp3stat", "doro_reload", "theme_reload")


def log(*args):
    print("[mirui-debug]", *args, file=sys.stderr, flush=True)


# --------------------------------------------------------------------------
# Config
# --------------------------------------------------------------------------

def _normalize_host(h):
    h = str(h).strip()
    if not h:
        return None
    if not (h.startswith("http://") or h.startswith("https://")):
        h = "http://" + h
    return h.rstrip("/") or None


def load_config():
    hosts = None
    token = ""
    local_path = os.path.join(SCRIPT_DIR, "mcp.local.json")
    try:
        with open(local_path, "r", encoding="utf-8") as f:
            local = json.load(f)
        if isinstance(local, dict):
            raw = local.get("hosts")
            if isinstance(raw, list) and raw:
                hosts = [h for h in (_normalize_host(x) for x in raw) if h]
            tok = local.get("token", "")
            if isinstance(tok, str):
                token = tok
    except FileNotFoundError:
        pass
    except Exception as e:  # tolerate a broken local file, keep defaults
        log("ignoring unreadable mcp.local.json:", e)

    env_hosts = os.environ.get("MIRUI_DEBUG_HOSTS", "")
    if env_hosts.strip():
        hosts = [h for h in (_normalize_host(x) for x in env_hosts.split(",")) if h]
    if "MIRUI_DEBUG_TOKEN" in os.environ:
        token = os.environ["MIRUI_DEBUG_TOKEN"]

    if not hosts:
        hosts = ["http://192.168.4.1"]
    return hosts, token


# --------------------------------------------------------------------------
# Device HTTP client
# --------------------------------------------------------------------------

class DeviceError(Exception):
    pass


class Device:
    def __init__(self, hosts, token):
        self.hosts = hosts
        self.token = token
        self.good = 0  # index of last host that answered
        self._opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def _ordered(self):
        return [self.hosts[self.good]] + [h for i, h in enumerate(self.hosts) if i != self.good]

    def request(self, method, path, form=None, raw=None, content_type=None):
        """Return (status, headers, body_bytes). HTTP error statuses are
        returned (definitive answer, no failover); only transport-level
        failures fail over to the next host. Body is either `form`
        (urlencoded dict) or `raw` (bytes sent as-is with `content_type`,
        default application/octet-stream); pass at most one."""
        if form is not None and raw is not None:
            raise DeviceError("request: pass either form or raw, not both")
        data = None
        if form is not None:
            data = urllib.parse.urlencode(form).encode("utf-8")
        elif raw is not None:
            data = bytes(raw)
        last_err = None
        tried = []
        for base in self._ordered():
            url = base + path
            req = urllib.request.Request(url, data=data, method=method)
            if self.token:
                req.add_header("X-Token", self.token)
            if form is not None:
                req.add_header("Content-Type", "application/x-www-form-urlencoded")
            elif raw is not None:
                req.add_header("Content-Type",
                               content_type or "application/octet-stream")
            try:
                with self._opener.open(req, timeout=TIMEOUT_S) as resp:
                    body = resp.read()
                    self.good = self.hosts.index(base)
                    return resp.status, resp.headers, body
            except urllib.error.HTTPError as e:
                body = e.read() if e.fp is not None else b""
                self.good = self.hosts.index(base)
                return e.code, e.headers, body
            except Exception as e:  # URLError, timeout, reset, ...
                last_err = e
                tried.append("%s (%s)" % (base, e))
        raise DeviceError("all hosts unreachable: " + "; ".join(tried) +
                          ("; last: %r" % (last_err,))[:400])

    def get_json(self, path):
        status, _headers, body = self.request("GET", path)
        text = body.decode("utf-8", "replace")
        if status != 200:
            raise DeviceError("GET %s -> HTTP %d: %s" % (path, status, text[:200]))
        try:
            return json.loads(text)
        except Exception as e:
            raise DeviceError("GET %s -> invalid JSON (%s): %s" % (path, e, text[:200]))


# --------------------------------------------------------------------------
# Session state + tools
# --------------------------------------------------------------------------

class Session:
    def __init__(self, device):
        self.device = device
        self.last_seq = None  # cursor for debug_logs continuation


def _check_int_arg(name, value, lo=None, hi=None):
    if isinstance(value, bool) or not isinstance(value, int):
        raise DeviceError("argument %r must be an integer" % name)
    if lo is not None and value < lo:
        raise DeviceError("argument %r must be >= %d" % (name, lo))
    if hi is not None and value > hi:
        raise DeviceError("argument %r must be <= %d" % (name, hi))
    return value


def tool_status(sess, args):
    data = sess.device.get_json("/api/debug/status")
    if not isinstance(data, dict):
        raise DeviceError("status response is not a JSON object: %r" % (data,)[:200])
    return json.dumps(data, indent=2, ensure_ascii=False, sort_keys=True)


def _parse_log_page(body):
    """Parse GET /api/debug/log body. Returns (header_dict, [(seq, ts, text)])."""
    text = body.decode("utf-8", "replace")
    lines = text.splitlines()
    header = {}
    rows = []
    start = 0
    if lines and lines[0].startswith("#"):
        start = 1
        for tok in lines[0][1:].split():
            if "=" in tok:
                k, v = tok.split("=", 1)
                header[k.strip()] = v.strip()
    for line in lines[start:]:
        if not line.strip():
            continue
        parts = line.split(None, 2)
        if len(parts) < 3:
            continue
        try:
            seq = int(parts[0])
            ts = int(parts[1])
        except ValueError:
            continue
        rows.append((seq, ts, parts[2]))
    return header, rows


def tool_logs(sess, args):
    dev = sess.device
    max_lines = _check_int_arg("max_lines", args.get("max_lines", 200), 1, 1000)
    tag = args.get("tag")
    contains = args.get("contains")
    for nm, v in (("tag", tag), ("contains", contains)):
        if v is not None and not isinstance(v, str):
            raise DeviceError("argument %r must be a string" % nm)
    filtering = tag is not None or contains is not None

    if args.get("since") is not None:
        since = _check_int_arg("since", args["since"], 0)
    elif sess.last_seq is not None:
        since = sess.last_seq
    else:
        since = 0

    shown = []
    gap = False
    oldest = None
    head = None
    nxt = since
    cur = since
    # Without filters one page suffices (device honours max). With filters,
    # keep paging (200 raw lines at a time) until we fill max_lines matches,
    # reach head, or hit a sane page cap.
    for _page in range(20 if filtering else 1):
        page_max = 200 if filtering else max_lines
        path = "/api/debug/log?since=%d&max=%d" % (cur, page_max)
        status, _h, body = dev.request("GET", path)
        if status != 200:
            raise DeviceError("GET %s -> HTTP %d: %s" %
                              (path, status, body.decode("utf-8", "replace")[:200]))
        header, rows = _parse_log_page(body)
        try:
            nxt = int(header.get("next", cur))
        except ValueError:
            nxt = cur
        try:
            head = int(header["head"]) if "head" in header else None
        except ValueError:
            head = None
        page_gap = header.get("gap", "0") == "1"
        if page_gap and not gap:
            gap = True
            if rows:
                oldest = rows[0][0]
        for seq, ts, text in rows:
            if tag is not None and ("[" + tag + "]") not in text and tag not in text:
                continue
            if contains is not None and contains not in text:
                continue
            shown.append("%d %d %s" % (seq, ts, text))
            if len(shown) >= max_lines:
                break
        cur = nxt
        if not rows or len(shown) >= max_lines:
            break
        if head is not None and nxt >= head:
            break

    if gap and oldest is None:
        # No rows came back with the gap (e.g. since far in the past and the
        # device returned an empty page): ask status for the oldest seq.
        try:
            st = dev.get_json("/api/debug/status")
            if isinstance(st, dict) and isinstance(st.get("log_oldest_seq"), int):
                oldest = st["log_oldest_seq"]
        except Exception:
            pass

    # Cursor always advances to next: on gap we have already resumed from
    # the oldest available seq (oldest, reported below), so no line that
    # the device still holds is skipped or duplicated.
    sess.last_seq = nxt

    out = []
    if gap:
        out.append("WARNING gap=1: requested since=%d was overwritten/cleared; "
                   "resumed from oldest available seq=%s. Lines before that are lost."
                   % (since, oldest if oldest is not None else "?"))
    out.append("since=%d next=%d head=%s gap=%d lines=%d" %
               (since, nxt, head if head is not None else "?", 1 if gap else 0, len(shown)))
    if filtering:
        out.append("filter tag=%r contains=%r (client-side; cursor advanced past non-matches)"
                   % (tag, contains))
    out.extend(shown)
    return "\n".join(out)


def tool_cmd(sess, args):
    cmd = args.get("cmd")
    if cmd not in DEBUG_CMDS:
        raise DeviceError("invalid cmd %r; must be one of %s" %
                          (cmd, ", ".join(DEBUG_CMDS)))
    form = {"cmd": cmd}
    if args.get("arg") is not None:
        form["arg"] = str(_check_int_arg("arg", args["arg"]))
    status, _h, body = sess.device.request("POST", "/api/debug/cmd", form=form)
    text = body.decode("utf-8", "replace").strip()
    if status != 200:
        raise DeviceError("POST /api/debug/cmd cmd=%s -> HTTP %d: %s" % (cmd, status, text[:200]))
    return "cmd=%s arg=%s -> HTTP 200: %s" % (
        cmd, form.get("arg", "-"), text[:500] if text else "(empty body)")


def tool_restart(sess, args):
    if args.get("confirm") is not True:
        raise DeviceError("refused: debug_restart requires confirm=true; no request sent")
    force = args.get("force", False)
    if not isinstance(force, bool):
        raise DeviceError("argument 'force' must be a boolean")
    form = {"confirm": "1", "force": "1" if force else "0"}
    status, _h, body = sess.device.request("POST", "/api/debug/reboot", form=form)
    text = body.decode("utf-8", "replace").strip()
    if status == 409:
        raise DeviceError("reboot refused by device (HTTP 409): %s "
                          "(audio busy; retry with force=true if intended)" % (text[:200] or "busy_mp3"))
    if status != 200:
        raise DeviceError("POST /api/debug/reboot -> HTTP %d: %s" % (status, text[:200]))
    return "reboot requested (force=%s) -> HTTP 200: %s" % (force, text[:500] if text else "(empty body)")


def _fs_is_json_error(headers, body):
    ctype = ""
    try:
        ctype = headers.get("Content-Type", "") if headers is not None else ""
    except Exception:
        pass
    if "json" in ctype:
        return body.decode("utf-8", "replace")[:200]
    stripped = body.lstrip()
    if stripped.startswith(b"{") and b'"ok":false' in body[:64].replace(b" ", b""):
        return body.decode("utf-8", "replace")[:200]
    return None


def _download_logfile(sess):
    """Download DEBUG.LOG from SD root into the cache. Returns
    (cache_path, remote_size, truncated, reused)."""
    dev = sess.device
    lst = dev.get_json("/api/fs/list?path=")
    if not isinstance(lst, dict) or not lst.get("ok", False):
        raise DeviceError("/api/fs/list failed: %r" % (lst,)[:200])
    entry = None
    for item in lst.get("items", []) or []:
        if isinstance(item, dict) and str(item.get("name", "")).upper() == LOGFILE_NAME and not item.get("dir"):
            entry = item
            break
    if entry is None:
        raise DeviceError("%s not found on SD root" % LOGFILE_NAME)
    size = int(entry.get("size", 0))
    want = min(size, LOGFILE_CAP)
    truncated = size > LOGFILE_CAP

    os.makedirs(CACHE_DIR, exist_ok=True)
    cache_path = os.path.join(CACHE_DIR, LOGFILE_NAME)
    if os.path.isfile(cache_path) and os.path.getsize(cache_path) == want and not truncated:
        return cache_path, size, truncated, True

    chunks = []
    off = 0
    while off < want:
        n = min(FS_CHUNK, want - off)
        path = "/api/fs/read?path=%s&off=%d&len=%d" % (
            urllib.parse.quote(LOGFILE_NAME), off, n)
        status, headers, body = dev.request("GET", path)
        if status != 200:
            raise DeviceError("GET %s -> HTTP %d: %s" %
                              (path, status, body.decode("utf-8", "replace")[:200]))
        err = _fs_is_json_error(headers, body)
        if err is not None:
            raise DeviceError("GET %s -> file error: %s" % (path, err))
        if not body:
            break
        chunks.append(body)
        off += len(body)
    with open(cache_path, "wb") as f:
        for c in chunks:
            f.write(c)
    return cache_path, size, truncated, False


def tool_logfile_search(sess, args):
    keyword = args.get("keyword")
    if not isinstance(keyword, str) or not keyword:
        raise DeviceError("argument 'keyword' must be a non-empty string")
    context = _check_int_arg("context", args.get("context", 2), 0, 10)
    max_hits = _check_int_arg("max_hits", args.get("max_hits", 20), 1, 200)

    cache_path, size, truncated, reused = _download_logfile(sess)
    with open(cache_path, "r", encoding="utf-8", errors="replace") as f:
        lines = f.read().splitlines()

    needle = keyword.lower()
    hits = [i for i, ln in enumerate(lines) if needle in ln.lower()][:max_hits]

    out = ["%s size=%d downloaded=%d truncated=%s cache=%s (%s)" %
           (LOGFILE_NAME, size, min(size, LOGFILE_CAP), truncated,
            cache_path, "reused (size match)" if reused else "downloaded"),
           "keyword=%r hits=%d (showing %d, context=%d)" %
           (keyword, len(hits), len(hits), context)]
    if not hits:
        out.append("(no matches)")
        return "\n".join(out)

    ranges = []
    for i in hits:
        a, b = max(0, i - context), min(len(lines) - 1, i + context)
        if ranges and a <= ranges[-1][1] + 1:
            ranges[-1] = (ranges[-1][0], max(ranges[-1][1], b))
        else:
            ranges.append((a, b))
    hit_set = set(hits)
    for a, b in ranges:
        out.append("---")
        for i in range(a, b + 1):
            mark = ">>" if i in hit_set else "  "
            out.append("%s L%d: %s" % (mark, i + 1, lines[i]))
    return "\n".join(out)


def _structured_error(payload):
    return DeviceError(json.dumps(payload, ensure_ascii=False, sort_keys=True))


def _log_head_seq(sess):
    """Log seq to poll from for lines emitted after this moment."""
    dev = sess.device
    try:
        st = dev.get_json("/api/debug/status")
        if isinstance(st, dict):
            v = st.get("log_head_seq")
            if isinstance(v, int) and not isinstance(v, bool):
                return v
    except Exception:
        pass
    # Fallback: the /api/debug/log header carries head=/next=.
    try:
        since = sess.last_seq if isinstance(sess.last_seq, int) else 0
        path = "/api/debug/log?since=%d&max=1" % since
        status, _h, body = dev.request("GET", path)
        if status == 200:
            header, _rows = _parse_log_page(body)
            for key in ("head", "next"):
                if key in header:
                    return int(header[key])
    except Exception:
        pass
    raise DeviceError("cannot determine log head seq before memdump trigger "
                      "(status log_head_seq and /api/debug/log header unavailable)")


def _memdump_marker_text(text, marker):
    """Return text from an actual '<marker>' occurrence, or None."""
    idx = text.find(marker)
    return text[idx:].strip() if idx >= 0 else None


def _poll_memdump_done(sess, since, timeout_s):
    """Poll /api/debug/log from `since` until '[MEMDUMP] done '. Returns
    (start_line_text_or_None, done_line_text, cursor), retaining the start
    line seen across polls for this request. Transient poll failures are
    retried until the deadline; a '[MEMDUMP] err ' line fails fast.
    Validation DeviceErrors are raised by the caller after this returns,
    never inside (and so never retried by) this poll loop."""
    dev = sess.device
    cursor = since
    deadline = time.monotonic() + timeout_s
    recent = []
    last_err = None
    abort_line = None
    start_line = None
    while abort_line is None:
        try:
            path = "/api/debug/log?since=%d&max=200" % cursor
            status, _h, body = dev.request("GET", path)
            if status != 200:
                raise DeviceError("GET %s -> HTTP %d: %s" %
                                  (path, status, body.decode("utf-8", "replace")[:200]))
            header, rows = _parse_log_page(body)
            try:
                nxt = int(header.get("next", cursor))
            except (TypeError, ValueError):
                nxt = cursor
            if rows:
                nxt = max(nxt, rows[-1][0] + 1)
            cursor = nxt
            sess.last_seq = cursor
            last_err = None
            for _seq, _ts, text in rows:
                if "[MEMDUMP] " in text:
                    recent.append(text)
                    del recent[:-20]
                found = _memdump_marker_text(text, MEMDUMP_START)
                if found is not None:
                    start_line = found
                found = _memdump_marker_text(text, MEMDUMP_ERR)
                if found is not None:
                    abort_line = found
                    break
                found = _memdump_marker_text(text, MEMDUMP_DONE)
                if found is not None:
                    return start_line, found, cursor
        except DeviceError as e:
            last_err = str(e)
        except Exception as e:
            last_err = repr(e)
        if abort_line is not None:
            break
        if time.monotonic() >= deadline:
            break
        time.sleep(1.0)
    if abort_line is not None:
        raise _structured_error({
            "error": "memdump aborted on device", "stage": "poll",
            "since": since, "cursor": cursor, "line": abort_line,
            "start_line": start_line, "recent_lines": recent,
        })
    raise _structured_error({
        "error": "timeout waiting for %r" % MEMDUMP_DONE, "stage": "poll",
        "timeout_s": timeout_s, "since": since, "cursor": cursor,
        "last_error": last_err, "start_line": start_line,
        "recent_lines": recent,
    })


def _download_memdump(sess):
    """Download SD-root MEMDUMP.BIN via /api/fs/list + /api/fs/read (same
    path as DEBUG.LOG) into CACHE_DIR as memdump-<timestamp>.bin.
    Returns (path, remote_size)."""
    dev = sess.device
    lst = dev.get_json("/api/fs/list?path=")
    if not isinstance(lst, dict) or not lst.get("ok", False):
        raise DeviceError("/api/fs/list failed: %r" % (lst,)[:200])
    entry = None
    for item in lst.get("items", []) or []:
        if isinstance(item, dict) and str(item.get("name", "")).upper() == MEMDUMP_NAME and not item.get("dir"):
            entry = item
            break
    if entry is None:
        raise DeviceError("%s not found on SD root" % MEMDUMP_NAME)
    try:
        size = int(entry.get("size", 0))
    except (TypeError, ValueError):
        raise DeviceError("%s bad size in /api/fs/list entry: %r" % (MEMDUMP_NAME, entry.get("size")))
    if size <= 0:
        raise DeviceError("%s has size %d on SD root" % (MEMDUMP_NAME, size))
    if size > MEMDUMP_CAP:
        raise _structured_error({
            "error": "%s size exceeds download cap" % MEMDUMP_NAME, "stage": "download",
            "size": size, "cap": MEMDUMP_CAP,
        })
    os.makedirs(CACHE_DIR, exist_ok=True)
    stamp = time.strftime("%Y%m%d-%H%M%S", time.localtime())
    dest = os.path.join(CACHE_DIR, "memdump-%s.bin" % stamp)
    suffix = 1
    while os.path.exists(dest):
        dest = os.path.join(CACHE_DIR, "memdump-%s-%d.bin" % (stamp, suffix))
        suffix += 1
    written = 0
    with open(dest, "wb") as f:
        while written < size:
            n = min(FS_CHUNK, size - written)
            path = "/api/fs/read?path=%s&off=%d&len=%d" % (
                urllib.parse.quote(MEMDUMP_NAME), written, n)
            status, headers, body = dev.request("GET", path)
            if status != 200:
                raise DeviceError("GET %s -> HTTP %d: %s" %
                                  (path, status, body.decode("utf-8", "replace")[:200]))
            err = _fs_is_json_error(headers, body)
            if err is not None:
                raise DeviceError("GET %s -> file error: %s" % (path, err))
            if not body:
                raise DeviceError("GET %s -> empty chunk at off=%d of %d bytes (saved %s)" %
                                  (path, written, size, dest))
            f.write(body)
            written += len(body)
    if written != size:
        raise DeviceError("downloaded %d of %d bytes of %s (saved %s)" % (written, size, MEMDUMP_NAME, dest))
    return dest, size


def _fnv1a32(data):
    h = 0x811C9DC5
    for b in data:
        h ^= b
        h = (h * 0x01000193) & 0xFFFFFFFF
    return h


def _parse_memdump_start(start_line):
    """Parse '[MEMDUMP] start regions=7 ms=<u32> dram2=<addr>,<len>,<free>
    dram_bss=<addr>,<len>,<free> dram_dcache=<addr>,<len>,<free>' (fullmatch).
    Returns (uptime_ms, heaps) with heaps keyed dram2/dram_bss/dram_dcache ->
    int addr/len/free. Missing/malformed metadata is a legacy/incomplete
    dump: reject it."""
    if start_line is None:
        raise _structured_error({
            "error": "memdump missing [MEMDUMP] start metadata "
                     "(legacy/incomplete firmware dump)", "stage": "validate"})
    m = _MEMDUMP_START_RE.fullmatch(start_line.strip())
    if m is None:
        raise _structured_error({
            "error": "malformed [MEMDUMP] start line", "stage": "validate",
            "start_line": start_line[:200]})
    regions, ms, d2a, d2l, d2f, ba, bl, bf, dca, dcl, dcf = m.groups()
    if int(regions) != len(MEMDUMP_REGION_NAMES):
        raise _structured_error({
            "error": "memdump start regions=%s, expected %d" %
                     (regions, len(MEMDUMP_REGION_NAMES)),
            "stage": "validate", "start_line": start_line[:200]})
    heaps = {
        "dram2": {"addr": int(d2a, 16), "len": int(d2l), "free": int(d2f)},
        "dram_bss": {"addr": int(ba, 16), "len": int(bl), "free": int(bf)},
        "dram_dcache": {"addr": int(dca, 16), "len": int(dcl), "free": int(dcf)},
    }
    return int(ms), heaps


def _parse_memdump_done(done_line):
    """Parse '[MEMDUMP] done bytes=<n> errors=<n>' (fullmatch). Returns
    (bytes, errors). Malformed completion is rejected by the caller."""
    m = _MEMDUMP_DONE_RE.fullmatch((done_line or "").strip())
    if m is None:
        raise _structured_error({
            "error": "malformed [MEMDUMP] done line", "stage": "validate",
            "done_line": (done_line or "")[:200]})
    return int(m.group(1)), int(m.group(2))


def _parse_memdump(data, path, heaps=None, expected_uptime_ms=None):
    """Parse/validate the MEMDUMP.BIN v1 contract. Returns a dict with
    uptime_ms, image_start, image_end, heaps and
    regions[{name,addr,len,fnv_ok}] (fnv_ok is True for every region on
    success; a bad FNV fails instead of returning success). Validates the
    live 7-region schema and all three logged heap intervals against it.
    Arena sizes/addresses are never hardcoded here: they come from the
    start line, and only the ESP32-S3 DRAM and reclaimed D-cache physical
    spans are fixed."""
    def fail(msg, **extra):
        payload = {"error": msg, "stage": "parse", "path": path, "size": len(data)}
        payload.update(extra)
        raise _structured_error(payload)
    if len(data) < 20:
        fail("memdump too short for 20B header")
    magic, version, region_count, uptime_ms, image_start, image_end = struct.unpack_from("<4sHHIII", data, 0)
    if magic != b"MDMP":
        fail("bad memdump magic")
    if version != 1:
        fail("unsupported memdump version %d" % version)
    if region_count != len(MEMDUMP_REGION_NAMES):
        fail("memdump region count %d, expected %d" %
             (region_count, len(MEMDUMP_REGION_NAMES)), region_count=region_count)
    header_len = 20 + region_count * 20
    if len(data) < header_len:
        fail("memdump truncated in region table", region_count=region_count, header_len=header_len)
    metas = []
    for i, name in enumerate(MEMDUMP_REGION_NAMES):
        addr, length, raw_name = struct.unpack_from("<II12s", data, 20 + i * 20)
        if raw_name != name.encode("ascii").ljust(12, b"\x00"):
            fail("memdump region table entry %d is not %r" % (i, name),
                 index=i, expected=name)
        metas.append((name, addr, length))
    for name, addr, length in metas:
        if name != "dram_noinit" and length == 0:
            fail("memdump region %r is empty" % name, name=name, addr=addr, len=length)
        if name == "dram_dcache":
            lo, hi, kind = MEMDUMP_DCACHE_LO, MEMDUMP_DCACHE_HI, "D-cache SRAM"
        else:
            lo, hi, kind = MEMDUMP_DRAM_LO, MEMDUMP_DRAM_HI, "DRAM"
        if addr < lo or addr + length > hi:
            fail("memdump region %r [%#x, %#x) outside ESP32-S3 %s "
                 "[%#x, %#x)" % (name, addr, addr + length, kind, lo, hi),
                 name=name, addr=addr, len=length)
    for i in range(1, 5):
        prev_end = metas[i - 1][1] + metas[i - 1][2]
        if metas[i][1] != prev_end:
            fail("memdump first five regions not contiguous at %r: "
                 "addr %#x != previous end %#x" % (metas[i][0], metas[i][1], prev_end),
                 name=metas[i][0], addr=metas[i][1], len=metas[i][2])
    first_five_end = metas[4][1] + metas[4][2]
    if metas[5][1] < first_five_end:
        fail("memdump dram2 [%#x, %#x) overlaps first five regions ending %#x" %
             (metas[5][1], metas[5][1] + metas[5][2], first_five_end),
             name="dram2", addr=metas[5][1], len=metas[5][2])
    first_six_end = max(first_five_end, metas[5][1] + metas[5][2])
    if metas[6][1] < first_six_end:
        fail("memdump dram_dcache [%#x, %#x) overlaps first six regions ending %#x" %
             (metas[6][1], metas[6][1] + metas[6][2], first_six_end),
             name="dram_dcache", addr=metas[6][1], len=metas[6][2])
    if heaps is None:
        fail("memdump missing logged heap metadata (legacy/incomplete dump)")
    clean_heaps = {}
    for key in ("dram2", "dram_bss", "dram_dcache"):
        h = heaps.get(key) if isinstance(heaps, dict) else None
        if not isinstance(h, dict):
            fail("memdump missing logged %s heap triplet" % key, heap=key)
        try:
            hv = {"addr": int(h["addr"]), "len": int(h["len"]), "free": int(h["free"])}
        except (KeyError, TypeError, ValueError):
            fail("memdump bad logged %s heap triplet" % key, heap=key)
        if hv["len"] <= 0 or not 0 <= hv["free"] <= hv["len"]:
            fail("memdump logged %s heap len/free out of range: %r" % (key, hv),
                 heap=key, **hv)
        clean_heaps[key] = hv
    if clean_heaps["dram2"]["addr"] != metas[5][1] or clean_heaps["dram2"]["len"] != metas[5][2]:
        fail("memdump logged dram2 heap %r does not exactly match dram2 region "
             "[%#x, +%d)" % (clean_heaps["dram2"], metas[5][1], metas[5][2]),
             heap="dram2", **clean_heaps["dram2"])
    if (clean_heaps["dram_dcache"]["addr"] != metas[6][1]
            or clean_heaps["dram_dcache"]["len"] != metas[6][2]):
        fail("memdump logged dram_dcache heap %r does not exactly match "
             "dram_dcache region [%#x, +%d)" %
             (clean_heaps["dram_dcache"], metas[6][1], metas[6][2]),
             heap="dram_dcache", **clean_heaps["dram_dcache"])
    bss_addr, bss_len = metas[2][1], metas[2][2]
    hb = clean_heaps["dram_bss"]
    if hb["addr"] < bss_addr or hb["addr"] + hb["len"] > bss_addr + bss_len:
        fail("memdump logged dram_bss heap [%#x, +%d) not contained in "
             "dram_bss region [%#x, +%d)" % (hb["addr"], hb["len"], bss_addr, bss_len),
             heap="dram_bss", **hb)
    if expected_uptime_ms is not None and uptime_ms != expected_uptime_ms:
        fail("memdump header uptime_ms %d != start ms %d" %
             (uptime_ms, expected_uptime_ms),
             uptime_ms=uptime_ms, start_ms=expected_uptime_ms)
    regions = []
    view = memoryview(data)
    off = header_len
    for name, addr, length in metas:
        if off + length + 4 > len(data):
            fail("memdump truncated in region %r" % name, name=name, addr=addr, len=length,
                 regions=regions)
        (stored,) = struct.unpack_from("<I", data, off + length)
        if _fnv1a32(view[off:off + length]) != stored:
            fail("memdump FNV-1a32 mismatch in region %r" % name,
                 name=name, addr=addr, len=length, regions=regions)
        regions.append({"name": name, "addr": addr, "len": length, "fnv_ok": True})
        off += length + 4
    if off != len(data):
        fail("memdump size mismatch: regions end at %d, file has %d bytes" % (off, len(data)),
             regions=regions)
    return {"uptime_ms": uptime_ms, "image_start": image_start,
            "image_end": image_end, "heaps": clean_heaps, "regions": regions}


def tool_memdump(sess, args):
    timeout_s = _check_int_arg("timeout_s", args.get("timeout_s", MEMDUMP_POLL_TIMEOUT_S), 1, 300)
    since = _log_head_seq(sess)
    # Trigger over the same mailbox channel as debug_cmd.
    form = {"cmd": "memdump"}
    status, _h, body = sess.device.request("POST", "/api/debug/cmd", form=form)
    text = body.decode("utf-8", "replace").strip()
    body_obj = None
    if text.startswith("{"):
        try:
            body_obj = json.loads(text)
        except Exception:
            body_obj = None
    low = text.lower()
    refused = (status != 200 or (isinstance(body_obj, dict) and body_obj.get("ok") is False)
               or low.startswith(("busy", "refused", "error")))
    if refused:
        raise _structured_error({
            "error": "memdump trigger refused by device", "stage": "trigger",
            "cmd": "memdump", "http_status": status, "since": since,
            "response": text[:500],
        })
    start_line, done_line, _cursor = _poll_memdump_done(sess, since, timeout_s)
    # Reject failed runs before reading a possibly stale file from the card.
    done_bytes, done_errors = _parse_memdump_done(done_line)
    if done_errors != 0:
        raise _structured_error({
            "error": "memdump device reported errors=%d" % done_errors,
            "stage": "validate", "done_line": done_line[:200],
            "bytes": done_bytes, "errors": done_errors})
    start_ms, heaps = _parse_memdump_start(start_line)
    path, size = _download_memdump(sess)
    if done_bytes != size:
        raise _structured_error({
            "error": "memdump done bytes=%d != downloaded size=%d" %
                     (done_bytes, size),
            "stage": "validate", "path": path, "size": size,
            "done_line": done_line[:200], "start_line": (start_line or "")[:200]})
    with open(path, "rb") as f:
        data = f.read()
    parsed = _parse_memdump(data, path, heaps=heaps, expected_uptime_ms=start_ms)
    return json.dumps({
        "path": path,
        "size": size,
        "sha256": hashlib.sha256(data).hexdigest(),
        "uptime_ms": parsed["uptime_ms"],
        "image_start": parsed["image_start"],
        "image_end": parsed["image_end"],
        "heaps": parsed["heaps"],
        "regions": parsed["regions"],
        "done_line": done_line,
    }, indent=2, ensure_ascii=False, sort_keys=True)


def _poll_mic_done(sess, since, timeout_s):
    """Poll /api/debug/log from `since` until '[MIC] done ...'. Returns
    (stats_dict, done_line_text, cursor). A '[MIC] err code=' line fails
    fast with a structured poll-stage error; transient poll failures are
    retried until the deadline. Sample-count validation is raised by the
    caller after this returns, never inside (and so never retried by)
    this poll loop."""
    dev = sess.device
    cursor = since
    deadline = time.monotonic() + timeout_s
    recent = []
    last_err = None
    abort_line = None
    abort_code = None
    while abort_line is None:
        try:
            path = "/api/debug/log?since=%d&max=200" % cursor
            status, _h, body = dev.request("GET", path)
            if status != 200:
                raise DeviceError("GET %s -> HTTP %d: %s" %
                                  (path, status, body.decode("utf-8", "replace")[:200]))
            header, rows = _parse_log_page(body)
            try:
                nxt = int(header.get("next", cursor))
            except (TypeError, ValueError):
                nxt = cursor
            if rows:
                nxt = max(nxt, rows[-1][0] + 1)
            cursor = nxt
            sess.last_seq = cursor
            last_err = None
            for _seq, _ts, text in rows:
                if "[MIC] " in text:
                    recent.append(text)
                    del recent[:-20]
                m_err = _MIC_ERR_RE.search(text)
                if m_err is not None:
                    abort_line = text[m_err.start():].strip()
                    abort_code = int(m_err.group(1))
                    break
                idx = text.find("[MIC] done")
                if idx >= 0:
                    done_line = text[idx:].strip()
                    m = _MIC_DONE_RE.fullmatch(done_line)
                    if m is not None:
                        stats = {"samples": int(m.group(1)),
                                 "peak": int(m.group(2)),
                                 "rms": int(m.group(3)),
                                 "clipped": int(m.group(4))}
                        return stats, done_line, cursor
        except DeviceError as e:
            last_err = str(e)
        except Exception as e:
            last_err = repr(e)
        if abort_line is not None:
            break
        if time.monotonic() >= deadline:
            break
        time.sleep(0.2)
    if abort_line is not None:
        raise _structured_error({
            "error": "mic capture aborted on device", "stage": "poll",
            "since": since, "cursor": cursor, "line": abort_line,
            "code": abort_code, "recent_lines": recent,
        })
    raise _structured_error({
        "error": "timeout waiting for '[MIC] done'", "stage": "poll",
        "timeout_s": timeout_s, "since": since, "cursor": cursor,
        "last_error": last_err, "recent_lines": recent,
    })


def _download_mic_pcm(sess, expected_bytes):
    """Download the completed capture via /api/debug/mic in <=8192B
    chunks. Returns the raw little-endian s16 PCM bytes; every failure
    is a structured download-stage DeviceError."""
    dev = sess.device
    data = bytearray()
    off = 0
    while off < expected_bytes:
        want = min(MIC_CHUNK, expected_bytes - off)
        path = "/api/debug/mic?off=%d&len=%d" % (off, want)
        status, headers, body = dev.request("GET", path)
        if status != 200:
            raise _structured_error({
                "error": "mic download failed", "stage": "download",
                "http_status": status, "off": off, "requested": want,
                "expected_bytes": expected_bytes,
                "response": body.decode("utf-8", "replace")[:200]})
        total_hdr = _shot_header(headers, "X-Mic-Total")
        if total_hdr is not None:
            try:
                total = int(total_hdr)
            except (TypeError, ValueError):
                raise _structured_error({
                    "error": "mic download bad X-Mic-Total header",
                    "stage": "download", "off": off, "requested": want,
                    "expected_bytes": expected_bytes,
                    "x_mic_total": str(total_hdr)[:200]})
            if total != expected_bytes:
                raise _structured_error({
                    "error": "mic download X-Mic-Total mismatch",
                    "stage": "download", "off": off, "requested": want,
                    "expected_bytes": expected_bytes, "x_mic_total": total})
        if not body:
            raise _structured_error({
                "error": "mic download empty chunk before expected end",
                "stage": "download", "off": off, "requested": want,
                "expected_bytes": expected_bytes})
        if len(body) > want:
            raise _structured_error({
                "error": "mic download body longer than requested",
                "stage": "download", "off": off, "requested": want,
                "expected_bytes": expected_bytes, "got": len(body)})
        data.extend(body)
        off += len(body)
    if len(data) != expected_bytes:
        raise _structured_error({
            "error": "mic download length mismatch", "stage": "download",
            "expected_bytes": expected_bytes, "got": len(data)})
    return bytes(data)


def _analyze_mic_pcm(pcm):
    """Host stats over raw little-endian s16 samples: peak, float RMS,
    DC offset, nonzero ratio and near-rail sample count."""
    n = len(pcm) // 2
    peak = 0
    sum_sq = 0
    sum_s = 0
    nonzero = 0
    rail = 0
    if n:
        for s in struct.unpack("<%dh" % n, pcm[:n * 2]):
            a = s if s >= 0 else -s
            if a > peak:
                peak = a
            sum_sq += s * s
            sum_s += s
            if s != 0:
                nonzero += 1
            if a >= 32767:
                rail += 1
    rms = math.sqrt(sum_sq / n) if n else 0.0
    dc = (sum_s / n) if n else 0.0
    ratio = (nonzero / n) if n else 0.0
    return {"peak": peak, "rms": rms, "dc": dc,
            "nonzero_ratio": ratio, "rail_samples": rail}


def _mic_wav_bytes(pcm):
    """Standard 44-byte PCM WAV header (mono, 16-bit LE, 16000 Hz)
    followed by the raw PCM data."""
    header = struct.pack(
        "<4sI4s4sIHHIIHH4sI",
        b"RIFF", 36 + len(pcm), b"WAVE",
        b"fmt ", 16, 1, 1, MIC_SAMPLE_RATE_HZ, MIC_SAMPLE_RATE_HZ * 2, 2, 16,
        b"data", len(pcm))
    return header + pcm


def tool_mic(sess, args):
    duration_ms = _check_int_arg("duration_ms", args.get("duration_ms", MIC_DEFAULT_MS),
                                 MIC_MIN_MS, MIC_MAX_MS)
    since = _log_head_seq(sess)
    # Trigger over the same mailbox channel as debug_cmd/debug_memdump.
    form = {"cmd": "mic", "arg": str(duration_ms)}
    status, _h, body = sess.device.request("POST", "/api/debug/cmd", form=form)
    text = body.decode("utf-8", "replace").strip()
    body_obj = None
    if text.startswith("{"):
        try:
            body_obj = json.loads(text)
        except Exception:
            body_obj = None
    low = text.lower()
    refused = (status != 200 or (isinstance(body_obj, dict) and body_obj.get("ok") is False)
               or low.startswith(("busy", "refused", "error")))
    if refused:
        raise _structured_error({
            "error": "mic trigger refused by device", "stage": "trigger",
            "cmd": "mic", "duration_ms": duration_ms, "http_status": status,
            "since": since, "response": text[:500],
        })
    stats, done_line, _cursor = _poll_mic_done(sess, since, MIC_POLL_TIMEOUT_S)
    expected_samples = duration_ms * MIC_SAMPLES_PER_MS
    if stats["samples"] != expected_samples:
        raise _structured_error({
            "error": "mic done samples=%d != expected %d for duration_ms=%d" %
                     (stats["samples"], expected_samples, duration_ms),
            "stage": "validate", "duration_ms": duration_ms,
            "expected_samples": expected_samples,
            "device": {"peak": stats["peak"], "rms": stats["rms"],
                       "clipped": stats["clipped"]},
            "done_line": done_line[:200]})
    expected_bytes = expected_samples * 2
    pcm = _download_mic_pcm(sess, expected_bytes)
    measured = _analyze_mic_pcm(pcm)
    measured_out = {"peak": measured["peak"],
                    "rms": round(measured["rms"], 2),
                    "dc": round(measured["dc"], 2),
                    "nonzero_ratio": round(measured["nonzero_ratio"], 4),
                    "rail_samples": measured["rail_samples"]}
    if measured["peak"] != stats["peak"] or abs(measured["rms"] - stats["rms"]) > 2.0:
        raise _structured_error({
            "error": "mic stats mismatch: host peak/rms != device peak/rms",
            "stage": "verify", "duration_ms": duration_ms,
            "device": {"peak": stats["peak"], "rms": stats["rms"],
                       "clipped": stats["clipped"]},
            "measured": measured_out, "done_line": done_line[:200]})
    wav = _mic_wav_bytes(pcm)
    os.makedirs(CACHE_DIR, exist_ok=True)
    stamp = time.strftime("%Y%m%d-%H%M%S", time.localtime())
    dest = os.path.join(CACHE_DIR, "mic-%s.wav" % stamp)
    suffix = 1
    while os.path.exists(dest):
        dest = os.path.join(CACHE_DIR, "mic-%s-%d.wav" % (stamp, suffix))
        suffix += 1
    with open(dest, "wb") as f:
        f.write(wav)
    return json.dumps({
        "path": dest,
        "size": len(wav),
        "pcm_bytes": len(pcm),
        "samples": stats["samples"],
        "duration_ms": duration_ms,
        "sample_rate": MIC_SAMPLE_RATE_HZ,
        "channels": 1,
        "bits": 16,
        "device": {"peak": stats["peak"], "rms": stats["rms"],
                   "clipped": stats["clipped"]},
        "measured": measured_out,
        "pcm_sha256": hashlib.sha256(pcm).hexdigest(),
        "wav_sha256": hashlib.sha256(wav).hexdigest(),
        "done_line": done_line,
    }, indent=2, ensure_ascii=False, sort_keys=True)


def _parse_mp3stat_line(raw):
    """Parse '[MP3STAT] k=v ...' into {k: int}; non-k=v/non-int tokens skipped."""
    fields = {}
    for tok in raw.split():
        if "=" not in tok:
            continue
        k, v = tok.split("=", 1)
        k = k.strip()
        if not k:
            continue
        try:
            fields[k] = int(v)
        except ValueError:
            continue
    return fields


def _poll_mp3stat_line(sess, since, timeout_s):
    """Poll /api/debug/log from `since` until an '[MP3STAT] ' line appears,
    then briefly keep polling for the following '[MP3STB] ' line (same
    overall deadline, capped at MP3STB_GRACE_S after the STAT line).
    Returns (stat_text, stb_text_or_None), or None if no STAT line arrives
    before the deadline. Transient poll failures are retried until the
    deadline (mirrors _poll_memdump_done)."""
    dev = sess.device
    cursor = since
    deadline = time.monotonic() + timeout_s
    stat_raw = None
    stb_deadline = deadline
    while True:
        try:
            path = "/api/debug/log?since=%d&max=200" % cursor
            status, _h, body = dev.request("GET", path)
            if status != 200:
                raise DeviceError("GET %s -> HTTP %d: %s" %
                                  (path, status, body.decode("utf-8", "replace")[:200]))
            header, rows = _parse_log_page(body)
            try:
                nxt = int(header.get("next", cursor))
            except (TypeError, ValueError):
                nxt = cursor
            if rows:
                nxt = max(nxt, rows[-1][0] + 1)
            cursor = nxt
            sess.last_seq = cursor
            for _seq, _ts, text in rows:
                if stat_raw is None:
                    found = _memdump_marker_text(text, MP3STAT_MARKER)
                    if found is not None:
                        stat_raw = found
                        stb_deadline = min(deadline,
                                           time.monotonic() + MP3STB_GRACE_S)
                    continue
                found_b = _memdump_marker_text(text, MP3STB_MARKER)
                if found_b is not None:
                    return (stat_raw, found_b)
        except Exception:
            pass  # retry until the deadline; caller reports the timeout
        now = time.monotonic()
        if stat_raw is not None:
            if now >= stb_deadline:
                return (stat_raw, None)
        elif now >= deadline:
            return None
        time.sleep(0.5)


def _mp3stat_fail(reason):
    return json.dumps({"ok": False, "error": str(reason)},
                      ensure_ascii=False, sort_keys=True)


def tool_mp3stat(sess, args):
    """Trigger cmd=mp3stat and poll the log for '[MP3STAT] ...' counters.

    Never raises: arg/submit/poll/parse failures return
    {"ok": false, "error": ...} JSON text; success returns
    {"ok": true, "raw": <STAT line, plus "\\n" + STB line when present>,
    <each k=v field as int>}."""
    try:
        timeout_s = _check_int_arg(
            "timeout_s", args.get("timeout_s", MP3STAT_POLL_TIMEOUT_S), 1, 120)
    except Exception as e:
        return _mp3stat_fail(e)
    try:
        since = _log_head_seq(sess)
    except Exception as e:
        return _mp3stat_fail(
            "cannot determine log head seq before mp3stat trigger: %s" % e)
    try:
        form = {"cmd": "mp3stat"}
        status, _h, body = sess.device.request(
            "POST", "/api/debug/cmd", form=form)
    except Exception as e:
        return _mp3stat_fail("mp3stat submit failed: %s" % e)
    text = body.decode("utf-8", "replace").strip()
    body_obj = None
    if text.startswith("{"):
        try:
            body_obj = json.loads(text)
        except Exception:
            body_obj = None
    low = text.lower()
    refused = (status != 200 or (isinstance(body_obj, dict) and body_obj.get("ok") is False)
               or low.startswith(("busy", "refused", "error")))
    if refused:
        return _mp3stat_fail(
            "mp3stat trigger refused by device (HTTP %d): %s" % (status, text[:500]))
    polled = _poll_mp3stat_line(sess, since, timeout_s)
    if polled is None:
        return _mp3stat_fail(
            "timeout waiting for '[MP3STAT] ' log line after %ds (since=%d)"
            % (timeout_s, since))
    raw, raw_b = polled
    fields = _parse_mp3stat_line(raw)
    if raw_b:
        fields.update(_parse_mp3stat_line(raw_b))
    if not fields:
        return _mp3stat_fail(
            "could not parse any integer k=v fields from MP3STAT line: %s" % raw[:200])
    result = {"ok": True, "raw": raw if raw_b is None else raw + "\n" + raw_b}
    result.update(fields)
    return json.dumps(result, ensure_ascii=False, sort_keys=True)

# --------------------------------------------------------------------------
# FS upload (Doro pack / theme config) + reload confirmation
# --------------------------------------------------------------------------

def _fs_json(sess, path, form=None, raw=None, content_type=None):
    """POST a /api/fs/* endpoint and require a JSON {"ok":true} reply.
    The device answers HTTP 200 with {"ok":false,"error":...} for FS
    failures, so the JSON body is the real status."""
    status, _h, body = sess.device.request(
        "POST", path, form=form, raw=raw, content_type=content_type)
    text = body.decode("utf-8", "replace").strip()
    obj = None
    if text:
        try:
            obj = json.loads(text)
        except Exception:
            obj = None
    if status != 200 or not isinstance(obj, dict) or obj.get("ok") is not True:
        raise DeviceError("POST %s -> HTTP %d: %s" %
                          (path, status, text[:200] or "(empty body)"))
    return obj


def _fs_mkdir(sess, path):
    """mkdir ignoring an already-existing directory (error "exists")."""
    try:
        _fs_json(sess, "/api/fs/mkdir", form={"path": path})
    except DeviceError as e:
        if "exists" not in str(e):
            raise


def _fs_upload(sess, remote, data, mkdir_parent=None):
    """Upload `data` to SD `remote` via write/begin + <=3000 B raw chunks
    + write/finish; aborts the in-progress write on any failure."""
    if mkdir_parent:
        _fs_mkdir(sess, mkdir_parent)
    _fs_json(sess, "/api/fs/write/begin", form={"path": remote})
    try:
        for off in range(0, len(data), FS_WRITE_CHUNK):
            _fs_json(sess, "/api/fs/write/chunk",
                     raw=data[off:off + FS_WRITE_CHUNK],
                     content_type="application/octet-stream")
        _fs_json(sess, "/api/fs/write/finish", form={})
    except Exception:
        try:
            _fs_json(sess, "/api/fs/write/abort", form={})
        except Exception:
            pass
        raise


def _poll_log_marker(sess, since, timeout_s, markers):
    """Poll /api/debug/log from `since` until a line containing any marker
    appears; return the matched text (from the marker on), or None on
    timeout. Transient poll failures are retried until the deadline."""
    dev = sess.device
    cursor = since
    deadline = time.monotonic() + timeout_s
    while True:
        try:
            path = "/api/debug/log?since=%d&max=200" % cursor
            status, _h, body = dev.request("GET", path)
            if status != 200:
                raise DeviceError("GET %s -> HTTP %d: %s" %
                                  (path, status,
                                   body.decode("utf-8", "replace")[:200]))
            header, rows = _parse_log_page(body)
            try:
                nxt = int(header.get("next", cursor))
            except (TypeError, ValueError):
                nxt = cursor
            if rows:
                nxt = max(nxt, rows[-1][0] + 1)
            cursor = nxt
            sess.last_seq = cursor
            for _seq, _ts, text in rows:
                for marker in markers:
                    found = _memdump_marker_text(text, marker)
                    if found is not None:
                        return found
        except Exception:
            pass  # retry until the deadline; caller reports the timeout
        if time.monotonic() >= deadline:
            return None
        time.sleep(0.5)


def _upload_result(remote, nbytes):
    return {"ok": False, "remote": remote, "bytes": nbytes,
            "reloaded": False, "log": None}


def _upload_fail(remote, reason, nbytes=0):
    result = _upload_result(remote, nbytes)
    result["error"] = str(reason)
    return json.dumps(result, ensure_ascii=False, sort_keys=True)


def _check_bool_arg(name, value, default):
    if value is None:
        return default
    if not isinstance(value, bool):
        raise DeviceError("argument %r must be a boolean" % name)
    return value


def _upload_tool(sess, remote, data, mkdir_parent, cmd, markers,
                 reload_enabled, timeout_s):
    """Shared upload flow. Returns JSON {ok, remote, bytes, reloaded,
    log[, error]}; never raises. `ok` means the upload itself succeeded;
    when reload is requested, `reloaded`/`log` report the confirmed
    device-side reload line (which may itself be a failure line, e.g.
    '[DORO] load failed ...'), and `error` explains an unconfirmed reload."""
    result = _upload_result(remote, len(data))
    try:
        _fs_upload(sess, remote, data, mkdir_parent=mkdir_parent)
    except Exception as e:
        result["error"] = "upload to %s failed: %s" % (remote, e)
        return json.dumps(result, ensure_ascii=False, sort_keys=True)
    result["ok"] = True
    if not reload_enabled:
        return json.dumps(result, ensure_ascii=False, sort_keys=True)
    try:
        since = _log_head_seq(sess)
    except Exception as e:
        result["error"] = ("cannot determine log head seq before %s "
                           "trigger: %s" % (cmd, e))
        return json.dumps(result, ensure_ascii=False, sort_keys=True)
    try:
        status, _h, body = sess.device.request(
            "POST", "/api/debug/cmd", form={"cmd": cmd})
    except Exception as e:
        result["error"] = "%s submit failed: %s" % (cmd, e)
        return json.dumps(result, ensure_ascii=False, sort_keys=True)
    text = body.decode("utf-8", "replace").strip()
    body_obj = None
    if text.startswith("{"):
        try:
            body_obj = json.loads(text)
        except Exception:
            body_obj = None
    if status != 200 or (isinstance(body_obj, dict)
                         and body_obj.get("ok") is False):
        result["error"] = ("%s trigger refused by device (HTTP %d): %s" %
                           (cmd, status, text[:500]))
        return json.dumps(result, ensure_ascii=False, sort_keys=True)
    line = _poll_log_marker(sess, since, timeout_s, markers)
    if line is None:
        result["error"] = ("timeout waiting for %s log line after %ds "
                           "(since=%d)" % (" / ".join(markers), timeout_s, since))
        return json.dumps(result, ensure_ascii=False, sort_keys=True)
    result["reloaded"] = True
    result["log"] = line
    return json.dumps(result, ensure_ascii=False, sort_keys=True)


def tool_doro_upload(sess, args):
    """Upload a host DORO.BIN pack to SD DORO/DORO.BIN (mkdir DORO,
    ignoring exists), then optionally trigger cmd=doro_reload and poll
    for '[DORO] loaded' / '[DORO] load failed'. Returns JSON
    {ok, remote, bytes, reloaded, log[, error]}; never raises."""
    try:
        path = args.get("path")
        if not isinstance(path, str) or not path:
            raise DeviceError("argument 'path' (host DORO.BIN file) is required")
        reload_enabled = _check_bool_arg("reload", args.get("reload"), True)
        timeout_s = _check_int_arg("timeout_s", args.get("timeout_s", 30), 1, 120)
        try:
            with open(path, "rb") as fh:
                data = fh.read()
        except OSError as e:
            raise DeviceError("cannot read host file %r: %s" % (path, e))
    except Exception as e:
        return _upload_fail(DORO_REMOTE, e)
    return _upload_tool(sess, DORO_REMOTE, data, "DORO", "doro_reload",
                        DORO_MARKERS, reload_enabled, timeout_s)


def tool_theme_upload(sess, args):
    """Upload THEME.CFG to the SD root from a host file (`path`) or
    inline `text` (exactly one required), then optionally trigger
    cmd=theme_reload and poll for '[THEME] loaded' / '[THEME] defaults'
    / '[THEME] read failed'. Returns JSON {ok, remote, bytes, reloaded,
    log[, error]}; never raises."""
    try:
        path = args.get("path")
        text = args.get("text")
        if path is not None and text is not None:
            raise DeviceError("provide only one of 'path' and 'text'")
        if path is not None and (not isinstance(path, str) or not path):
            raise DeviceError("argument 'path' must be a non-empty string")
        if text is not None and not isinstance(text, str):
            raise DeviceError("argument 'text' must be a string")
        if path is None and text is None:
            raise DeviceError("one of 'path' (host THEME.CFG file) or "
                              "'text' (inline config) is required")
        reload_enabled = _check_bool_arg("reload", args.get("reload"), True)
        timeout_s = _check_int_arg("timeout_s", args.get("timeout_s", 15), 1, 60)
        if text is not None:
            data = text.encode("utf-8")
        else:
            try:
                with open(path, "rb") as fh:
                    data = fh.read()
            except OSError as e:
                raise DeviceError("cannot read host file %r: %s" % (path, e))
    except Exception as e:
        return _upload_fail(THEME_REMOTE, e)
    return _upload_tool(sess, THEME_REMOTE, data, None, "theme_reload",
                        THEME_MARKERS, reload_enabled, timeout_s)


# --------------------------------------------------------------------------
# Remote UI interaction: touch injection + screenshot
# --------------------------------------------------------------------------
#
# Framebuffer byte order (RGB565Swapped): byte0 in memory is the pixel's
# HIGH byte (big-endian u16). Evidence in ../mirui/src:
#   render/texture.rs:212-216  pack() for RGB565Swapped byte-swaps px
#     (((px>>8)) | ((px&0xFF)<<8)), so the packed u32's LSB = high byte;
#   render/backends/sw/rect_fill.rs:618  format.pack(color).to_le_bytes()
#     stores that u32 little-endian -> byte0 = LSB = high byte;
#   render/texture/pixels.rs:208-209  explicitly px.to_be_bytes() for SWAPPED.
# Therefore decode with ">" u16 unpack (see _png_from_rgb565).

_EXP5 = tuple((v << 3) | (v >> 2) for v in range(32))
_EXP6 = tuple((v << 2) | (v >> 4) for v in range(64))


def _png_chunk(tag, payload):
    crc = binascii.crc32(tag)
    crc = binascii.crc32(payload, crc) & 0xFFFFFFFF
    return struct.pack(">I", len(payload)) + tag + payload + struct.pack(">I", crc)


def _png_from_rgb565(data, w, h):
    """Encode RGB565Swapped framebuffer bytes (big-endian u16, see above)
    as a PNG (filter 0 per row, LUT expansion to RGB888). Pure stdlib."""
    if len(data) < w * h * 2:
        raise DeviceError("screenshot data too short: %d bytes for %dx%d" % (len(data), w, h))
    pixels = struct.unpack(">%dH" % (w * h), data[:w * h * 2])
    raw = bytearray()
    exp5, exp6 = _EXP5, _EXP6
    idx = 0
    for _y in range(h):
        raw.append(0)  # filter: None
        for _x in range(w):
            px = pixels[idx]
            idx += 1
            raw.append(exp5[(px >> 11) & 0x1F])
            raw.append(exp6[(px >> 5) & 0x3F])
            raw.append(exp5[px & 0x1F])
    png = bytearray(b"\x89PNG\r\n\x1a\n")
    png += _png_chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
    png += _png_chunk(b"IDAT", zlib.compress(bytes(raw), 6))
    png += _png_chunk(b"IEND", b"")
    return bytes(png)


def _downscale_rgb565(data, w, h, max_w):
    """Nearest-neighbour downscale on u16 values; aspect preserved."""
    if max_w >= w:
        return data, w, h
    out_w = max_w
    out_h = max(1, int(round(h * out_w / float(w))))
    pixels = struct.unpack(">%dH" % (w * h), data[:w * h * 2])
    out = []
    for oy in range(out_h):
        sy = oy * h // out_h
        base = sy * w
        for ox in range(out_w):
            sx = ox * w // out_w
            out.append(pixels[base + sx])
    return struct.pack(">%dH" % len(out), *out), out_w, out_h


def _shot_header(headers, name):
    if headers is None:
        return None
    try:
        v = headers.get(name)
    except Exception:
        v = None
    if v is not None:
        return v
    try:
        items = headers.items()
    except Exception:
        return None
    lname = name.lower()
    for k, v in items:
        if k.lower() == lname:
            return v
    return None


def _post_touch(sess, form, label):
    status, _h, body = sess.device.request("POST", "/api/debug/cmd", form=form)
    text = body.decode("utf-8", "replace").strip()
    if status != 200:
        raise DeviceError("POST /api/debug/cmd %s -> HTTP %d: %s" % (label, status, text[:200]))
    return label + " -> HTTP 200: " + (text[:500] if text else "(empty body)")


def tool_tap(sess, args):
    x = _check_int_arg("x", args.get("x"), 0, 359)
    y = _check_int_arg("y", args.get("y"), 0, 359)
    form = {"cmd": "touch", "x": str(x), "y": str(y)}
    return _post_touch(sess, form, "touch tap x=%d y=%d" % (x, y))


def tool_drag(sess, args):
    x0 = _check_int_arg("x0", args.get("x0"), 0, 359)
    y0 = _check_int_arg("y0", args.get("y0"), 0, 359)
    x1 = _check_int_arg("x1", args.get("x1"), 0, 359)
    y1 = _check_int_arg("y1", args.get("y1"), 0, 359)
    form = {"cmd": "touch", "x": str(x0), "y": str(y0), "x2": str(x1), "y2": str(y1)}
    if args.get("fling_vy") is not None:
        vy = _check_int_arg("fling_vy", args["fling_vy"], -2600, 2600)
        form["fling"] = str(vy)
    return _post_touch(sess, form,
                       "touch drag x0=%d y0=%d x1=%d y1=%d fling=%s" %
                       (x0, y0, x1, y1, form.get("fling", "-")))


def tool_screenshot(sess, args):
    max_w = _check_int_arg("max_w", args.get("max_w", 360), 90, 360)
    dev = sess.device
    data = None
    gen = None
    total = SHOT_TOTAL
    w, h = SHOT_W, SHOT_H
    for _attempt in range(3):
        chunks = []
        off = 0
        gen = None
        total = SHOT_TOTAL
        w, h = SHOT_W, SHOT_H
        changed = False
        first = True
        while off < total:
            want = min(SHOT_CHUNK, total - off) if not first else SHOT_CHUNK
            path = "/api/debug/shot?off=%d&len=%d" % (off, want)
            if first:
                path += "&fresh=1"
            status, headers, body = dev.request("GET", path)
            if status != 200:
                raise DeviceError("GET %s -> HTTP %d: %s" %
                                  (path, status, body.decode("utf-8", "replace")[:200]))
            err = _fs_is_json_error(headers, body)
            if err is not None:
                raise DeviceError("GET %s -> screenshot error: %s" % (path, err))
            cgen = _shot_header(headers, "X-Shot-Gen")
            if first:
                if cgen is None:
                    raise DeviceError("GET %s -> missing X-Shot-Gen header" % path)
                try:
                    gen = int(cgen)
                except (TypeError, ValueError):
                    raise DeviceError("GET %s -> bad X-Shot-Gen %r" % (path, cgen))
                ctotal = _shot_header(headers, "X-Shot-Total")
                try:
                    total = int(ctotal) if ctotal is not None else SHOT_TOTAL
                except (TypeError, ValueError):
                    raise DeviceError("GET %s -> bad X-Shot-Total %r" % (path, ctotal))
                if total != SHOT_TOTAL:
                    raise DeviceError("GET %s -> unexpected X-Shot-Total %d (want %d)" %
                                      (path, total, SHOT_TOTAL))
                try:
                    cw = _shot_header(headers, "X-Shot-W")
                    ch = _shot_header(headers, "X-Shot-H")
                    w = int(cw) if cw is not None else SHOT_W
                    h = int(ch) if ch is not None else SHOT_H
                except (TypeError, ValueError):
                    raise DeviceError("GET %s -> bad X-Shot-W/H headers" % path)
            elif cgen is not None:
                try:
                    cgen_i = int(cgen)
                except (TypeError, ValueError):
                    cgen_i = None
                if cgen_i is not None and cgen_i != gen:
                    changed = True
                    break
            first = False
            if not body:
                raise DeviceError("GET %s -> empty chunk at off=%d (total=%d)" % (path, off, total))
            chunks.append(body)
            off += len(body)
        if changed:
            continue  # restart assembly with fresh=1 (max 2 restarts)
        data = b"".join(chunks)
        break
    if data is None:
        raise DeviceError("frame changed during grab")
    if len(data) != total:
        raise DeviceError("screenshot assembly incomplete: %d of %d bytes" % (len(data), total))
    if w * h * 2 != total:
        raise DeviceError("screenshot dimensions %dx%d do not match total %d" % (w, h, total))
    page = None
    try:
        st = dev.get_json("/api/debug/status")
        if isinstance(st, dict) and isinstance(st.get("page"), int) and not isinstance(st.get("page"), bool):
            page = st["page"]
    except Exception:
        page = None
    enc_data, out_w, out_h = _downscale_rgb565(data, w, h, max_w)
    png = _png_from_rgb565(enc_data, out_w, out_h)
    summary_parts = []
    if page is not None:
        summary_parts.append("page=%d" % page)
    summary_parts.append("%dx%d" % (w, h))
    summary_parts.append("gen=%s" % gen)
    summary_parts.append("png=%dB" % len(png))
    if (out_w, out_h) != (w, h):
        summary_parts.append("image=%dx%d" % (out_w, out_h))
    summary_parts.append("coords=panel-360-space")
    return [
        {"type": "text", "text": " ".join(summary_parts)},
        {"type": "image", "data": base64.b64encode(png).decode("ascii"),
         "mimeType": "image/png"},
    ]


TOOLS = {
    "debug_status": (
        "Read-only device snapshot: state, ssid/ip, page, heap/psram, cpu0/cpu1, "
        "SD presence/free/total, battery, mp3 state/position, log ring seqs.",
        {"type": "object", "properties": {}},
        tool_status,
    ),
    "debug_logs": (
        "Pull device log-ring lines since a seq. Without 'since' the session "
        "cursor is continued automatically across calls. If the requested seq "
        "was overwritten/cleared (gap), the result says so explicitly and "
        "resumes from the oldest available seq.",
        {"type": "object",
         "properties": {
             "since": {"type": "integer", "description": "Start seq (exclusive cursor from a previous call's next). Omit to continue the session."},
             "tag": {"type": "string", "description": "Client-side filter: line must contain this tag/substring."},
             "contains": {"type": "string", "description": "Client-side substring filter."},
             "max_lines": {"type": "integer", "default": 200, "minimum": 1, "maximum": 1000},
         }},
        tool_logs,
    ),
    "debug_cmd": (
        "Send a whitelisted debug command to the device mailbox.",
        {"type": "object",
         "required": ["cmd"],
         "properties": {
             "cmd": {"type": "string", "enum": list(DEBUG_CMDS)},
             "arg": {"type": "integer", "description": "Command argument (page index, mp3 action, ...)."},
         }},
        tool_cmd,
    ),
    "debug_restart": (
        "Ask the device to reboot. Requires confirm=true; without it no request is sent.",
        {"type": "object",
         "required": ["confirm"],
         "properties": {
             "confirm": {"type": "boolean", "const": True},
             "force": {"type": "boolean", "default": False, "description": "Force past the mp3-busy refusal (HTTP 409)."},
         }},
        tool_restart,
    ),
    "debug_logfile_search": (
        "Download SD-root DEBUG.LOG via the file API (cached locally, cap 1 MiB) "
        "and grep it for a keyword with surrounding context lines.",
        {"type": "object",
         "required": ["keyword"],
         "properties": {
             "keyword": {"type": "string"},
             "context": {"type": "integer", "default": 2, "minimum": 0, "maximum": 10},
             "max_hits": {"type": "integer", "default": 20, "minimum": 1, "maximum": 200},
         }},
        tool_logfile_search,
    ),
    "debug_memdump": (
        "Trigger an internal-SRAM dump to SD-root MEMDUMP.BIN via the debug "
        "cmd mailbox (cmd=memdump), poll the log ring for '[MEMDUMP] done ' "
        "(default timeout 90s), then download the file via the file API (cap "
        "2 MiB, saved as memdump-<timestamp>.bin in the .cache output dir) "
        "and strictly validate it: '[MEMDUMP] start' metadata (regions=7, ms, "
        "dram2/dram_bss/dram_dcache addr,len,free triplets; legacy firmware "
        "without it is rejected), '[MEMDUMP] done' bytes/errors (nonzero "
        "errors rejected before download, bytes must equal file size), header "
        "uptime == start ms, the exact 7-region schema (dram_data/dram_wifi/"
        "dram_bss/dram_noinit/cpu0_stack contiguous in ESP32-S3 DRAM, then "
        "dram2 without overlap, then dram_dcache in the reclaimed D-cache "
        "span; only dram_noinit may be empty), all three logged heap intervals "
        "(dram2 and dram_dcache exactly matching their regions, dram_bss "
        "contained in dram_bss), magic/version, exact EOF/truncation and "
        "per-region FNV-1a32 (a bad checksum fails). Dumps internal SRAM only "
        "(no PSRAM); requires the SD card present and current firmware "
        "(reflash legacy builds). The device main loop stays busy writing the "
        "dump in rolling chunks sampled over time (live state is time-skewed), "
        "so expect slow replies during the dump. The cached .bin is a private "
        "full-SRAM snapshot: keep it local, never commit or share it. "
        "Returns JSON with path/size/sha256/uptime_ms/image_start/image_end/"
        "heaps{dram2,dram_bss,dram_dcache:{addr,len,free}}/"
        "regions[{name,addr,len,fnv_ok}]/done_line; any validation failure "
        "returns isError.",
        {"type": "object",
         "properties": {
             "timeout_s": {"type": "integer", "default": 90, "minimum": 1, "maximum": 300,
                           "description": "Max seconds to wait for the '[MEMDUMP] done' log line."},
         }},
        tool_memdump,
    ),
    "debug_mic": (
        "Capture ICS-43434 mono 16 kHz s16le audio to device PSRAM (cmd=mic), "
        "wait for the '[MIC] done'/'[MIC] err' log line, download the raw PCM "
        "via /api/debug/mic, verify host vs device peak/RMS stats, save a "
        "44-byte-header WAV (mono, 16-bit, 16000 Hz) as mic-<timestamp>.wav "
        "in the .cache output dir, and return JSON with path/size/pcm_bytes/"
        "samples/duration_ms/sample_rate/channels/bits, device and measured "
        "stats, pcm/wav sha256 and done_line. Device errors, sample-count or "
        "stats mismatches return isError and write no WAV.",
        {"type": "object",
         "properties": {
             "duration_ms": {"type": "integer", "default": 2000, "minimum": 250, "maximum": 5000,
                             "description": "Capture duration in milliseconds (250..5000)."},
         }},
        tool_mic,
    ),
    "debug_mp3stat": (
        "Trigger the firmware mp3stat debug command (cmd=mp3stat via the debug "
        "cmd mailbox), poll the log ring for a '[MP3STAT] ' line (default "
        "timeout 10s), and return its per-track MP3 producer/consumer counters "
        "as JSON {ok:true, raw, frames, state, dec_max_us, fill_max_us, "
        "tick_gap_max_us, qfree_min, perr, zfill, qempty, feed_gap_max_us, "
        "qdepth_min, fed}; on submit failure/timeout returns {ok:false, error}. "
        "The firmware must be connected (with mp3stat support) for this to succeed.",
        {"type": "object",
         "properties": {
             "timeout_s": {"type": "integer", "default": 10, "minimum": 1, "maximum": 120,
                           "description": "Max seconds to wait for the '[MP3STAT] ' log line."},
         }},
        tool_mp3stat,
    ),
    "debug_tap": (
        "Inject a tap at panel coordinates (360x360 panel space, x/y 0..359; "
        "origin top-left). Do not touch the physical panel concurrently.",
        {"type": "object",
         "required": ["x", "y"],
         "properties": {
             "x": {"type": "integer", "minimum": 0, "maximum": 359},
             "y": {"type": "integer", "minimum": 0, "maximum": 359},
         }},
        tool_tap,
    ),
    "debug_drag": (
        "Inject a drag from (x0,y0) to (x1,y1) in panel coordinates "
        "(360x360 panel space, each 0..359); optional fling_vy signed px/s "
        "(-2600..2600) is sent as form field fling only when provided. "
        "Do not touch the physical panel concurrently.",
        {"type": "object",
         "required": ["x0", "y0", "x1", "y1"],
         "properties": {
             "x0": {"type": "integer", "minimum": 0, "maximum": 359},
             "y0": {"type": "integer", "minimum": 0, "maximum": 359},
             "x1": {"type": "integer", "minimum": 0, "maximum": 359},
             "y1": {"type": "integer", "minimum": 0, "maximum": 359},
             "fling_vy": {"type": "integer", "minimum": -2600, "maximum": 2600},
         }},
        tool_drag,
    ),
    "debug_screenshot": (
        "Grab a fresh 360x360 panel screenshot (panel coordinates, 360x360 "
        "panel space; coordinates in results stay in 360-space even when "
        "downscaled). Costs ~1-3s (32 chunks of 8KiB). Returns a PNG image "
        "content block plus a text summary (page/gen). Do not touch the "
        "physical panel concurrently.",
        {"type": "object",
         "properties": {
             "max_w": {"type": "integer", "default": 360, "minimum": 90, "maximum": 360,
                       "description": "Optional nearest-neighbour downscale width (90..360); height scales proportionally."},
         }},
        tool_screenshot,
    ),
    "debug_doro_upload": (
        "Upload a host DORO.BIN pack to SD DORO/DORO.BIN via the file API "
        "(mkdir DORO ignoring exists, then write/begin + <=3000 B raw chunks "
        "+ write/finish; aborts on error), then optionally trigger "
        "cmd=doro_reload and poll the log ring for '[DORO] loaded' or "
        "'[DORO] load failed' (default timeout 30s). Returns JSON "
        "{ok, remote, bytes, reloaded, log}; ok means the upload succeeded, "
        "log is the matched device line (may itself report load failure).",
        {"type": "object",
         "required": ["path"],
         "properties": {
             "path": {"type": "string", "description": "Host path to the DORO.BIN pack file."},
             "reload": {"type": "boolean", "default": True,
                        "description": "Trigger doro_reload and wait for the device log line."},
             "timeout_s": {"type": "integer", "default": 30, "minimum": 1, "maximum": 120,
                           "description": "Max seconds to wait for the reload log line."},
         }},
        tool_doro_upload,
    ),
    "debug_theme_upload": (
        "Upload THEME.CFG to the SD root via the file API (write/begin + "
        "<=3000 B raw chunks + write/finish; aborts on error) from a host "
        "file (`path`) or inline `text` (exactly one required), then "
        "optionally trigger cmd=theme_reload and poll the log ring for "
        "'[THEME] loaded' / '[THEME] defaults' / '[THEME] read failed' "
        "(default timeout 15s). Returns JSON {ok, remote, bytes, reloaded, "
        "log}; ok means the upload succeeded, log is the matched device line.",
        {"type": "object",
         "properties": {
             "path": {"type": "string", "description": "Host path to the THEME.CFG file (alternative to text)."},
             "text": {"type": "string", "description": "Inline THEME.CFG contents (alternative to path)."},
             "reload": {"type": "boolean", "default": True,
                        "description": "Trigger theme_reload and wait for the device log line."},
             "timeout_s": {"type": "integer", "default": 15, "minimum": 1, "maximum": 60,
                           "description": "Max seconds to wait for the reload log line."},
         }},
        tool_theme_upload,
    ),
}


def tools_list_result():
    return {"tools": [
        {"name": name, "description": desc, "inputSchema": schema}
        for name, (desc, schema, _fn) in TOOLS.items()
    ]}


def call_tool(sess, params):
    name = params.get("name")
    args = params.get("arguments")
    if args is None:
        args = {}
    if not isinstance(args, dict):
        return ("arguments must be an object", True)
    entry = TOOLS.get(name)
    if entry is None:
        return ("unknown tool %r; available: %s" % (name, ", ".join(TOOLS)), True)
    try:
        return (entry[2](sess, args), False)
    except DeviceError as e:
        return (str(e), True)
    except Exception as e:  # never take the server down for one bad call
        log("tool %s crashed: %r" % (name, e))
        return ("%s failed: %s" % (name, e), True)


# --------------------------------------------------------------------------
# JSON-RPC loop
# --------------------------------------------------------------------------

def handle(sess, req):
    """Return a response dict, or None for notifications."""
    method = req.get("method", "")
    req_id = req.get("id")
    params = req.get("params") or {}
    if not isinstance(params, dict):
        params = {}

    if req_id is None:  # notification: never respond
        return None

    if method == "initialize":
        result = {
            "protocolVersion": params.get("protocolVersion") or DEFAULT_PROTOCOL,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
        }
    elif method == "ping":
        result = {}
    elif method == "tools/list":
        result = tools_list_result()
    elif method == "tools/call":
        content, is_error = call_tool(sess, params)
        if isinstance(content, list):
            result = {"content": content, "isError": is_error}
        else:
            result = {"content": [{"type": "text", "text": content}], "isError": is_error}
    else:
        return {"jsonrpc": "2.0", "id": req_id,
                "error": {"code": -32601, "message": "method not found: %s" % method}}
    return {"jsonrpc": "2.0", "id": req_id, "result": result}


def main():
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    hosts, token = load_config()
    log("hosts=%s token=%s" % (hosts, "<set>" if token else "<empty>"))
    sess = Session(Device(hosts, token))
    out = sys.stdout
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except Exception as e:
            log("unparsable frame:", e)
            resp = {"jsonrpc": "2.0", "id": None,
                    "error": {"code": -32700, "message": "parse error"}}
            out.write(json.dumps(resp) + "\n")
            out.flush()
            continue
        if not isinstance(req, dict):
            continue
        try:
            resp = handle(sess, req)
        except Exception as e:  # last-resort guard: protocol loop must survive
            log("handler crashed on %r: %r" % (req.get("method"), e))
            if req.get("id") is None:
                continue
            resp = {"jsonrpc": "2.0", "id": req["id"],
                    "error": {"code": -32603, "message": "internal error: %s" % e}}
        if resp is not None:
            out.write(json.dumps(resp, ensure_ascii=False) + "\n")
            out.flush()
    return 0


if __name__ == "__main__":
    sys.exit(main())
