//! Board-level bring-up for the ESP32-S3-Touch-LCD-1.85C.
//!
//! Hardware dependencies (this module is the ONLY place in the firmware
//! that selects pins by number; every other module receives already-picked
//! peripheral/pin tokens):
//! - ST77916 LCD QSPI: CS=GPIO21, SCK=GPIO40, SDA0..3=GPIO46/45/42/41
//!   (TE=GPIO18 intentionally unused — esp_slint's display driver has no
//!   TE at all; a 1 Hz dashboard needs no tearing-effect sync).
//! - CST816S touch: I2C0 on GPIO10 (SCL) / GPIO11 (SDA) at 0x15,
//!   TP_INT=GPIO4, TP_RST=TCA9554 EXIO_PIN1.
//! - TCA9554PWR expander at 0x20: EXIO_PIN2 = LCD reset, EXIO_PIN1 = touch
//!   reset (shared I2C0 bus, used only during boot sequencing here).
//! - Backlight PWM: LEDC LowSpeed ch0 on GPIO5.
//! - PSRAM: octal PSRAM behind `peripherals.PSRAM`.
//!
//! Porting notes (migration): pin numbers, the TCA9554 reset sequencing
//! and heap registration order live here and nowhere else. To move to
//! another board (same controllers), change the field selections in
//! [`init`] and the inline `tca9554` module; `display`/`touch`/`backlight`
//! are generic over pin traits and need no edits. Swapping a panel or
//! touch *controller* additionally touches `surface.rs`: the concrete
//! driver fields on `BoardSurface` (`display`/`touch`/`backlight`), the
//! `BoardSurface::new` constructor, and the `flush`/`poll_event` call
//! sites that invoke those drivers — there is deliberately no trait
//! seam between surface and drivers (concrete-per-target).
//!
//! Size/flash change checklist (a different-size panel or flash part):
//! `display::LCD_WIDTH`/`LCD_HEIGHT` is the single geometry source —
//! `surface` PHYS_*/FB_LEN and `touch::TOUCH_WIDTH`/`TOUCH_HEIGHT`
//! derive from it, so change it there and grep for leftover literals
//! (incl. the desktop smoke target's mirrored `SdlSurface` size, which
//! carries a mirror-comment). For flash, update [`FLASH_TOTAL_BYTES`]
//! here and the `--flash-size` runner string in
//! `targets/esp32s3/.cargo/config.toml`.
//!
//! Heap order is deliberately INTERNAL-FIRST, then PSRAM (plan §4.6a):
//! esp_slint registers PSRAM first to reserve internal DRAM for WiFi/BLE
//! DMA (`esp_slint/bsp/src/board/mod.rs:31-34`); this build has no radio,
//! so internal-first makes the HEAP metric measure real app allocations
//! and lands early atomic-bearing allocations in DRAM. The 259,200 B
//! framebuffer still lands in PSRAM by size (first-fit) with a boot
//! assert in `surface`.
//!
//! Logging: esp_slint's bsp crate provides `esp_info!`/`esp_warn!` via
//! `#[macro_export]` (`esp_slint/bsp/src/logging.rs:33-45`); this binary
//! crate has no such macros, so these modules call `crate::dlog!`
//! (PSRAM ring + same serial emit path the esp_slint macros wrap,
//! `logging.rs:10`), with the same `[LEVEL][module]` shape.

use esp_hal::{
    delay::Delay,
    i2c::master::{Config as I2cConfig, I2c},
    peripherals::{Peripherals, ADC1, BT, DMA_CH2, FLASH, GPIO38, GPIO47, GPIO48, GPIO8, I2S0, WIFI},
    ram,
    spi::{
        master::{Config as SpiConfig, Spi},
        Mode as SpiMode,
    },
    time::Rate,
    Blocking,
};

use crate::drivers::{
    backlight::Backlight,
    display::{self, FlushHandle},
    touch::{Cst816Touch, TouchSampler},
};
use super::surface::BoardSurface;
use mirui::prelude::plugin::Plugin;
use mirui::prelude::*;

/// Flash total: the board's W25Q128 holds 16 MiB (plan §4.5). Single
/// home for this board fact — `monitor` imports it for `flash_usage`
/// and firmware `main` seeds the initial snapshot from it.
pub const FLASH_TOTAL_BYTES: u32 = 16 * 1024 * 1024;

