# mirui-debug MCP 服务器（PC 侧）

`server.py`：纯 Python stdlib 的 stdio MCP 服务器（换行分隔 JSON-RPC 2.0），
把 LLM 工具调用桥接到真机已有的 HTTP 接口上。轮询式，无长连接、无 SSE。

设备端契约：`/api/debug/status`、`/api/debug/log?since=&max=`、
`POST /api/debug/cmd`、`POST /api/debug/reboot`（Wave2）；
文件接口为已上线的 `/api/fs/list|read|mkdir|write/begin|chunk|finish|abort`（`src/drivers/wifi.rs`）。

## 工具

| 工具 | 参数 | 说明 |
|---|---|---|
| `debug_status` | — | 设备快照 JSON：state/ssid/ip/page、heap/psram、cpu0/cpu1、SD、battery、mp3、log ring seq、`ntp_state`（0=offline/1=syncing/2=synced/3=RTC 计时中）、`doro_ready`、`theme_loaded`（容忍缺字段） |
| `debug_logs` | `since?` `tag?` `contains?` `max_lines?=200` | 拉日志环。无 `since` 时续拉会话游标 `last_seq`；gap（since 已被覆盖/清除）时结果明示并从最老可用 seq 续拉。`tag`/`contains` 为客户端过滤，游标仍推进 |
| `debug_cmd` | `cmd∈page\|mp3\|ap\|loglevel\|clearlog\|memdump\|diag\|mp3stat\|doro_reload\|theme_reload`，`arg?` | 白名单校验在 PC 侧先行，不合规不发请求；`POST /api/debug/cmd` 表单（`memdump` 一般应使用专用工具 `debug_memdump`） |
| `debug_restart` | `confirm:true`（必填），`force?` | `confirm!=true` 直接报错不发请求；`POST /api/debug/reboot`，409 busy_mp3 转为错误文本 |
| `debug_logfile_search` | `keyword`，`context?=2`，`max_hits?=20` | 经文件接口分块（8KiB）下载 SD 根 `DEBUG.LOG` 到 `.cache/DEBUG.LOG`（上限 1MiB），按 list 的 size 判断缓存新鲜度，本地 grep 带上下文返回 |
| `debug_tap` | `x` `y`（0..359，必填） | 在面板坐标（360×360）注入一次点击：`POST /api/debug/cmd` 表单 `cmd=touch&x&y` |
| `debug_drag` | `x0` `y0` `x1` `y1`（0..359，必填），`fling_vy?`（-2600..2600） | 注入拖拽：`cmd=touch&x&y&x2&y2`；`fling_vy` 提供时才带 `fling=` 字段（px/s，有符号） |
| `debug_memdump` | `timeout_s?`（90，1..300） | 触发内部 SRAM 转储到 SD 根 `MEMDUMP.BIN`（`cmd=memdump`），轮询日志环等 `[MEMDUMP] done`，经文件接口下载到 `.cache/memdump-<时间戳>.bin`（上限 2MiB）并严格校验后返回 JSON（`heaps{dram2,dram_bss,dram_dcache:{addr,len,free}}`，保留 `path/size/sha256/uptime_ms/image_start/image_end/regions/done_line`） |
| `debug_mic` | `duration_ms?`（默认 2000，250..5000） | 触发 ICS-43434 一次采集（`cmd=mic&arg=<ms>`，mono 16kHz s16le 进设备 PSRAM），轮询日志环等 `[MIC] done`/`[MIC] err`，经 `/api/debug/mic` 按 8KiB 分块下载原始 PCM，校验 host 实测 peak/rms 与设备上报一致后写 `.cache/mic-<时间戳>.wav`（44B 头），返回 JSON（`path/size/pcm_bytes/samples/duration_ms/sample_rate/channels/bits/device{peak,rms,clipped}/measured{peak,rms,dc,nonzero_ratio,rail_samples}/pcm_sha256/wav_sha256/done_line`） |

