//! Board-level bring-up for the ESP32-S3-Touch-LCD-1.85C.
//!
//! Hardware dependencies (this module is the ONLY place in the firmware
//! that selects pins by number; every other module receives already-picked
//! peripheral/pin tokens):
//! - ST77916 LCD QSPI: CS=GPIO21, SCK=GPIO40, SDA0..3=GPIO46/45/42/41
//!   (TE=GPIO18 intentionally unused — esp_slint's display driver has no
//!   TE at all; a 1 Hz dashboard needs no tearing-effect sync).
//! - CST816S touch: TP_INT=GPIO4, TP_RST=TCA9554 EXIO_PIN1; runtime
//!   I2C via the shared bus (below) at 0x15.
//! - TCA9554PWR expander at 0x20: EXIO_PIN2 = LCD reset, EXIO_PIN1 = touch
//!   reset (boot sequencing only, via the local I2C handle here).
//! - Shared I2C0 bus (`esp::i2c_bus`): GPIO10 (SCL) / GPIO11 (SDA) at
//!   400 kHz, spinlock-serialized across CPU0 and the CPU1 touch
//!   sampler. Devices: TCA9554 at 0x20 (boot only, before install),
//!   CST816S at 0x15, PCF85063A RTC at 0x51.
//! - Backlight PWM: LEDC LowSpeed ch0 on GPIO5.
//! - ICS-43434 digital mic: I2S1 RX BCLK=GPIO15, WS=GPIO2, DIN=GPIO39.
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
    peripherals::{Peripherals, ADC1, BT, DMA_CH2, DMA_CH3, FLASH, GPIO15, GPIO2, GPIO38, GPIO39, GPIO47, GPIO48, GPIO8, I2S0, I2S1, WIFI},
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
    /// ICS-43434 mic tokens (I2S1 RX: BCLK=GPIO15, WS=GPIO2,
    /// DIN=GPIO39) for the lazy `drivers::mic::mic_task`; no boot-time
    /// init, token handoff only.
    pub mic_i2s: I2S1<'static>,
    pub mic_dma: DMA_CH3<'static>,
    pub mic_bclk: GPIO15<'static>,
    pub mic_ws: GPIO2<'static>,
    pub mic_din: GPIO39<'static>,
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
/// tight 270,872 B internal heap.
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

