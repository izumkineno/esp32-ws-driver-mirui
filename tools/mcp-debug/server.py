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

import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request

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

SERVER_NAME = "mirui-debug"
SERVER_VERSION = "0.1"
DEFAULT_PROTOCOL = "2024-11-05"

DEBUG_CMDS = ("page", "mp3", "ap", "loglevel", "clearlog")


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

    def request(self, method, path, form=None):
        """Return (status, headers, body_bytes). HTTP error statuses are
        returned (definitive answer, no failover); only transport-level
        failures fail over to the next host."""
        data = None
        if form is not None:
            data = urllib.parse.urlencode(form).encode("utf-8")
        last_err = None
        tried = []
        for base in self._ordered():
            url = base + path
            req = urllib.request.Request(url, data=data, method=method)
            if self.token:
                req.add_header("X-Token", self.token)
            if form is not None:
                req.add_header("Content-Type", "application/x-www-form-urlencoded")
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
        text, is_error = call_tool(sess, params)
        result = {"content": [{"type": "text", "text": text}], "isError": is_error}
    else:
        return {"jsonrpc": "2.0", "id": req_id,
                "error": {"code": -32601, "message": "method not found: %s" % method}}
    return {"jsonrpc": "2.0", "id": req_id, "result": result}


def main():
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