| `debug_screenshot` | `max_w?`（90..360，默认 360） | 截取新帧 360×360 面板画面：经 `/api/debug/shot` 分块（32×8KiB）组装，校验快照代次 `gen` 一致（不一致自动重抓，最多 2 次），返回 PNG 图片块 + 文本摘要（`page=N 360x360 gen=G png=NB coords=panel-360-space`）；`max_w<360` 时对像素值做最近邻降采样，坐标仍为 360 空间 |
| `debug_doro_upload` | `path`（必填，主机 DORO.BIN 文件），`reload?`（默认 true），`timeout_s?`（默认 30，1..120） | 上传 Doro 包到 SD `DORO/DORO.BIN`：先 `POST /api/fs/mkdir` 建 `DORO`（`exists` 忽略），再 `write/begin` + ≤3000B 原始分块 `write/chunk` + `write/finish`（任一步 JSON `ok!=true` 即调用 `write/abort` 并报错）；`reload=true` 时触发 `cmd=doro_reload`，从触发前捕获的 `log_head_seq` 轮询 `[DORO] loaded`/`[DORO] load failed`，返回 JSON `{ok, remote, bytes, reloaded, log}`（`ok` 表示上传本身成功，`log` 为命中的设备行，本身可能就是失败行） |
| `debug_theme_upload` | `path?` 或 `text?`（二选一必填），`reload?`（默认 true），`timeout_s?`（默认 15，1..60） | 上传 `THEME.CFG` 到 SD 根目录（begin/分块/finish/abort 与 JSON 校验同上，数据源为主机文件或内联文本）；`reload=true` 时触发 `cmd=theme_reload` 并轮询 `[THEME] loaded`/`[THEME] defaults`/`[THEME] read failed`，返回同样的 JSON 形状 |

`debug_memdump` 校验要点（任一失败以 `isError` 结构化错误返回、不静默成功）：

- 先保留本次请求的 `[MEMDUMP] start regions=7 ms=<u32> dram2=<addr>,<len>,<free> dram_bss=<addr>,<len>,<free> dram_dcache=<addr>,<len>,<free>` 行，`[MEMDUMP] done bytes=<n> errors=<n>` 需格式完整、`errors=0`（非零在下载前拒绝）、`bytes` 与下载文件大小一致，文件头 `uptime_ms` 须等于 start 行 `ms`；缺 start 行或格式错误按旧固件/不完整转储拒绝——需用当前固件重新烧录后再转储。
- 文件须为 MDMP v1：恰好 7 区且名称/顺序为 `dram_data,dram_wifi,dram_bss,dram_noinit,cpu0_stack,dram2,dram_dcache`，除 `dram_noinit` 可空外均非空；前五区连续、全部落在 ESP32-S3 DRAM 物理区间 `0x3FC88000..0x3FCF0000` 内，`dram2` 在其后且不重叠，`dram_dcache` 位于回收 D-cache 物理区间 `0x3FCF0000..0x3FD00000` 且与前面区域不重叠；日志中的 `dram2`、`dram_dcache` 堆区间须分别与对应区完全一致，`dram_bss` 堆须完全包含于 `dram_bss` 区（三者 `len>0`、`0<=free<=len`）。校验不硬编码固件的堆地址/大小，只用 start 行三元组与上述物理区间。
- 每区尾随 LE u32 FNV-1a32 必须正确，文件须恰好在最后一区结束处 EOF（截断、多余尾字节均失败）；分块滚动写入意味着各区是转储过程中滚动采样到的实时状态，区与区之间天然存在时间偏差，不能当作同一瞬间的快照。
- 下载的 `.cache/memdump-*.bin` 是整块内部 SRAM 的私有快照（含堆与栈内容）：仅本机保存，不得提交仓库或外发分享。无 PSRAM 内容，需 SD 卡在位。

`debug_mic` 协议与校验（失败均以 `isError` 结构化错误返回、不静默成功）：

