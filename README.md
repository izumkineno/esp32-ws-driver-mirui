# ESP32-S3 Touch LCD 1.85C 固件

基于 Rust 的独立 ESP32-S3 固件，面向微雪 **Waveshare ESP32-S3-Touch-LCD-1.85C（V1）**：
ESP32-S3R8 双核 240 MHz、16 MB Flash、8 MB PSRAM、360×360 圆形 LCD、Wi-Fi 2.4 GHz、BLE 5。

固件使用 `esp-hal 1.3`、`esp-rtos`/`embassy`、`esp-radio` 和本地 `mirui` 界面框架，开机进入可互动的 **Doro 桌钟主页**，右滑进入功能列表；所有文件访问统一经过 `Storage` 门面，优先 SD 卡，无卡时自动回退到内部 Flash 分区。

- 界面框架：`mirui`（路径依赖 `../mirui`，仅启用必要特性）
- 主控：ESP32-S3R8，240 MHz，512 KiB SRAM，384 KiB ROM
- 外部存储：W25Q128 16 MB Flash + 8 MB 八线 PSRAM
- 应用分区：`factory` 4 MB；内部回退文件系统分区：`storage` 8 MB
- 音频：PCM5101A I2S DAC + NS8002 功放 + ICS-43434 数字麦克风

## 界面截图

以下截图来自项目历史真机抓图，已整理到 [`docs/screenshots/`](docs/screenshots/)；不同阶段主题、数值或页面内容可能略有差异。Wi-Fi 截图已对 SSID、IP 和访问令牌打码。

<table>
  <tr>
    <td align="center"><img src="docs/screenshots/clock-default.png" width="170" alt="Doro 桌钟主页"><br><sub>Doro 桌钟主页（默认）</sub></td>
    <td align="center"><img src="docs/screenshots/clock-focus.png" width="170" alt="Doro 聚焦互动"><br><sub>点击 Doro 聚焦互动</sub></td>
    <td align="center"><img src="docs/screenshots/functions-menu.png" width="170" alt="功能列表"><br><sub>功能列表（右滑进入 / 左滑返回）</sub></td>
  </tr>
  <tr>
    <td align="center"><img src="docs/screenshots/resource-monitor.png" width="170" alt="资源监视器"><br><sub>资源监视器</sub></td>
    <td align="center"><img src="docs/screenshots/battery-info.png" width="170" alt="电池信息"><br><sub>电池信息</sub></td>
    <td align="center"><img src="docs/screenshots/system-info.png" width="170" alt="系统信息"><br><sub>系统信息</sub></td>
  </tr>
  <tr>
    <td align="center"><img src="docs/screenshots/sd-files.png" width="170" alt="SD 文件浏览"><br><sub>SD 卡文件浏览</sub></td>
    <td align="center"><img src="docs/screenshots/mic-test.png" width="170" alt="麦克风测试"><br><sub>MIC TEST 录音与回放</sub></td>
    <td align="center"><img src="docs/screenshots/screen-test.png" width="170" alt="屏幕测试"><br><sub>屏幕测试菜单</sub></td>
  </tr>
  <tr>
    <td align="center"><img src="docs/screenshots/wifi-debug.png" width="170" alt="Wi-Fi 调试页"><br><sub>Wi-Fi 调试页（敏感信息已打码）</sub></td>
    <td align="center"><img src="docs/screenshots/perf-test.png" width="170" alt="性能测试"><br><sub>PERF TEST 条形/环形帧率</sub></td>
    <td align="center"><img src="docs/screenshots/audio-fx.png" width="170" alt="音频效果"><br><sub>AUDIO FX 音效调节</sub></td>
  </tr>
</table>

## 已实现功能

### 1. Doro 桌钟主页

- 开机进入 `PAGE_CLOCK`；默认显示大号时钟与小 Doro 循环帧动画。
- 点击 Doro 进入聚焦状态：大 Doro、迷你 `HH:MM:SS` 时钟、气泡问候，再点击切换气泡文案并播放戳动画；8 秒无操作自动返回。
- 右滑进入 11 项功能列表，列表左滑或点击 `< DORO` 返回桌钟。
- 时间源为板载 PCF85063A RTC，连接 Wi-Fi 后由 NTP 校准并回写 RTC；显示时区固定为 UTC+8。
- 主题颜色来自 `THEME.CFG`（15 个颜色键，缺失时使用内置 Doro midnight 调色板）；Doro 帧包来自 `/DORO/DORO.BIN`，均支持通过调试 MCP 上传并热重载。
- 资源缺失时自动使用程序化占位图和默认主题，状态机仍可工作；格式和生成工具见 [`docs/doro-clock.md`](docs/doro-clock.md) 与 [`tools/doro/`](tools/doro/)。

