# esp32-ws-driver-mirui

Standalone ESP32-S3 firmware (mirui-core) for the Waveshare
ESP32-S3-Touch-LCD-1.85C (360x360 ST77916/CST816S): an interactive
function-list first page plus a resource monitor page (dual CPU,
heap, PSRAM, flash, SD card, battery).

Strict layering (each concern in its own folder):

- `src/drivers/` — device drivers: `display` (ST77916 QSPI),
  `touch` (CST816S), `backlight` (LEDC), `sd_card` (1-bit SDMMC
  bitbang probe).
- `src/esp/` — ESP32-S3 platform glue: `board` (peripheral/heap/
  PSRAM init), `surface` (mirui Surface binding the drivers),
  `power` (battery ADC + flash partition table via ROM).
- `src/logic/` — application logic: `model` (snapshot + mirui
  model/handle), `monitor` (pure calculations: CPU busy %,
  battery charge curve and trend gauge).
- `src/ui/` — presentation: `home` (paint-only list + monitor
  pages), `text` (5x7 bitmap glyphs), `mod` (install/font).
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

Build (PowerShell, from this directory):

```powershell
cargo build --release
espflash flash -p COM3 --flash-size 16mb --flash-mode dio --flash-freq 80mhz target/xtensa-esp32s3-none-elf/release/esp32-ws-driver-mirui
```