- 触发：先在 PC 侧校验 `duration_ms`（整数、250..5000，默认 2000；非法不发请求），记录当前 `log_head_seq` 后 `POST /api/debug/cmd` 表单 `cmd=mic&arg=<ms>`。非 200、`ok:false`、409 busy、401/400/504 均在触发阶段拒绝。
- 完成信号在日志环（20s 轮询）：成功行 `[MIC] done samples=<n> peak=<n> rms=<n> clipped=<n>`，失败行 `[MIC] err code=<n>`（立即失败、不下载）。`done` 的 `samples` 必须等于 `duration_ms*16`，否则下载前拒绝。
- 下载：`GET /api/debug/mic?off=<off>&len=<min(8192,剩余)>` 分块取原始 PCM（期望 `samples*2` 字节），响应头 `X-Mic-Total` 须等于期望总长；空块、超长块、非 200（如 409 `not_ready`）均按下载错误拒绝，最终长度须恰好等于期望值。接口走 `X-Token` 门禁。
- 校验与文件：host 对 s16le 样本重算 `peak`/`rms`（另报 `dc`/`nonzero_ratio`/`rail_samples`），须满足 host peak 等于设备 peak 且 `|host rms - 设备 rms| <= 2.0`，否则不写文件；静音（peak=0）不算失败。通过后写标准 44 字节头 WAV（RIFF/`fmt ` PCM=1、单声道、16000Hz、byte_rate=32000、block_align=2、16-bit、`data` 段）到 `.cache/mic-<YYYYMMDD-HHMMSS>.wav`（同秒重名加 `-1`/`-2` 后缀），文件长 `44+pcm_bytes`，返回 JSON 含 `pcm_sha256` 与 `wav_sha256`。
- 调用：`debug_mic` 参数 `{"duration_ms": 2000}`（可省略，默认 2000）。单次采集期间设备忙，重复触发返回 busy。WAV 为本机检查音频用（`.cache/` 已忽略），不经 SD 落盘。


所有工具错误都以 `isError=true` 的文本返回，服务器进程不退出。

## 远程 UI 交互

闭环：`debug_screenshot` 看清当前页面/控件位置 → `debug_tap`/`debug_drag` 在面板坐标下发操作 → 等待至少 300ms 让界面稳定（动画/页面切换）→ 再 `debug_screenshot` 验证结果，必要时用 `debug_status`/`debug_logs` 交叉确认。

- 坐标空间：面板 360×360，`x`/`y` 均为 0..359（左上角原点）；截图即使传 `max_w` 降采样，坐标仍以 360 空间为准。
- 代价：每次截图约 1–3 秒（设备端取新帧 + 32 个 8KiB 分块 + PNG 编码），操作前后各一帧即数秒级，不要高频连拍。
- 安全：截图与触摸注入均走 token 门禁（`X-Token`）；交互期间不要同时触摸物理面板（注入与真手势会互相干扰）；SD 列表等行点击在真机上约有 180ms 按压反馈才激活，截图等待需覆盖这段时间。

## 配置

读取顺序（逐字段）：

1. 环境变量 `MIRUI_DEBUG_HOSTS`（逗号分隔，如 `192.168.4.1,192.168.1.50`）/ `MIRUI_DEBUG_TOKEN`
2. `tools/mcp-debug/mcp.local.json`：`{"hosts": [...], "token": "..."}`（模板见 `mcp.example.json`，该文件已 gitignore）
3. 默认：`hosts=["192.168.4.1"]`，`token=""`

hosts 会按顺序尝试，记住上次成功的并优先；每请求超时 6 秒；带 `X-Token` 头
（设备端 `token_ok` 在 `wifi.rs:987`，头名大小写不敏感，值须与设备页 6 位 token 一致）。
启动时清除 `http_proxy/https_proxy/all_proxy` 并设 `no_proxy=*`（Windows 代理会劫持
192.168.* 局域网地址），且 urllib 使用空 `ProxyHandler` 双保险。

## 挂载到 omp（项目级）

omp 会自动发现项目根的 `.omp/mcp.json`（已实测：项目内探针服务器被实际拉起连接）。
本仓库已提交 `.omp/mcp.json`，其中只注册命令 `python tools/mcp-debug/server.py`，
**不写任何明文 token**；token/hosts 通过下面任一方式进入服务器进程：

- 在启动 omp 的环境里设 `MIRUI_DEBUG_HOSTS` / `MIRUI_DEBUG_TOKEN`（stdio 子进程继承父环境，`env:{}` 只做覆盖层）；或
- 写本地 `tools/mcp-debug/mcp.local.json`（gitignore，不入库）。