### 2. 功能列表与页面

| 列表项 | 页面/入口 | 说明 |
|---|---|---|
| RESOURCE MONITOR | `PAGE_MONITOR` | CPU0/CPU1、内部 SRAM、PSRAM、Flash、SD 卡、电池、运行时间 |
| BATTERY INFO | `PAGE_BATTERY` | 电压、估算电量、充电/放电/满电状态、无电池识别 |
| SD VIEWER | `PAGE_SD` | 浏览当前存储后端；目录进入、文本分页阅读、`.MP3` 播放；支持触摸按压反馈 |
| SCREEN TEST | `PAGE_SCREEN_TEST` | 坏点/纯色循环、触摸网格与轨迹测试、背光滑条与快捷亮度 |
| SYSTEM INFO | `PAGE_SYSTEM` | 板卡/固件版本、Flash/PSRAM/SRAM 规格、运行时间、Heap/CPU |
| AUDIO FX | `PAGE_FX` | Bass、Treble、Limiter、Mute 调节；从 SOUND 页面进入 |
| WIFI DEBUG | `PAGE_WIFI` | SoftAP/STA 状态、SSID/IP、访问令牌、扫描连接入口 |
| SOUND | `PAGE_AUDIO` | 输出增益滑条，并进入 AUDIO FX |
| PERF TEST | `PAGE_PERF` | 条形/环形进度循环动画，FPS 与 ms/帧统计 |
| BLUETOOTH | `PAGE_BLE` | BLE 扫描、连接、保存、自动连接、断开与忘记 |
| MIC TEST | `PAGE_MIC` | 3 秒录音到 `/MIC.WAV`、回放闭环、状态与时长显示 |

`PAGE_TEXT`（文本阅读）和 `PAGE_MP3`（MP3 播放器）由 SD VIEWER 中的文件类型进入；`PAGE_MP3` 提供播放/暂停/停止、进度、码率和音量入口。

### 3. 界面与性能架构

- `src/ui/components/` 为可复用绘制组件（Header、Footer、Card、Button、Slider、List、PERF 条/环）；`src/ui/pages/` 按页面分目录。
- `PageView` 只保留当前页面的组件树；离开页面立即销毁旧页面，避免所有页面常驻内部 SRAM。
- ST77916 显示刷新由 CPU1 的工作线程执行；CPU0 只提交 dirty rect，单缓冲 PSRAM framebuffer 配合局部刷新。
- CPU0 主循环执行 UI、文件系统、MP3 解码、麦克风状态机和调试命令；CPU1 负责显示 flush 与触摸采样。
- 内存分为 3 个内部 SRAM Arena（约 270,872 B）和 8 MB PSRAM Heap；大缓冲、列表、音频环和 Doro 帧优先放 PSRAM。
- 可选编译特性 `mirui-iram` / `mirui-iram-frame` / `mirui-iram-fast` 提供三级 IRAM 放置；详见 `Cargo.toml` 和 `build.rs`。

### 4. 存储路由：SD 卡优先，内部 Flash 回退

所有应用级文件访问都经过 `logic::storage::Storage`：

- **SD 卡优先**：插卡后作为主存储；启动/热插拔探测成功后，文件管理、配置、主题、Doro、MP3、WAV、调试日志与内存转储都走 SD 卡。
- **内部 Flash 回退**：无 SD 卡或挂载失败时，自动使用 W25Q128 的 8 MB `storage` 分区（`InternalFs` 追加日志文件系统）。掉电撕裂的未提交记录在挂载时忽略。
- **无卡不卡死**：SD 探测先在 400 kHz 下发一条有限的裸 SPI `CMD0` 检查响应，空卡槽在毫秒级返回 `NotReady`，不会让 `embedded-sdmmc` 的同步重试阻塞主循环；重试时间戳在阻塞操作完成后记录。
- **Web 文件管理**：Wi-Fi 门户提供 `/files` 浏览器，可选择 `自动`、`SD 卡`、`内部 Flash`，支持目录浏览、上传、下载、编辑文本、重命名、删除和新建目录。
- **配置迁移**：拔卡/插卡后路由变化会触发 `THEME.CFG`、`DORO/DORO.BIN` 等重新加载；`WIFI.CFG`、`BLE.CFG`、`DEBUG.CFG` 同样通过统一存储访问。

板级分区见 [`partitions.csv`](partitions.csv)：