/// Everything [`init`] built, handed to firmware `main` (wave 2 wiring).
pub struct BoardPeripherals {
    /// Fully constructed Tier-2 mirui surface (CPU1 flush handle +
    /// touch + backlight + double PSRAM framebuffers). Pass to
    /// `App::builder`.
    pub surface: BoardSurface,
    /// CPU0 end of the CPU1 flush queue (same static queue the
    /// surface submits through), for the cpu1 busy accounting in
    /// firmware `main`.
    pub flush: FlushHandle,
    /// Internal-heap free bytes captured immediately after BOTH heap
    /// registrations and BEFORE any framebuffer allocation (plan Step 3
    /// capture point) — the sampler's `heap_internal_total` source.
    pub heap_internal_total: u32,
    /// PSRAM-heap free bytes captured at the same instant (pre-framebuffer,
    /// so the framebuffers count as PSRAM-used thereafter) — the sampler's
    /// `psram_total` source.
    pub psram_total: u32,
    /// ADC1 + GPIO8 (BAT_ADC, x3 divider) for the battery reader
    /// (`power::BatteryReader`); extracted here because `init`
    /// consumes `Peripherals` whole.
    pub adc1: ADC1<'static>,
    pub gpio8: GPIO8<'static>,
    /// SD card SPI bus (SPI3: CLK=GPIO14, DI=GPIO17, DO=GPIO16;
    /// CS = TCA9554 EXIO SD_D3, held low permanently at init):
    /// `sd_card::SdProbe`.
    pub sd_spi: Spi<'static, Blocking>,
    /// I2S0 + GDMA_CH2 + PCM5101 pins (DIN/BCK/LRCK) for the mp3
    /// output stage (`drivers::audio_out::audio_out_task`).
    /// DMA_CH1 stays with the display QSPI bus.
    pub i2s0: I2S0<'static>,
    pub i2s_dma: DMA_CH2<'static>,
    pub i2s_din: GPIO47<'static>,
    pub i2s_bclk: GPIO48<'static>,
    pub i2s_ws: GPIO38<'static>,
    /// FLASH token for `power::flash_used_kib` (partition table read).
    pub flash: FLASH<'static>,
    /// WiFi radio token for `drivers::wifi` (lazy init on first
    /// entry to the WiFi debug page; the radio heap is not spent
    /// at boot).
    pub wifi: WIFI<'static>,
    /// BT radio token for `drivers::ble` (lazy init on first entry
    /// to the BLE page; the controller heap is not spent at boot).
    pub bt: BT<'static>,
}

/// Monotonic uptime in nanoseconds for mirui's clock hook
/// (`mirui::core::time::set_clock`); see plan Step 3 `clock.rs`:
/// `Instant::now().duration_since_epoch().as_micros() * 1000`
/// (esp-hal `time.rs:288`, `:488` — there is no `as_nanos` form).
pub fn board_uptime_ns() -> u64 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_micros()
        * 1000
}

/// One-shot PSRAM slice (same pattern as `drivers::wifi`'s private
/// helper): never freed, zero-filled so any `T: Sized` is sound to
/// hand out as `&'static mut [T]`. Keeps big buffers out of the
/// tight 128 KiB internal heap.
pub(crate) fn alloc_psram_slice<T>(len: usize) -> &'static mut [T] {
    let layout = alloc::alloc::Layout::array::<T>(len).expect("layout");
    let ptr = unsafe {
        esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout)
    } as *mut T;
    assert!(!ptr.is_null(), "psram slice alloc failed");
    unsafe {
        core::ptr::write_bytes(ptr as *mut u8, 0, layout.size());
        core::slice::from_raw_parts_mut(ptr, len)
    }
}

/// mirui clock wiring (plan Step 3 `clock.rs`): registers the board
/// uptime source with mirui's global clock hook and publishes a
/// `MonoClock` resource backed by it. `MonoClock::from_time_source()`
/// reads the registered source at construction.
///
/// **Inserts**
/// - resource: `MonoClock`
pub struct BoardClockPlugin;