等价的临时挂载（不动任何配置文件）：

```
o2ctl mcp mount mirui-debug --cwd E:/Code/ESP32/esp32-ws-driver-mirui --env MIRUI_DEBUG_TOKEN=123456 -- python tools/mcp-debug/server.py
```

> 注意：
> - `.omp/mcp.json` 的 `command` 是 `python`，`args` 以项目根为 cwd 解析相对路径；本机 `python3` 亦可，换机器时改 `command`。
> - 类似地任何支持 stdio MCP 的客户端（Claude Code / Cursor 等）用同一命令 + cwd=项目根即可。

## 与真机联调

1. 设备进 WiFi 页拉起 AP（`MIRUI-WIFI`，或 STA 连上路由器拿 DHCP 地址），记下页面上的 IP 与 6 位 token；Wave2 的 `/api/debug/*` 端点就绪后才有 status/log/cmd/reboot。
2. 设 `MIRUI_DEBUG_HOSTS=<设备IP>` 与 `MIRUI_DEBUG_TOKEN=<6位token>`（或写 `mcp.local.json`，可照抄 `mcp.example.json`）。
3. 用上面任一方式挂载，或先手动冒烟：
   `printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | python tools/mcp-debug/server.py`
4. 依次调 `debug_status`（连通+鉴权）、`debug_logs`（连拉两页看续拉无重无缺）、`debug_cmd page`（页面应切换）、`debug_restart`（先不带 confirm 应被 PC 侧拒绝，再带 confirm=true 确认真机重启回连）。
5. `debug_logfile_search` 依赖 SD 根的 `DEBUG.LOG` 与已上线的 `/api/fs/*`，现在即可用（不需要等 Wave2）。

文件接口实测格式（以 `wifi.rs handle_fs_request` + `sd_ops.rs run_op` 为准）：

- `GET /api/fs/list?path=` → JSON `{"ok":true,"exfat":0|1,"items":[{"name","dir":0|1,"size"}]}`；注意错误也是 HTTP 200 + `{"ok":false,"error":"..."}`，401 为 `{"ok":false,"error":"unauthorized"}`。
- `GET /api/fs/read?path=&off=&len=`（`len` 默认 8192、上限 8192）→ 成功为**原始二进制**（`application/octet-stream`，Content-Length 为实际返回字节，EOF 短读）；错误同样是 200 + JSON。客户端靠 Content-Type / `{"ok":false` 前缀区分。
- `POST /api/fs/mkdir`（表单 `path=`）与 `POST /api/fs/write/begin|chunk|finish|abort`：begin 为表单 `path=`，chunk 为原始二进制 body（≤3000B），finish/abort 无 body；成功 `{"ok":true}`，失败同样 HTTP 200 + `{"ok":false,"error":"exists|io|..."}`。`debug_doro_upload`/`debug_theme_upload` 走此组接口，后续任意一步失败都会 abort 收尾半成品文件。
- 上述接口均需 `X-Token` 头。

## 自测

```
python3 tools/mcp-debug/selftest.py
```

本地起内存假设备（stub 实现全部契约端点 + 文件接口，端口 18099），子进程拉起
`server.py`，覆盖 initialize/ping/tools-list/status、logs 两页续拉与 gap、
过滤、cmd 白名单与转发、restart 未 confirm 被拒、logfile_search 命中与缓存复用，
断言后打印 PASS/FAIL 并自退（无后台进程残留）。另覆盖 tap/drag 参数校验与表单转发、
`/api/debug/shot` 分块组装与 PNG 解码（首行红/绿/蓝/白/黑）、`max_w` 降采样、
代次中途变化时的自动重抓、doro/theme 上传（mkdir `exists` 忽略、≤3000B 分块
组装、chunk 失败 abort、reload 后日志行轮询命中），以及 `debug_mic`（成功 WAV 头与
JSON 字段、`[MIC] err` 与 samples 不符均不下载、非法时长不发请求、统计不符不写 WAV、
错误后仍可成功；工具总数 13）。
