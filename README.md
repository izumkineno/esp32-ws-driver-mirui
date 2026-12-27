# esp32-ws-driver-mirui

Standalone ESP32-S3 firmware (mirui-core) for the Waveshare
ESP32-S3-Touch-LCD-1.85C (360x360 ST77916/CST816S). It boots into
a Doro desk-clock home page (`PAGE_CLOCK`): time polled live
from the PCF85063A RTC and NTP-calibrated (UTC+8) once WiFi is
up, an animated Doro sprite loaded from the SD card, and a
tap-to-focus large Doro with speech bubbles (8 s auto-return).
Swipe right to
reach the function list (including the resource monitor page:
dual CPU, heap, PSRAM, flash, SD card, battery); swipe left, or
tap the `< DORO` list header, to return to the clock. All UI
colors come from a configurable palette (`THEME.CFG` on the SD
card, built-in Doro midnight defaults otherwise).

Strict layering (each concern in its own folder):

- `src/drivers/` — device drivers: `display` (ST77916 QSPI),
  `touch` (CST816S), `rtc` (PCF85063A), `backlight` (LEDC),
  `mic` (ICS-43434 digital mic, I2S1 RX, lazy init),
  `sd_card` (1-bit SDMMC bitbang probe).
- `src/esp/` — ESP32-S3 platform glue: `board` (peripheral/heap/
  PSRAM init), `surface` (mirui Surface binding the drivers),
  `power` (battery ADC + flash partition table via ROM).
- `src/logic/` — application logic: `model` (snapshot + mirui
  model/handle), `monitor` (pure calculations: CPU busy %,
  battery charge curve and trend gauge), `time_sync` (RTC 10 Hz
  clock source + NTP auto-sync/write-back, UTC+8), `doro` (DORO.BIN loader +
  frame animation state machine), `theme_cfg` (`THEME.CFG`
  palette loader).
- `src/ui/` — presentation: `pages/clock` (Doro desk-clock page),
  `home` (paint-only list + monitor pages), `theme` (palette ->
  mirui Theme), `text` (5x7 bitmap glyphs), `mod` (install/font).
- `src/main.rs` — thin entry: wires esp sources through logic
  into ui, publishes a 1 Hz snapshot.

Data-source honesty notes: cpu1 is structurally 0 (single-task
firmware — only core 0's busy fraction around `try_step` is
measured); battery % is a quadratic fit over the divided ADC
voltage with a trend-based charging heuristic, not a fuel gauge;
SD capacity comes from a 1-bit GPIO bitbang probe (CMD0/8,
ACMD41, CMD2/3/9) cached on success and retried every 5 s while
absent — `none` means no card answered. Flash used is the booted
firmware partition size from the ESP partition table.

Storage routing (`logic::storage::Storage` + `partitions.csv`):
all file access goes through one facade that prefers the SD card
when mounted and transparently falls back to the internal `storage`
data partition (`InternalFs`, 0x410000..0xC10000, 8 MiB append-only
log) when no card is present. This covers remote file management,
WiFi/BLE credentials, `DEBUG.CFG`/`DEBUG.LOG`, `THEME.CFG`,
`DORO/DORO.BIN`, `MIC.WAV`, memory dumps, the on-device browser,
text viewer, and MP3 playback. Flashing must include
`--partition-table partitions.csv` (the cargo runner already passes
it); after a card insert/removal, THEME/DORO reload from the newly
preferred backend. The WiFi file manager page (`/files`) has a
`存储位置` selector: `自动` follows the SD-first/fallback route, while
`SD 卡` and `内部 Flash` explicitly target either backend (so flash
contents stay browsable and editable even while an SD card is
mounted).

Clock/theme notes: WiFi starts automatically at boot so NTP can
sync (UTC+8; servers are tried in order, refresh failures keep
the last anchor). The PCF85063A RTC is the live clock source:
`time_sync::service` polls it every 100 ms while running (the
header pill shows `RTC` until NTP syncs, then `NTP OK`), and
every NTP sync writes UTC back to the chip; if RTC polling
fails, the clock falls back to monotonic extrapolation from the
last anchor. The Doro animation
pack and the theme
file live at `/DORO/DORO.BIN` and `/THEME.CFG` on the active storage
backend (SD card when mounted, otherwise the internal fallback
partition); missing or invalid assets fall back to a procedural
placeholder and the built-in palette (`tools/doro/THEME.CFG.example`
lists all keys and defaults). Both files can be uploaded and
hot-reloaded from the host via the debug MCP tools
(`debug_doro_upload`, `debug_theme_upload`, and `debug_cmd` with
`doro_reload`/`theme_reload`); see `docs/doro-clock.md` for the
formats and behavior.

The ICS-43434 microphone (`src/drivers/mic.rs`, I2S1 RX: BCLK=GPIO15,
WS=GPIO2, DIN=GPIO39) is initialized lazily on the first capture request;
each capture runs one request-scoped DMA transfer and stops RX when its
samples are collected, with a 16 kHz mono s16 capture buffered in PSRAM
(no I2S or allocation at boot). The list row `MIC TEST` opens the loop-test
page (`src/ui/pages/mic/`): `REC` records 3 s to `/MIC.WAV` on the
active storage backend through the storage mailbox, `PLAY` streams and resamples it to the PCM5101
speaker path (`audio_out`), and `STOP`/leaving the page halts playback.
From the host, the `debug_mic` MCP tool triggers a 250..5000 ms capture,
downloads the raw PCM over the token-gated debug HTTP API, checks the
device-reported peak/RMS against the downloaded samples, and saves a WAV
under `tools/mcp-debug/.cache/`; see `tools/mcp-debug/README.md` for the
`debug_mic` protocol.

Build (PowerShell, from this directory):

```powershell
cargo build --release
espflash flash -p COM3 --flash-size 16mb --flash-mode dio --flash-freq 80mhz --partition-table partitions.csv target/xtensa-esp32s3-none-elf/release/esp32-ws-driver-mirui
```