impl<B, F> Plugin<B, F> for BoardClockPlugin
where
    B: Surface,
    F: mirui::app::RendererFactory<B>,
{
    fn build(&mut self, app: &mut App<B, F>) {
        mirui::core::time::set_clock(board_uptime_ns);
        app.add_resource(MonoClock::from_time_source());
    }
}

/// Diagnostic: aggregates FrameTimings phase averages every 30
/// operations and prints them (optimization research; remove after use).
#[derive(Default)]
pub struct PhaseLogPlugin {
    ops: u32,
    input_ns: u64,
    systems_ns: u64,
    layout_ns: u64,
    render_ns: u64,
    flush_ns: u64,
    seed_ns: u64,
    wall_ns: u64,
}

impl<B, F> Plugin<B, F> for PhaseLogPlugin
where
    B: Surface,
    F: mirui::app::RendererFactory<B>,
{
    fn build(&mut self, _app: &mut App<B, F>) {}
    fn on_timing(
        &mut self,
        _world: &mut mirui::ecs::World,
        sample: &mirui::ecs::TimingSample<'_>,
    ) {
        let phases = sample.phases;
        self.ops += 1;
        self.input_ns += phases.input_ns().unwrap_or(0);
        self.systems_ns += phases.systems_ns().unwrap_or(0);
        self.layout_ns += phases.layout_ns().unwrap_or(0);
        self.render_ns += phases.render_ns().unwrap_or(0);
        self.flush_ns += phases.flush_ns().unwrap_or(0);
        self.seed_ns += phases.seed_prev_ns().unwrap_or(0);
        self.wall_ns += sample.wall_ns.unwrap_or(0);
        if self.ops >= 30 {
            let n = u64::from(self.ops);
            crate::dlog!(
                "[PHASE] ops={} input={}us systems={}us layout={}us render={}us flush={}us seed={}us wall={}us",
                self.ops,
                self.input_ns / n / 1000,
                self.systems_ns / n / 1000,
                self.layout_ns / n / 1000,
                self.render_ns / n / 1000,
                self.flush_ns / n / 1000,
                self.seed_ns / n / 1000,
                self.wall_ns / n / 1000,
            );
            *self = Self::default();
        }
    }
}