| 名称 | 类型 | 偏移 | 大小 |
|---|---|---:|---:|
| `factory` | app | `0x10000` | 4 MB |
| `storage` | data/spiffs（自定义 `InternalFs`） | `0x410000` | 8 MB |

### 5. 调试 MCP 与远程控制

项目在 `.omp/mcp.json` 中注册两组调试 MCP：

#### `mirui-debug`：设备 HTTP 调试桥

`tools/mcp-debug/server.py` 把 MCP 调用桥接到设备端 token 门禁的 HTTP 接口（`/api/debug/*`、`/api/fs/*`）：

| 工具 | 用途 |
|---|---|
| `debug_status` | 查询页面、Wi-Fi、Heap/PSRAM、CPU、SD、电池、MP3、NTP、Doro/主题状态 |
| `debug_logs` | 分页拉取设备日志环（支持游标、tag/contains 过滤） |
| `debug_cmd` | 白名单命令：切页、MP3、AP 开关、日志级别、清空日志、memdump、diag、mp3stat、Doro/主题重载、mic 等 |
| `debug_logfile_search` | 下载设备上的 `DEBUG.LOG` 并在主机侧按关键词检索 |
| `debug_screenshot` | 抓取 360×360 新帧，返回 PNG（可选降采样） |
| `debug_tap` / `debug_drag` | 在面板坐标注入点击/拖拽，可带 fling 速度 |
| `debug_mic` | 触发 250–5000 ms 麦克风采集，下载 PCM，校验设备/主机统计并写 WAV |
| `debug_memdump` | 触发内部 SRAM dump（MDMP v1，7 个区域 + FNV 校验）并下载校验 |
| `debug_doro_upload` / `debug_theme_upload` | 分块上传 `DORO/DORO.BIN` / `THEME.CFG` 并可选热重载 |
| `debug_restart` | 带 `confirm=true` 的延迟重启 |

连接信息由 `tools/mcp-debug/mcp.local.json`（已忽略，不入库）或环境变量 `MIRUI_DEBUG_HOSTS` / `MIRUI_DEBUG_TOKEN` 提供；令牌显示在设备 Wi-Fi 页面上，**不要提交令牌或本地配置文件**。设备布局与协议细节见 [`tools/mcp-debug/README.md`](tools/mcp-debug/README.md)。

#### `openocd-mcp`：JTAG/OpenOCD 调试

- `.vscode/launch.json` 提供 `ESP32-S3 Builtin JTAG (attach)` 配置，固件符号文件指向 release ELF。
- 通过 `.omp/mcp.json` 的 `openocd-mcp` 服务连接 ESP32-S3 内置 USB JTAG，可执行 attach、暂停、backtrace、寄存器/内存查看和烧录辅助。
- 适合定位主循环阻塞、栈问题和启动阶段死机；例如无卡探测卡死问题就是通过 OpenOCD 的 `bt` 定位到 `Delay::delay ← SdCardInner::card_command ← check_init ← Storage::ensure_sd_present`。
- 使用说明见 [`tools/openocd-mcp/`](tools/openocd-mcp/)。

调试日志同时写入日志环和有存储后端时的 `DEBUG.LOG`；`DEBUG.CFG` 可控制调试日志开关。设备重启后保留的日志和内存转储可用于分析启动崩溃。

## 已支持的外设

状态说明：**已支持** = 有驱动和页面/接口实测；**部分支持** = 仅覆盖当前固件需要的功能；**无** = 板卡不具备或未实现。