impl Plugin for BoardClockPlugin {
    fn build(&mut self, app: &mut mirui::app::PluginContext<'_>) {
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

impl Plugin for PhaseLogPlugin {
    fn build(&mut self, _app: &mut mirui::app::PluginContext<'_>) {}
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

/// Direct allocator counters for one capability class: sums of the
/// per-region used/free/size fields esp-alloc maintains itself.
/// Nothing here is derived from a fixed total.
pub(crate) fn heap_counts(cap: esp_alloc::MemoryCapability) -> (u32, u32, u32) {
    let stats = esp_alloc::HEAP.stats();
    let (mut used, mut free, mut cap_bytes) = (0u32, 0u32, 0u32);
    for region in stats.region_stats.iter().flatten() {
        if region.capabilities.contains(cap) {
            used += region.used as u32;
            free += region.free as u32;
            cap_bytes += region.size as u32;
        }
    }
    (used, free, cap_bytes)
}

/// Single source of the internal heap arena addresses and byte
/// lengths, in registration order: reclaimed (64 KiB) first, then the
/// ordinary BSS arena (172,568 B = 128 KiB + 33,896 B freed by moving
/// WiFi perf-only IRAM code (24,232 B) and `.data` rodata.cst/switch
/// tables (9,664 B) to flash + 44,464 B from the P1/P3/P4/P2 levers
/// and Stage 4/5: 16,384 B display TX bounce, 8,192 B CPU0 stack trim,
/// 4,096 B CPU1 stack, 5,552 B for two WiFi StackResources,
/// 8,192 B from halving the display DMA TX bounce 16 KiB -> 8 KiB,
/// and 2,048 B from halving the CPU1 flush stack 4 KiB -> 2 KiB,
/// minus 36,864 B returned to the linked span for the BLE+coex BSS),
/// then the 32 KiB reclaimed D-cache arena (`.dcache_reclaimed_uninit`,
/// ESP_HAL_CONFIG_DATA_CACHE_SIZE = 32KB). Growing BSS_HEAP by the
/// original freed 33,896 B kept the CPU0 stack span at its baseline
/// ~71,192 B (measured pre-resize stack would have grown to
/// 105,096 B); the further 34,224 B growth (26,080 B of freed statics
/// incl. alignment plus the deliberate 8,192 B stack trim) trims that
/// reserve by 8,144 B to 63,048 B; Stage 4's additional 8,192 B
/// growth is funded 1:1 by the bounce shrink, leaving the CPU0
/// stack span unchanged; Stage 5's additional 2,048 B growth is
/// funded 1:1 by the CPU1 stack shrink, likewise leaving the CPU0
/// stack span unchanged (~63,032 B measured). BLE+coex added ~28.6 KiB
/// of linked BSS and shrank the CPU0 stack span to 34,408 B; trimming
/// BSS_HEAP by 36,864 B restores the span to ~71,272 B (internal heap
/// total 270,872 B). Never create references to the arenas; callers
/// receive raw pointers only.
pub(crate) fn internal_heaps() -> [(*mut u8, usize); 3] {
    #[ram(reclaimed)]
    static mut RECLAIMED_HEAP: core::mem::MaybeUninit<[u32; 64 * 1024 / 4]> =
        core::mem::MaybeUninit::uninit();
    static mut BSS_HEAP: core::mem::MaybeUninit<[u32; (128 * 1024 + 33_896 + 16_384 + 8_192 + 4_096 + 5_552 + 8_192 + 2_048 - 36_864) / 4]> =
        core::mem::MaybeUninit::uninit();
    #[link_section = ".dcache_reclaimed_uninit"]
    static mut DCACHE_HEAP: core::mem::MaybeUninit<[u32; 32 * 1024 / 4]> =
        core::mem::MaybeUninit::uninit();

    const fn parts<const N: usize>(
        p: *mut core::mem::MaybeUninit<[u32; N]>,
    ) -> (*mut u8, usize) {
        (p.cast(), core::mem::size_of::<[u32; N]>())
    }

    [
        parts(core::ptr::addr_of_mut!(RECLAIMED_HEAP)),
        parts(core::ptr::addr_of_mut!(BSS_HEAP)),
        parts(core::ptr::addr_of_mut!(DCACHE_HEAP)),
    ]
}
extern "C" {
    static _data_start: u8;
    static _stack_start_cpu0: u8;
    static _stack_end_cpu0: u8;
}

/// Non-heap internal SRAM linked between `_data_start` and
/// `_stack_start_cpu0`: data/wifi/BSS statics, alignment padding and
/// the CPU0 stack reservation, excluding the ordinary BSS heap arena
/// inside that span. The reclaimed and D-cache arenas sit outside the
/// span and are heap, so managed internal SRAM is this value plus heap
/// used.
pub(crate) fn sram_nonheap_bytes() -> u32 {
    let stack_top = core::ptr::addr_of!(_stack_start_cpu0) as u32;
    let data_start = core::ptr::addr_of!(_data_start) as u32;
    let linked = stack_top.saturating_sub(data_start);
    let (_, bss_heap_len) = internal_heaps()[1];
    linked.saturating_sub(bss_heap_len as u32)
}

/// Copy `dst.len()` bytes starting at `addr` using raw Xtensa byte
/// loads, without creating Rust references to the (possibly
/// uninitialized, non-atomic, live) source SRAM.
///
/// # Safety
/// The caller must guarantee that `[addr, addr + dst.len())` lies in
/// readable internal DRAM and that `dst` is disjoint external staging
/// that does not alias the source range.
pub(crate) unsafe fn sample_sram(addr: u32, dst: &mut [u8]) {
    for (offset, byte) in dst.iter_mut().enumerate() {
        let value: u32;
        unsafe {
            core::arch::asm!(
                "l8ui {value}, {src}, 0",
                value = out(reg) value,
                src = in(reg) addr + offset as u32,

                options(nostack, readonly)
            );
        }
        *byte = value as u8;
    }
}

/// Watermark pattern painted over unused stack at boot. Both CPU
/// stacks use it: a word still holding the pattern was never
/// touched, so used depth is measured, not estimated.
pub(crate) const STACK_PATTERN: u32 = 0xA5A5_A5A5;

/// Paint the unused CPU0 stack (below the current SP) with
/// STACK_PATTERN. Call as the first statement of main. Interrupts
/// are masked at level 5 during the fill so a firing timer cannot
/// have a live frame overwritten by the descending paint pointer.
pub(crate) fn paint_cpu0_stack() {
    let bottom = (core::ptr::addr_of!(_stack_end_cpu0) as u32 + 64 + 3) & !3;
    let top_limit = core::ptr::addr_of!(_stack_start_cpu0) as u32;
    let sp: u32;
    unsafe {
        core::arch::asm!("mov {sp}, sp", sp = out(reg) sp, options(nostack, nomem));
    }
    let top = sp.min(top_limit) & !3;
    let old_ps: u32;
    unsafe {
        core::arch::asm!("rsil {old}, 5", old = out(reg) old_ps, options(nostack, nomem));
        let mut p = bottom;
        while p < top {
            core::ptr::write_volatile(p as *mut u32, STACK_PATTERN);
            p += 4;
        }
        core::arch::asm!("wsr.ps {old}; rsync", old = in(reg) old_ps, options(nostack, nomem));
    }
}

/// Painted CPU0 stack span in bytes (guard-skipped), from linker
/// symbols — collected, not a fixed constant.
pub(crate) fn stack_cpu0_capacity_bytes() -> u32 {
    let bottom = (core::ptr::addr_of!(_stack_end_cpu0) as u32 + 64 + 3) & !3;
    let top = core::ptr::addr_of!(_stack_start_cpu0) as u32;
    top.saturating_sub(bottom)
}

/// CPU0 stack bytes ever touched: capacity minus the untouched
/// pattern run still present from the stack bottom upward.
pub(crate) fn stack_cpu0_used_bytes() -> u32 {
    let bottom = (core::ptr::addr_of!(_stack_end_cpu0) as u32 + 64 + 3) & !3;
    let cap = stack_cpu0_capacity_bytes();
    let mut p = bottom;
    while p < bottom + cap {
        let w = unsafe { core::ptr::read_volatile(p as *const u32) };
        if w != STACK_PATTERN {
            break;
        }
        p += 4;
    }
    cap.saturating_sub(p - bottom)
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
    // I2C0 for TCA9554 boot writes. After the last such write (and the
    // SD-SPI clock preamble below) the handle moves into the shared
    // bus (`esp::i2c_bus::install`) for runtime CST816S/PCF85063A use.
    let mut i2c = I2c::new(
        peripherals.I2C0,
        I2cConfig::default().with_frequency(Rate::from_khz(400)),
    )
    .unwrap()
    .with_sda(peripherals.GPIO11)
    .with_scl(peripherals.GPIO10);

    tca9554::configure(&mut i2c);

    // (1) Internal heaps FIRST (plan §4.6a deviation from esp_slint's
    // PSRAM-first order; see module docs). The main region is sized
    // 172,568 B (270,872 B internal total: 64 KiB reclaimed + 172,568 B
    // BSS + 32 KiB reclaimed D-cache at 0x3FCF0000..0x3FCF8000) so the
    // lazy WiFi bring-up fits: esp-radio needs ~50-60 KiB beyond the
    // ~60 KiB UI baseline. The earlier 209,432 B sizing left the CPU0
    // stack span at 34,408 B once BLE+coex added ~28.6 KiB of linked
    // BSS; reclaiming 36,864 B restores the span to ~71,272 B (the
    // ESP_RTOS_CONFIG_SWITCH_STACK_SIZE=1024 env also saves 2 KiB).
    // (72/80 KiB were tried first: with the WiFi driver's BSS the
    // main stack fell under esp-hal's 8 KiB assert / boot-guard
    // write; HTTP+DHCP buffers live in PSRAM for the same reason.)
    // The first extra 32 KiB over the original 64 KiB sizing was the
    // former display CHUNK_BUF, moved to PSRAM (ffe31de). Enlarging
    // this arena shrinks the remainder stack 1:1. Geometry history
    // (memdump 2026-12-26, after the T3 audio ring -> PSRAM move
    // freed 32752 B of .bss into the span): span 96040 B, measured
    // post-playback watermark peak 54604 B (headroom 40.5 KiB).
    // (Historical warning, different geometry: a +24 KiB attempt to
    // a 120 KiB arena panicked the stack guard on first MP3 decode
    // -- "Detected a write to the stack guard value on ProCpu" right
    // after "[MP3] decoder 22784B" -- against a 63288 B span; do not
    // conflate the two.)
    // mirui-iram tiers were tried here (wsesp32 recipe) and
    // reverted: BASE (15267 B actual) at a 104 KiB arena bought
    // only ~10% step time (collect over this firmware's retained
    // tree dominates, not flash fetch) for 24 KiB of heap
    // capacity. FRAME (46252 B) at a 96 KiB arena left span
    // ~57695 B < the 54108 B measured peak — first MP3 decode
    // hung the board (reproduced twice). Fast tier cannot fit
    // the 341760 B dram_seg pool at all. Tiers stay opt-in build
    // features (default off, empty rwtext hook); enabling BASE
    // requires arena <=104 KiB + post-torture re-verification.
    // Geometry before the D-cache reclaim: span 71464 B, peak 54108 B
    // (17.3 KiB margin), heap total 192 KiB (boot free ~62 KiB with
    // perf bands resident, post-playback ~33 KiB). Adding the 32 KiB
    // `.dcache_reclaimed_uninit` arena raises total capacity to
    // 224 KiB without touching the linked span; the later BSS_HEAP
    // growth by 33,896 B freed bytes (see `internal_heaps`) raises it
    // to 263,272 B, likewise preserving the stack span; the further
    // 34,224 B growth raises it to 297,496 B and reduces the CPU0
    // stack span by 8,192 B to ~63,000 B; Stage 4's bounce halving
    // raises it a further 8,192 B to 305,688 B, stack span unchanged;
    // Stage 5's CPU1 stack halving raises it a further 2,048 B to
    // 307,736 B, stack span unchanged. BLE+coex added ~28.6 KiB of
    // linked BSS (span 34,408 B); trimming BSS_HEAP by 36,864 B to
    // 172,568 B restores the CPU0 stack span to ~71,272 B and leaves
    // 270,872 B of internal heap.
    // SAFETY: the arenas from `internal_heaps` are exclusively owned by
    // the heap and registered exactly once here, before any allocation.
    for (ptr, len) in internal_heaps() {
        unsafe {
            esp_alloc::HEAP.add_region(esp_alloc::HeapRegion::new(
                ptr,
                len,
                esp_alloc::MemoryCapability::Internal.into(),
            ));
        }
    }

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

    // Touch reset pulse on EXIO_PIN1 while keeping LCD reset released.
    // The I2C handle moves into the shared bus after the SD-SPI setup
    // below, just before CST816S construction — mirror esp_slint
    // display/mod.rs:133-141.
    tca9554::write_output(&mut i2c, tca9554::LCD_RESET_BIT | tca9554::SD_D3_BIT);
    delay.delay_millis(10);
    tca9554::write_output(&mut i2c, tca9554::LCD_RESET_BIT | tca9554::TOUCH_RESET_BIT | tca9554::SD_D3_BIT);
    delay.delay_millis(50);

    // SD-SPI bus for embedded-sdmmc SdCard (see drivers/sd_card.rs):
    // 74+ clocks at 400 kHz with CS (EXIO SD_D3) still high, then CS
    // low for good (runtime I2C goes through the shared bus; SdCard
    // frames commands with 0xFF idle polling, so a permanently selected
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

    // Last TCA9554 boot write is done: hand I2C0 to the shared bus
    // (CPU0 PCF85063A RTC + CPU1 CST816S sampler) before constructing
    // touch, so every runtime transfer is lock-serialized.
    crate::esp::i2c_bus::install(i2c);

    let touch = match Cst816Touch::new(peripherals.GPIO4) {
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
        mic_i2s: peripherals.I2S1,
        mic_dma: peripherals.DMA_CH3,
        mic_bclk: peripherals.GPIO15,
        mic_ws: peripherals.GPIO2,
        mic_din: peripherals.GPIO39,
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