/// One-time board bring-up, in dependency order:
/// internal heaps -> PSRAM heap -> capture totals -> `esp_rtos::start` ->
/// I2C0/TCA9554 + LCD reset -> backlight -> ST77916 panel -> touch reset
/// pulse -> CST816S -> surface (framebuffer allocation + asserts inside).
///
/// Call exactly once from firmware `main`, after `esp_hal::init` and after
/// the esp-println logger is installed, before building the mirui `App`.
/// `esp_rtos::start` is unconditional (plan §Step 3): it sets up the
/// scheduler + time driver; esp_slint's radio-feature gate
/// (`board/mod.rs:58-61`) is deliberately not copied — with no radio
/// features it would never call `start` and Embassy timers never fire.
pub fn init(peripherals: Peripherals) -> BoardPeripherals {
    crate::dlog!(
        "[INFO][{}] BOARD: initializing ESP32-S3 peripherals",
        module_path!()
    );
    // I2C0 bus for TCA9554 (boot only) then CST816S (owned by touch after
    // the reset pulse). SCL=GPIO10, SDA=GPIO11 at 400 kHz — mirror
    // esp_slint display/mod.rs:67-73.
    let mut i2c = I2c::new(
        peripherals.I2C0,
        I2cConfig::default().with_frequency(Rate::from_khz(400)),
    )
    .unwrap()
    .with_sda(peripherals.GPIO11)
    .with_scl(peripherals.GPIO10);

    tca9554::configure(&mut i2c);

    // (1) Internal heaps FIRST (plan §4.6a deviation from esp_slint's
    // PSRAM-first order; see module docs). Internal total is 122 KiB
    // (64 KiB reclaimed in dram2 + 58 KiB plain in dram_seg) so the lazy
    // WiFi bring-up fits: esp-radio needs ~50-60 KiB beyond the ~60 KiB
    // UI baseline. The plain region was 64 KiB until BLE: the BT blob +
    // trouble task storage overflowed dram_seg at link time (stack.x
    // location-counter, then the 8 KiB main-stack assert). 58 KiB was
    // measured from _bss_end (0x3fcd5856 at 44 KiB -> ~1.7 KiB stack
    // margin at 58 KiB); the BLE runner state also lives in PSRAM.
    // (72/80 KiB were tried first: with the WiFi driver's BSS the
    // main stack fell under esp-hal's 8 KiB assert / boot-guard
    // write; HTTP+DHCP buffers live in PSRAM for the same reason.)
    esp_alloc::heap_allocator!(#[ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: 58 * 1024);

    // (2) PSRAM heap (octal mode), mirroring esp_slint board/mod.rs:35-42.
    esp_alloc::psram_allocator!(
        peripherals.PSRAM,
        esp_hal::psram,
        esp_hal::psram::PsramConfig {
            mode: esp_hal::psram::PsramMode::OctalSpi,
            ram_frequency: esp_hal::psram::SpiRamFreq::Freq80m,
            ..Default::default()
        }
    );

    // (3) Capture totals NOW (pre-framebuffer) via free_caps — captured
    // values, never duplicated constants (plan Step 3, step 3).
    let heap_internal_total =
        esp_alloc::HEAP.free_caps(esp_alloc::MemoryCapability::Internal.into()) as u32;
    let psram_total =
        esp_alloc::HEAP.free_caps(esp_alloc::MemoryCapability::External.into()) as u32;
    crate::dlog!(
        "[INFO][{}] BOARD: heaps registered (internal-first), free_internal={} free_external={} bytes",
        module_path!(),
        heap_internal_total,
        psram_total
    );

    // (5) RTOS/time driver before any display/touch init (plan order).
    let timg0 = esp_hal::timer::timg::TimerGroup::new(peripherals.TIMG0);
    // esp-rtos 0.5 steals FROM_CPU_INTR0..3 internally; no
    // software-interrupt handle is passed in anymore.
    esp_rtos::start(timg0.timer0);
    crate::dlog!("[INFO][{}] BOARD: Embassy RTOS started", module_path!());

    let delay = Delay::new();


    // LCD reset via TCA9554 EXIO_PIN2 — mirror esp_slint display/mod.rs:78-81.
    delay.delay_millis(10);
    tca9554::write_output(&mut i2c, tca9554::LCD_RESET_BIT | tca9554::SD_D3_BIT);
    delay.delay_millis(50);

    // Backlight PWM (pin selected here; LEDC sequencing in `backlight`).
    // Must run after heap registration: backlight leaks its LEDC timer
    // through the heap (see backlight.rs module docs).
    let backlight = Backlight::init(peripherals.LEDC, peripherals.GPIO5);

    // ST77916 QSPI panel (pins selected here; protocol in `display`).
    let display = display::init(
        peripherals.SPI2,
        peripherals.DMA_CH1,
        peripherals.GPIO40,
        peripherals.GPIO46,
        peripherals.GPIO45,
        peripherals.GPIO42,
        peripherals.GPIO41,
        peripherals.GPIO21,
    )
    .expect("DISPLAY: ST77916 panel initialization failed");
    crate::dlog!(
        "[INFO][{}] BOARD: ST77916 panel initialized",
        module_path!()
    );

    // Touch reset pulse on EXIO_PIN1 while keeping LCD reset released,
    // then hand the I2C bus to the touch driver — mirror esp_slint
    // display/mod.rs:133-141.
    tca9554::write_output(&mut i2c, tca9554::LCD_RESET_BIT | tca9554::SD_D3_BIT);
    delay.delay_millis(10);
    tca9554::write_output(&mut i2c, tca9554::LCD_RESET_BIT | tca9554::TOUCH_RESET_BIT | tca9554::SD_D3_BIT);
    delay.delay_millis(50);

    // SD-SPI bus for embedded-sdmmc SdCard (see drivers/sd_card.rs):
    // 74+ clocks at 400 kHz with CS (EXIO SD_D3) still high, then CS
    // low for good (runtime I2C belongs to touch; SdCard frames
    // commands with 0xFF idle polling, so a permanently selected
    // card stays synced).
    let mut sd_spi = Spi::new(
        peripherals.SPI3,
        SpiConfig::default()
            .with_frequency(Rate::from_khz(400))
            .with_mode(SpiMode::_0),
    )
    .expect("SD SPI3 init failed")
    .with_sck(peripherals.GPIO14)
    .with_mosi(peripherals.GPIO17)
    .with_miso(peripherals.GPIO16);
    let _ = sd_spi.write(&[0xFF; 16]);
    tca9554::write_output(&mut i2c, tca9554::LCD_RESET_BIT | tca9554::TOUCH_RESET_BIT);

    let touch = match Cst816Touch::new(i2c, peripherals.GPIO4) {
        Ok(t) => {
            crate::dlog!(
                "[INFO][{}] BOARD: CST816S touch initialized",
                module_path!()
            );
            Some(t)
        }
        Err(e) => {
            crate::dlog!(
                "[ERROR][{}] BOARD: CST816S touch init failed ({:?}); continuing without touch",
                module_path!(),
                e
            );
            None
        }
    };

    // Move panel + touch sampler to CPU1: the flush worker owns the
    // QSPI bus and samples CST816S between jobs; CPU0 submits flush
    // jobs via the handle and drains touch edges from the queue.
    let sampler = TouchSampler::new(touch);
    let flush = display::start_flush_core(peripherals.CPU_CTRL, display, sampler);
    crate::dlog!(
        "[INFO][{}] BOARD: CPU1 flush core started",
        module_path!()
    );

    // Surface construction allocates + asserts the PSRAM framebuffer
    // (plan Option A1, §4.6f) — after the totals capture above.
    let surface = BoardSurface::new(FlushHandle(flush.0), backlight);

    BoardPeripherals {
        flush,
        surface,
        heap_internal_total,
        psram_total,
        adc1: peripherals.ADC1,
        gpio8: peripherals.GPIO8,
        sd_spi,
        i2s0: peripherals.I2S0,
        i2s_dma: peripherals.DMA_CH2,
        i2s_din: peripherals.GPIO47,
        i2s_bclk: peripherals.GPIO48,
        i2s_ws: peripherals.GPIO38,
        flash: peripherals.FLASH,
        wifi: peripherals.WIFI,
        bt: peripherals.BT,
    }
}

/// TCA9554PWR I2C GPIO expander used for board reset lines.
/// Ported verbatim from `esp_slint/bsp/src/drivers/tca9554.rs` (sole
/// deviation: `crate::dlog!` instead of the bsp `esp_info!`).
mod tca9554 {
    use esp_hal::{i2c::master::I2c, Blocking};

    pub const ADDRESS: u8 = 0x20;
    pub const LCD_RESET_BIT: u8 = 1 << 1;
    pub const TOUCH_RESET_BIT: u8 = 1 << 0;
    /// EXIO_PIN4 = SD_D3 enable (SD card slot chip-select via expander;
    /// hardware doc: EXIO_PIN4 = SD_D3). Bit position 4 - 1 = 3.
    pub const SD_D3_BIT: u8 = 1 << 3;

    const OUTPUT_REG: u8 = 0x01;
    const CONFIG_REG: u8 = 0x03;

    fn write_retry(i2c: &mut I2c<'_, Blocking>, reg: u8, value: u8) {
        let mut delay = esp_hal::delay::Delay::new();
        for attempt in 0..5 {
            match i2c.write(ADDRESS, &[reg, value]) {
                Ok(()) => return,
                Err(e) => {
                    crate::dlog!(
                        "[WARN][{}] TCA9554 write reg=0x{:02X} attempt {} failed: {:?}",
                        module_path!(),
                        reg,
                        attempt,
                        e
                    );
                    delay.delay_millis(10);
                }
            }
        }
        crate::dlog!(
            "[ERROR][{}] TCA9554 write reg=0x{:02X} gave up after retries (reset lines may be stuck)",
            module_path!(),
            reg
        );
    }

    pub fn configure(i2c: &mut I2c<'_, Blocking>) {
        write_retry(i2c, CONFIG_REG, 0x00);
        write_retry(i2c, OUTPUT_REG, SD_D3_BIT);
        crate::dlog!(
            "[INFO][{}] GPIO: TCA9554 configured at address 0x{:02X}",
            module_path!(),
            ADDRESS
        );
    }

    pub fn write_output(i2c: &mut I2c<'_, Blocking>, value: u8) {
        write_retry(i2c, OUTPUT_REG, value);
        crate::dlog!(
            "[DEBUG][{}] GPIO: TCA9554 output set to 0x{:02X}",
            module_path!(),
            value
        );
    }
}