| 外设/器件 | 接口与引脚 | 驱动/实现 | 状态与说明 |
|---|---|---|---|
| **ST77916 LCD** | QSPI：CS=GPIO21，SCK=GPIO40，SDA0..3=GPIO46/45/42/41 | `src/drivers/display.rs`、`src/esp/surface.rs` | **已支持**。360×360 RGB565，QSPI DMA，CPU1 flush 工作线程，dirty rect 局部刷新；TE=GPIO18 未使用。 |
| **LEDC 背光** | GPIO5 PWM，5 kHz / 13-bit | `src/drivers/backlight.rs` | **已支持**。屏幕测试页有实时滑条和预设，触摸抬起也可循环亮度档位。 |
| **CST816S 触摸** | I2C0：SCL=GPIO10，SDA=GPIO11，地址 `0x15`；TP_INT=GPIO4 | `src/drivers/touch.rs`、`src/esp/i2c_bus.rs` | **已支持**。单点触摸、tap/drag/fling；CPU1 约 1 ms 轮询采样，事件进入队列供 UI 消费。TP_INT 目前仅上拉输入，未启用中断驱动。 |
| **TCA9554PWR IO 扩展** | I2C0，地址 `0x20` | `src/esp/board.rs` 内嵌 `tca9554` 模块 | **部分支持**。开机配置为输出，控制 LCD_RST（EXIO2）、TP_RST（EXIO1）、SD_D3（EXIO4，常低作为 SD SPI 片选）；暂无通用输入/读取 API，RTC_INT 未使用。 |
| **PCF85063A RTC** | I2C0，地址 `0x51`，32.768 kHz 晶振 | `src/drivers/rtc.rs`、`src/logic/time_sync.rs` | **已支持**。读取/写入日期时间，是常态时钟源；NTP 同步后回写 UTC；100 ms 轮询，失败时退回单调时钟。不支持闹钟/定时器/中断。掉电保持依赖 RTC 电池。 |
| **PCM5101A DAC + NS8002 功放** | I2S0：DIN=GPIO47，BCK=GPIO48，LRCK=GPIO38 | `src/drivers/audio_out.rs`、`src/logic/mp3.rs`、`src/logic/mic.rs` | **已支持**。固定 44.1 kHz 立体声 16-bit，PSRAM 帧队列 + 循环 DMA；支持 MP3 解码播放、WAV 回放、DSP 增益/高低音/限幅/静音。NS8002 为模拟功放无软件控制；音量电位器未接 ADC。 |
| **ICS-43434 数字麦克风** | I2S1 RX：BCLK=GPIO15，WS=GPIO2，DIN=GPIO39 | `src/drivers/mic.rs`、`src/logic/mic.rs` | **已支持**。16 kHz 单声道 s16，250–5000 ms 采集，页面录 3 秒并保存 `/MIC.WAV`；首次使用时才初始化 I2S1，PSRAM 缓冲。 |
| **MicroSD 卡槽** | SPI3：CLK=GPIO14，DI=GPIO17，DO=GPIO16；CS=TCA9554 EXIO SD_D3 | `src/drivers/sd_card.rs`、`sd_fs.rs`、`sd_write.rs`、`src/logic/storage.rs` | **已支持**。基于 `embedded-sdmmc 0.10` SPI 驱动，400 kHz 探测成功后升至 10 MHz，CRC 关闭；支持 FAT32/exFAT 读写、热插拔和 30 秒存活检查；无卡时快速返回并回退内部 Flash。 |
| **W25Q128 片内 Flash** | 16 MB SPI Flash；`storage` 分区 8 MB | `src/drivers/internal_flash.rs`、`internal_fs.rs`、`src/logic/storage.rs` | **已支持**。`InternalFs` 为追加日志文件系统，支持创建/读取/覆盖/重命名/删除/目录和开机重放；无 SD 卡时作为统一储物后端，也可在 Web `/files` 中显式选择。 |
| **Wi-Fi 2.4 GHz** | ESP32-S3 内置射频 | `src/drivers/wifi.rs`、`src/logic/time_sync.rs` | **已支持**。STA + SoftAP 共存：热点 `MIRUI-WIFI` / `192.168.4.1`，支持扫描、连接、`WIFI.CFG` 持久化与清除，开机自动启动；提供配置 HTTP 页面、文件管理器、调试 API 和 NTP 校准。 |
| **Bluetooth LE 5** | ESP32-S3 内置 BLE | `src/drivers/ble.rs` | **部分支持**。Central 角色：扫描、连接、断开、保存 `BLE.CFG`、自动连接、忘记设备。尚未实现 GATT 数据读写，也未实现 peripheral/广播角色。 |
| **电池电压检测** | GPIO8 = ADC1_CH7，200k/100k 分压（×3），ETA6098 充电管理 | `src/esp/power.rs`、`src/logic/monitor.rs` | **已支持**。1 Hz 采样，16 次校准平均；二次曲线估算电量，按电压趋势判定充电/放电/满电；低于 2.5 V 判为无电池。无库仑计，ETA6098 的充电状态只接 CHG LED，未接 MCU。 |
| **USB Serial/JTAG** | 原生 USB D−/D+=GPIO19/20 | `esp-println`、`tools/openocd-mcp`、`.vscode/launch.json` | **已支持**。日志输出、espflash 烧录、OpenOCD 内置 JTAG 调试；未实现自定义 USB HID/CDC 设备协议栈。 |

### 硬件存在但无需/尚未软件驱动

