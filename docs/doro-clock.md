# Doro 桌钟主页与主题配置

固件开机进入 Doro 桌钟主页（`PAGE_CLOCK = 12`）。时钟页右滑进入原有功能
列表页（`PAGE_LIST = 0`），列表页左滑或点按头部 `< DORO` 返回时钟页。
全部 UI 颜色取自可配置调色板：SD 卡根目录 `THEME.CFG` 优先，缺失或
无效时使用固件内置的 Doro midnight 默认调色板
（`tools/doro/THEME.CFG.example` 即全部键与默认值的可上传副本）。

## 交互状态机

时钟页（`src/ui/pages/clock`，动画状态由 `src/logic/doro.rs` 维护）：

- **默认（未聚焦）**：小 Doro（clip 0，96×96）循环帧动画；大号时钟
  `HH:MM`，下方提示 `TAP DORO` 与 `SWIPE RIGHT TO MENU >`。
- **点按小 Doro → 聚焦**：切换为大 Doro（clip 1，192×180），时钟缩小
  为 `HH:MM:SS`，气泡出现（初始文案 `DORO~`）。
- **聚焦中再点按**：气泡文案循环
  `DORO~` → `DORO?` → `EHEHE~` → `ORANGE?` → `PAT PAT!` → 回到首个；
  同时播放戳动画（clip 2，192×180，共 `frames` 帧，播完自动回到
  clip 1）。
- **8 秒无操作自动返回**：聚焦后每次点按重置 8 s 计时；超时自动
  退出聚焦，恢复小 Doro 与大号时钟。
- **横滑**：时钟页右滑（水平位移 ≥55px 且大于竖直位移）→ 列表页；
  列表页左滑（同等门限）→ 时钟页；列表页头部 `< DORO` 点按 → 时钟页。
- 离开时钟页时聚焦/气泡/帧状态复位。`DORO.BIN` 未加载（缺文件或
  校验失败）时绘制程序化占位图，交互状态机照常运行。

状态行（始终显示）：时间状态药丸（`NTP OK` / `RTC` / `SYNCING` / `OFFLINE`）
+ 电池图标与百分比；已同步时另显示日期（如 `SUN 27 DEC`）。

## DORO.BIN 格式

路径：SD 卡 `/DORO/DORO.BIN`，整体小端，最大 1,572,864 B
（`MAX_PACK_BYTES`）。帧缓冲常驻 PSRAM，不用栈数组。

文件头 16 B：

| 偏移 | 类型 | 字段 | 取值 |
|---|---|---|---|
| 0 | `char[4]` | magic | `DORO` |
| 4 | u16 | version | 1 |
| 6 | u16 | clip_count | 3 |
| 8 | u32 | total_len | 文件总长 ≤ 1,572,864 |
| 12 | u32 | reserved | 0 |

clip 表 3 × 20 B（紧跟文件头，头+表共 76 B）：

| 偏移 | 类型 | 字段 |
|---|---|---|
| 0 | u8 | kind（0/1/2，须恰好各一个） |
| 1 | u8 | reserved |
| 2 | u16 | frame_ms（20..=5000） |
| 4 | u16 | width |
| 6 | u16 | height |
| 8 | u16 | frames（1..=8） |
| 10 | u16 | reserved |
| 12 | u32 | data_offset |
| 16 | u32 | data_len（须等于 `width*height*4*frames`） |

固定 clip：kind 0 = 小 Doro 闲置 96×96；kind 1 = 聚焦闲置 192×180；
kind 2 = 聚焦戳 192×180。像素为 RGBA8888（R,G,B,A 字节序）、行主序、
左上原点。校验要求：`data_offset` 自 76 起连续无间隙，
`total_len` 等于最后一块结束位置。任一校验失败即整体加载失败。

生成器（主机，需 Pillow，源图默认 `assets/doro/doro-classic.png`）：

```
python tools/doro/build_doro_bin.py --out temp/DORO.BIN --preview
```

默认产物 `temp/DORO.BIN`（1,391,692 B：小闲置 4 帧@420ms、聚焦闲置
4 帧@420ms、聚焦戳 5 帧@90ms）与联系表 `temp/doro-contact.png`。

加载日志：成功 `[DORO] loaded bytes=<total> clips=3 frames=<sum>`；
失败 `[DORO] load failed code=<n> stage=<hdr|read|format>`（缺文件
code=4 同样算失败）。每挂载周期只尝试一次，`doro_reload` 或换卡后重试。