- **电源与充电**：MP1605 降压（3.3 V/2 A）、ETA6098 充电管理和系统电池开关均由硬件设定，无 MCU 控制接口。
- **功放与音量**：NS8002 为模拟功放，音量电位器直连功放；固件通过 PCM5101 数字增益/限幅实现软件音量，不采样模拟旋钮。
- **按键**：RESET（CHIP_PU）、BOOT（GPIO0）为硬件下载/复位键；PWR 键和 SW1 为电源硬件开关，无用户按键驱动。
- **RTC 中断与 LCD TE**：TCA9554 的 RTC_INT 和 LCD_TE（GPIO18）存在但未接入固件逻辑。
- **UART/外部接口**：UART GPIO43/44 未启用；I2C0 GPIO10/11 已用于板载触摸、RTC 和 IO 扩展，仅适合外接 I2C 设备；28PIN 排座的普通 GPIO 未做通用 GPIO 抽象。
- **QMI8658 IMU**：V1 原理图和官方 V1 Demo 均无此芯片，固件不提供 IMU 驱动。

## 目录结构

```text
src/
├── main.rs              启动、主循环、1 Hz 快照、页面与服务接线
├── drivers/             设备驱动：显示/触摸/背光/RTC/音频/麦克风/SD/内部 Flash/WiFi/BLE
├── esp/                 板级适配：board、surface、power、I2C 总线、日志环、SRAM dump
├── logic/               纯逻辑/状态机：storage、sd_ops、sd_browser、mp3、mic、DSP、
│                        time_sync、doro、theme_cfg、debug_log、debug_ops、memdump
└── ui/
    ├── components/      共享组件：header/footer/card/button/slider/list/perf
    ├── pages/           按页面分目录：clock/list/monitor/battery/system/sd/text/mp3/
    │                    audio/fx/wifi/ble/mic/screen_test/perf
    ├── shell.rs         PageView 按需创建/销毁页面
    └── theme.rs         调色板 → mirui Theme
docs/                    Doro 格式、SD SPIs 报告、截图
tools/mcp-debug/         PC 侧调试 MCP（stdio JSON-RPC → 设备 HTTP）
tools/openocd-mcp/       OpenOCD/GDB MCP 调试工具
tools/doro/              DORO.BIN 生成器与 THEME.CFG 示例
tests/                   主机侧单元测试（InternalFs）
```

## 构建与烧录

环境：Rust 自定义工具链 `esp100`（见 `rust-toolchain.toml`）、Xtensa ESP32-S3 GCC 链接器、`espflash`。

```powershell
# 在仓库根目录（PowerShell）
cargo build --release --offline

espflash flash -p COM3 --flash-size 16mb --flash-mode dio --flash-freq 80mhz `
  --partition-table partitions.csv `
  target/xtensa-esp32s3-none-elf/release/esp32-ws-driver-mirui
```

说明：

- 必须烧录 [`partitions.csv`](partitions.csv)，其中包含内部回退所需的 8 MB `storage` 分区；`.cargo/config.toml` 的 runner 已带上 `--partition-table partitions.csv`。
- Windows 下如果 Xtensa 链接器不在 PATH 中，可设置 `RUSTFLAGS="-C linker=<esp100>/xtensa-esp-elf/bin/xtensa-esp32s3-elf-gcc.exe"` 后再构建。
- 也可以执行 `cargo run --release --offline` 使用 runner 烧录并自动进入 monitor（默认端口配置见 `.cargo/config.toml`）。
- 设备通过原生 USB Serial/JTAG 输出日志，烧录后等待串口重新枚举即可看到 `[BOOT]`、`[SD]`、`[STORAGE]` 日志。
- 可选 IRAM 优化特性：`--features mirui-iram-frame` 或 `--features mirui-iram-fast`（默认未启用）。

## 其他文档

- [`docs/doro-clock.md`](docs/doro-clock.md)：Doro 桌钟状态机、`DORO.BIN` 格式、`THEME.CFG` 键表和交互细节
- [`docs/sd-embedded-sdmmc-spi.md`](docs/sd-embedded-sdmmc-spi.md)：SD 卡 SPI 驱动迁移、CS/时钟纪律和实测矩阵
- [`docs/sd-dwmmc-pitfalls.md`](docs/sd-dwmmc-pitfalls.md)：旧 DW_MMC 方案的问题记录
- [`tools/mcp-debug/README.md`](tools/mcp-debug/README.md)：调试 MCP 工具协议、配置方法、真机联调流程
- [`tools/openocd-mcp/`](tools/openocd-mcp/)：OpenOCD MCP 服务与配置说明
- [`tools/doro/THEME.CFG.example`](tools/doro/THEME.CFG.example)：可上传的主题配置示例