## THEME.CFG 格式

路径：SD 卡根目录 `/THEME.CFG`，UTF-8 文本，最多读 2048 B。每行
`key=#RRGGBB` 或 `key=RRGGBB`（`#` 可选）；`#` 开头或空行忽略，
行尾 `\r\n` 容忍；未识别/缺失/无效的键保留默认值。共 15 个键，
默认值如下（与内置 `ThemePalette::default()` 一致）：

| key | 默认值 | | key | 默认值 |
|---|---|---|---|---|
| `surface` | `#0B0D22` | | `on_surface` | `#FFF6F8` |
| `surface_variant` | `#171A3B` | | `on_surface_variant` | `#9B97C4` |
| `card_hi` | `#121538` | | `primary` | `#FFA6CF` |
| `track` | `#1E1B45` | | `on_primary` | `#1A1030` |
| `outline` | `#34325E` | | `secondary` | `#B9B4FF` |
| `tertiary` / `success` | `#7CE4C5` | | `error` | `#FF78B7` |
| `warning` | `#FFC46B` | | `shadow` | `#060812` |

（完整可编辑版本见 `tools/doro/THEME.CFG.example`。）

生效日志：`[THEME] loaded bytes=<n> keys=<n>`（解析成功），
`[THEME] defaults (no THEME.CFG)`（文件不存在），
`[THEME] read failed code=<n>, defaults`（读失败）。换卡或
`theme_reload` 后重新解析并替换当前主题；未挂载时保持当前主题。

## NTP 与 RTC 计时

固件启动即自动拉起 WiFi（`WIFI_ACT_START`），STA 就绪后按顺序尝试
`ntp.aliyun.com`、`ntp1.aliyun.com`、`pool.ntp.org`、
`time.cloudflare.com`、`ntp.ntsc.ac.cn`（DNS + UDP/123，约 4 s/5 s
超时，校验长度/模式/stratum 后取 transmit 时间戳）。状态机：
`OFFLINE(0)`（无有效时间）→ `SYNCING(1)`（等待 NTP）→ `RTC(3)`（RTC
有效，NTP 待同步）→ `SYNCED(2)`（NTP 已校准，每小时刷新；刷新失败保留
旧锚点继续走时）。RTC 是常态计时源：`service()` 每 100 ms 读取一次
PCF85063A，并把 RTC 的 UTC+8 时间发布到时钟页；每次 NTP 同步成功后会把
UTC 写回 RTC。若 RTC 读取失败，时钟退回用单调毫秒锚点推算。时钟为
UTC+8；无有效时间时显示 `--:--`。成功同步日志 `[NTP] synced unix=<u32>`，
RTC 写回日志 `[RTC] set ...`，失败日志 `[NTP] sync failed`。

## MCP 工具与状态字段

调试 MCP 服务器（`tools/mcp-debug/server.py`）提供上传/热重载：

| 工具 | 参数 | 行为 |
|---|---|---|
| `debug_doro_upload` | `path`（必填）、`reload?`=true、`timeout_s?`=30（1..120） | 建 `DORO` 目录（`exists` 忽略）→ ≤3000 B 分块写 `DORO/DORO.BIN` → （reload 时）发 `doro_reload` 并轮询 `[DORO] loaded` / `[DORO] load failed` |
| `debug_theme_upload` | `path` 或 `text`（二选一必填）、`reload?`=true、`timeout_s?`=15（1..60） | 分块写根目录 `THEME.CFG` → （reload 时）发 `theme_reload` 并轮询 `[THEME] loaded` / `[THEME] defaults` / `[THEME] read failed` |
| `debug_cmd` | `cmd=doro_reload` 或 `theme_reload` | 仅触发对应重载请求，不上传 |

上传接口走设备的 `/api/fs/write/begin|chunk|finish|abort`，
每步校验 JSON `ok:true`，失败自动 `abort`。两个上传工具都返回
JSON `{ok, remote, bytes, reloaded, log}`：`ok` 表示上传本身成功，
`log` 是命中的设备日志行（本身可能是失败行，须据此判读）。

`debug_status` 新增字段：`ntp_state`（0/1/2/3）、`doro_ready`（0/1，
DORO.BIN 是否已加载）、`theme_loaded`（0/1，主题是否已完成首次解析）。
