//! ST77916 QSPI display driver (panel pins assigned in `board.rs`).
//!
//! Hardware dependencies: ST77916 controller on SPI2 in QSPI half-duplex
//! mode (command phase single-line, pixel phase quad), manual CS, panel
//! reset released via the TCA9554 expander before [`init`] runs
//! (`board.rs` sequences it). Transfers run on GDMA channel DMA_CH1
//! through a synchronous `SpiDmaBus` (plan B2 sync variant): the bus
//! copies each transfer into a static DRAM bounce buffer and waits
//! for completion, so PSRAM framebuffer reads still happen on-CPU
//! (cache-coherent) and only the SPI wire time is offloaded.
//!
//! Ported from `esp_slint/bsp/src/drivers/display/mod.rs` +
//! `panel_init.rs` with the Slint types, I2C/TCA9554 boot sequencing,
//! touch construction and LEDC backlight removed (those live in
//! `board.rs` / `touch.rs` / `backlight.rs` now): 3 MHz ID probe ->
//! vendor init stream (selected by register 0x04) -> 40 MHz switch
//! (`display/mod.rs:83-93,184-213`).
//!
//! Porting notes (migration): this module is generic over the SPI2 pin
//! traits, so no pin numbers appear here. [`St77916Display::write_window`]
//! streams an `RGB565Swapped` (MSB-first) framebuffer slice directly —
//! no per-pixel byte copy, unlike esp_slint's Slint-native-endian path
//! (`display/mod.rs:281-284`). Byte-order fallback if the color-bar gate
//! fails: flip MADCTL (`0x36`) BGR bit for red/blue swap, or flip the
//! surface format `RGB565Swapped`<->`RGB565` for green breakup (plan
//! §4.1) — both are one-line changes at the cited sites.

use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering},
};
use esp_hal::{
    delay::Delay,
    gpio::{
        interconnect::{PeripheralInput, PeripheralOutput},
        Level, Output, OutputConfig, OutputPin,
    },
    peripherals::{CPU_CTRL, DMA_CH1, SPI2},
    spi::master::{Address, Command, Config as SpiConfig, DataMode, Spi, SpiDma},
    system::{CpuControl, Stack},
    time::{Instant, Rate},
    Blocking,
};
use mirui::types::PhysicalRect;

pub const LCD_WIDTH: usize = 360;
pub const LCD_HEIGHT: usize = 360;

/// GDMA bounce capacities. TX holds one gather chunk (see
/// `write_window`) so pixel data issues one DMA transfer per chunk
/// of up to 11 full-width rows (360 px * 2 B = 720 B/row, 7920 B)
/// instead of one per row; RX only serves the 4-byte ID probe
/// during init. The descriptor set is auto-sized by `dma_tx_buffer!`
/// for the 8 KiB bounce (at <= 4095 B per descriptor; burst
/// alignment may shrink the per-descriptor chunk below 4095 B),
/// so the chunk-row cap above remains the binding limit.
///
/// `DMA_MAX_XFER_BYTES` is esp-hal's hard per-transfer cap:
/// `SpiDma` rejects larger writes with
/// `Error::MaxDmaTransferSizeExceeded` (`MAX_DMA_SIZE` = 32736,
/// esp-hal-1.1.1 `src/spi/master/dma.rs:29,382-384`), which is
/// *above* the 8 KiB TX bounce / 16 KiB gather capacities here.
/// Chunk row counts are therefore derived from the smallest of
/// `CHUNK_BUF_BYTES`, `DMA_TX_BUF_BYTES` and this cap, so a chunk
/// can never exceed either the gather staging or the DMA bounce
/// (and would stay under the cap if the capacities were ever
/// raised past it). At full width this gives 11 rows (33 chunks
/// per full frame).
const DMA_MAX_XFER_BYTES: usize = 32736;
const CHUNK_BUF_BYTES: usize = 16 * 1024;
const DMA_TX_BUF_BYTES: usize = 8 * 1024;
const DMA_RX_BUF_BYTES: usize = 64;

/// `write_window` gather staging (CPU1-only after the flush-core
/// handover; see the single-accessor note below): consecutive
/// framebuffer rows are copied into one chunk here, then a single
/// `half_duplex_write` hands the chunk to `SpiDma`, which copies
/// it into its internal DMA bounce buffer (esp-hal 1.3
/// `dma_tx_buffer!`). The staging buffer itself lives in PSRAM
/// (lazily allocated on first use, after board heap registration):
/// it is never DMA-accessed directly, only CPU-copied both ways
/// (fb -> staging -> bounce), so 16 KiB of internal .bss is freed
/// for the heap/stack-guard budget at the cost of one extra PSRAM
/// round-trip per gathered chunk (full-width rects stream straight
/// from fb and never touch it).
static mut CHUNK_BUF_PTR: *mut u8 = core::ptr::null_mut();

/// Single-accessor invariant for the chunk buffer: written by the
/// flush worker on CPU1 after [`start_flush_core`]; CPU0 never
/// touches it from then on (any pre-handover `write_window` call
/// during init is single-threaded). The DMA bounce
/// buffers/descriptors are owned by the `SpiDma` inside
/// `St77916Display` itself.
fn chunk_buf() -> &'static mut [u8] {
    // SAFETY: single-accessor invariant above; the pointer is set
    // once (first call) and never moved or freed.
    unsafe {
        let slot = core::ptr::addr_of_mut!(CHUNK_BUF_PTR);
        if (*slot).is_null() {
            *slot = crate::esp::board::alloc_psram_slice::<u8>(CHUNK_BUF_BYTES).as_mut_ptr();
        }
        core::slice::from_raw_parts_mut(*slot, CHUNK_BUF_BYTES)
    }
}

/// Builds the synchronous DMA bus over an already pin-routed
/// blocking SPI (all runtime + init transfers are sync-waited, so
/// single-buffer semantics are unchanged). Panics if the static
/// descriptor/buffer sets are inconsistent — a programming error,
/// not a runtime condition.
fn dma_bus(spi: Spi<'static, Blocking>, channel: DMA_CH1<'static>) -> SpiDma<'static, Blocking> {
    let tx_buf =
        esp_hal::dma_tx_buffer!(DMA_TX_BUF_BYTES).expect("DISPLAY: DMA TX buffer init failed");
    let rx_buf =
        esp_hal::dma_rx_buffer!(DMA_RX_BUF_BYTES).expect("DISPLAY: DMA RX buffer init failed");
    spi.with_dma(channel).with_buffers(rx_buf, tx_buf)
}

const LCD_OPCODE_WRITE_COMMAND: u8 = 0x02;
const LCD_OPCODE_READ_COMMAND: u8 = 0x0B;
const LCD_OPCODE_WRITE_COLOR: u8 = 0x32;

/// ST77916 QSPI panel handle. The backlight is NOT part of this struct
/// (esp_slint embedded it, `display/mod.rs:41-45`); see `backlight.rs`.
pub struct St77916Display {
    spi: SpiDma<'static, Blocking>,
    cs: Output<'static>,
}

/// Builds the SPI2 QSPI bus at the 3 MHz probe rate (pins selected in
/// `board.rs`), then probes + initializes the panel (80 MHz switch
/// inside). Assumes the LCD reset pulse already completed and the panel
/// is awake enough to answer register reads at 3 MHz (esp_slint order,
/// `display/mod.rs:83-95,133-141`).
///
/// Returns the panel-init `spi::Error` so boot code can fail loudly;
/// `Spi::new`/`apply_config` failures panic, mirroring esp_slint's
/// `unwrap()`s (`display/mod.rs:93,197`).
pub fn init(
    spi2: SPI2<'static>,
    dma_channel: DMA_CH1<'static>,
    sck: impl PeripheralOutput<'static>,
    sio0: impl PeripheralInput<'static> + PeripheralOutput<'static>,
    sio1: impl PeripheralInput<'static> + PeripheralOutput<'static>,
    sio2: impl PeripheralInput<'static> + PeripheralOutput<'static>,
    sio3: impl PeripheralInput<'static> + PeripheralOutput<'static>,
    cs: impl OutputPin + 'static,
) -> Result<St77916Display, esp_hal::spi::Error> {
    let delay = Delay::new();
    crate::dlog!(
        "[INFO][{}] DISPLAY: initializing ST77916 panel",
        module_path!()
    );

    let spi = Spi::new(
        spi2,
        // Use the low clock while probing the panel ID, then switch to 80 MHz.
        SpiConfig::default().with_frequency(Rate::from_khz(3_000)),
    )
    .unwrap()
    .with_sck(sck)
    .with_sio0(sio0)
    .with_sio1(sio1)
    .with_sio2(sio2)
    .with_sio3(sio3);
    let spi = dma_bus(spi, dma_channel);

    let cs = Output::new(cs, Level::High, OutputConfig::default());

    let mut display = St77916Display { spi, cs };
    display.initialize_panel(&delay)?;
    crate::dlog!(
        "[INFO][{}] DISPLAY: ST77916 panel initialized",
        module_path!()
    );
    Ok(display)
}

impl St77916Display {
    fn qspi_address(opcode: u8, command: u8, mode: DataMode) -> Address {
        Address::_32Bit(((opcode as u32) << 24) | ((command as u32) << 8), mode)
    }

    fn send_command(&mut self, command: u8, data: &[u8]) -> Result<(), esp_hal::spi::Error> {
        self.cs.set_low();
        let result = self.spi.half_duplex_write(
            // ST77916 command and parameter phases use one data line.
            DataMode::SingleTwoDataLines,
            Command::None,
            Self::qspi_address(
                LCD_OPCODE_WRITE_COMMAND,
                command,
                DataMode::SingleTwoDataLines,
            ),
            0,
            data,
        );
        self.cs.set_high();
        result
    }

    fn read_register(&mut self, register: u8, data: &mut [u8]) -> Result<(), esp_hal::spi::Error> {
        self.cs.set_low();
        let result = self.spi.half_duplex_read(
            DataMode::SingleTwoDataLines,
            Command::None,
            Self::qspi_address(
                LCD_OPCODE_READ_COMMAND,
                register,
                DataMode::SingleTwoDataLines,
            ),
            0,
            data,
        );
        self.cs.set_high();
        result
    }

    fn initialize_panel(&mut self, delay: &Delay) -> Result<(), esp_hal::spi::Error> {
        let mut register_data = [0u8; 4];
        let probe = self.read_register(0x04, &mut register_data);
        let command_stream = if probe.is_ok() && register_data == [0x00, 0x02, 0x7F, 0x7F] {
            crate::dlog!(
                "[INFO][{}] DISPLAY: panel-init stream NEW selected (ID register 0x04 matched)",
                module_path!()
            );
            panel_init::NEW
        } else if probe.is_err() {
            crate::dlog!(
                "[WARN][{}] DISPLAY: panel-init stream DEFAULT selected (ID probe failed: {:?})",
                module_path!(),
                probe.err()
            );
            panel_init::DEFAULT
        } else {
            crate::dlog!("[WARN][{}] DISPLAY: panel-init stream DEFAULT selected (ID register 0x04 mismatch: {:?})", module_path!(), register_data);
            panel_init::DEFAULT
        };

        self.send_command(0x01, &[])?;
        delay.delay_millis(120);
        self.spi
            .apply_config(&SpiConfig::default().with_frequency(Rate::from_khz(80_000)))
            .unwrap();

        // MADCTL 0x00 (identity orientation), COLMOD 0x55 (RGB565).
        self.send_command(0x36, &[0x00])?;
        self.send_command(0x3A, &[0x55])?;

        for init_command in panel_init::iter(command_stream) {
            self.send_command(init_command.command, init_command.data)?;
            if init_command.delay_ms != 0 {
                delay.delay_millis(init_command.delay_ms as u32);
            }
        }

        self.send_command(0x29, &[])?;
        crate::dlog!(
            "[INFO][{}] DISPLAY: panel command stream completed",
            module_path!()
        );
        Ok(())
    }

    fn set_window(
        &mut self,
        x_start: u16,
        y_start: u16,
        x_end: u16,
        y_end: u16,
    ) -> Result<(), esp_hal::spi::Error> {
        self.send_command(
            0x2A,
            &[
                (x_start >> 8) as u8,
                x_start as u8,
                (x_end >> 8) as u8,
                x_end as u8,
            ],
        )?;
        self.send_command(
            0x2B,
            &[
                (y_start >> 8) as u8,
                y_start as u8,
                (y_end >> 8) as u8,
                y_end as u8,
            ],
        )
    }

    /// Streams one physical rect of the RGB565Swapped framebuffer
    /// (`fb`, row stride = [`LCD_WIDTH`] * 2 bytes) to the panel.
    ///
    /// Per-chunk GDMA transfer (plan B2 sync): CS goes low before
    /// the 0x2C memory-write command and stays low across EVERY
    /// chunk of the rect; it goes high after the last chunk — and,
    /// on any chunk or command error, BEFORE the error propagates
    /// (mirroring esp_slint `display/mod.rs:278-299`; never leave
    /// CS low mid-rect, which would corrupt the next command).
    /// Consecutive rows are sent as one synchronous DMA transfer
    /// (`SpiDmaBus` copies the chunk into the bounce buffer and
    /// waits), so a full-width rect costs 33 transfers instead of
    /// 360. Full-width rows are contiguous in `fb` and stream
    /// straight from it; partial-width rows are gathered into
    /// `CHUNK_BUF` first.
    ///
    /// `area` must lie inside the panel (mirui clips dirty rects to
    /// `physical_size` before calling `flush`); empty rects are a no-op
    /// (the `x0 + w - 1` window math would underflow). Debug builds
    /// assert the bounds below; release builds rely on mirui clipping.
    /// CPU1 ONLY since the flush-core migration: call this only from
    /// the [`flush_worker`] loop (via [`FlushHandle::submit`]); CPU0
    /// must never call it (single-accessor invariant above). Errors
    /// propagate to the submitter as the job result — no logging on
    /// this path, because the bare CPU1 core must not touch
    /// `esp_println!` (interrupts off, cross-core logging unproven).
    pub(crate) fn write_window(
        &mut self,
        area: PhysicalRect,
        fb: &[u8],
    ) -> Result<(), esp_hal::spi::Error> {
        if area.is_empty() {
            return Ok(());
        }
        debug_assert!(
            area.x() as u32 + area.width() as u32 <= LCD_WIDTH as u32
                && area.y() as u32 + area.height() as u32 <= LCD_HEIGHT as u32,
            "DISPLAY: write_window area outside panel bounds"
        );

        let x0 = area.x() as usize;
        let y0 = area.y() as usize;
        let w = area.width() as usize;
        let h = area.height() as usize;

        self.set_window(
            x0 as u16,
            y0 as u16,
            (x0 + w - 1) as u16,
            (y0 + h - 1) as u16,
        )?;

        self.cs.set_low();
        let command_result = self.spi.half_duplex_write(
            DataMode::SingleTwoDataLines,
            Command::None,
            Self::qspi_address(LCD_OPCODE_WRITE_COLOR, 0x2C, DataMode::SingleTwoDataLines),
            0,
            &[],
        );
        if let Err(error) = command_result {
            self.cs.set_high();
            return Err(error);
        }

        let row_stride = LCD_WIDTH * 2;
        let row_bytes_len = w * 2;
        // Rows per DMA chunk. The count is derived from the smallest
        // of the gather capacity, the DMA bounce capacity and
        // esp-hal's per-transfer cap (see the const docs), so
        // `chunk_bytes` below can never exceed either buffer or
        // the cap. `w >= 1` here (non-empty rect) and post-clip
        // `w <= LCD_WIDTH`, so `row_bytes_len <= 720` and this is
        // >= 11 in practice; `max(1, ..)` only guards the division.
        let rows_per_chunk = core::cmp::min(
            core::cmp::min(CHUNK_BUF_BYTES, DMA_TX_BUF_BYTES),
            DMA_MAX_XFER_BYTES,
        ) / row_bytes_len;
        let rows_per_chunk = rows_per_chunk.max(1);
        let chunk_buf = chunk_buf();
        let mut row = 0usize;
        while row < h {
            let chunk_rows = core::cmp::min(rows_per_chunk, h - row);
            let chunk_bytes = chunk_rows * row_bytes_len;
            // Full-width rects are contiguous in `fb`: stream the span
            // straight from the framebuffer (the bus still copies it
            // into the bounce, but the gather copy is skipped).
            let contiguous = x0 == 0 && w == LCD_WIDTH;
            let write_result = if contiguous {
                let start = (y0 + row) * row_stride;
                self.spi.half_duplex_write(
                    DataMode::Quad,
                    Command::None,
                    Address::None,
                    0,
                    &fb[start..start + chunk_bytes],
                )
            } else {
                for i in 0..chunk_rows {
                    let row_start = (y0 + row + i) * row_stride + x0 * 2;
                    chunk_buf[i * row_bytes_len..(i + 1) * row_bytes_len]
                        .copy_from_slice(&fb[row_start..row_start + row_bytes_len]);
                }
                self.spi.half_duplex_write(
                    DataMode::Quad,
                    Command::None,
                    Address::None,
                    0,
                    &chunk_buf[..chunk_bytes],
                )
            };
            if let Err(error) = write_result {
                self.cs.set_high();
                return Err(error);
            }
            row += chunk_rows;
        }

        self.cs.set_high();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// CPU1 flush core: single-slot SPSC queue over the same synchronous
// `write_window` loop, moved wholesale onto the app core.
//
// Protocol (one job in flight at most):
// - CPU0 producer (`submit`): writes the job, then `pending` Release.
// - CPU1 consumer (`flush_worker`): Acquire-loads `pending`, reads the
//   job, runs every rect through `write_window` in order (stopping at
//   the first error; no SPI traffic is inserted between jobs), then
//   Release-stores the outcome into `done` (0 none / 1 ok / 2 err).
// - CPU0 consumer (`poll_done`/`wait_done`): Acquire-swaps `done` back
//   to 0 and maps it to `Option<Result>`. Only after that take may the
//   producer write the next job — that is what makes the plain
//   `UnsafeCell<FlushJob>` race-free without locks.
// The worker is a bare loop: no embassy/esp_rtos, no `esp_println!`;
// only atomics, `spin_loop` and `Instant::now()` (systimer register
// reads on ESP32-S3; the timestamp scaler is written once by
// `esp_hal::init` on CPU0 before CPU1 starts and read-only after).
// ---------------------------------------------------------------------------

/// Framebuffer length in bytes, derived from the panel geometry
/// (the worker rebuilds `&[u8]` of exactly this length from the raw
/// PSRAM pointer carried in each job).
pub const FB_LEN: usize = LCD_WIDTH * LCD_HEIGHT * 2;
/// Maximum rects per flush job (queue slot capacity).
pub const FLUSH_MAX_RECTS: usize = 8;
/// CPU1 stack size. The worker's live frames are shallow
/// (`write_window` stages chunks in the PSRAM chunk buffer, not on
/// the stack; measured high-water is ~1 KiB — 1024 B used of the
/// previous 4 KiB stack), so the esp-hal example's 8 KiB can be
/// quartered to 2 KiB. Kept only while the 8-rect full-flush and
/// error-path torture gate holds the watermark at <= ~1.5 KiB,
/// leaving ~512 B+ headroom; any regression reverts to 4 KiB.
pub(crate) const FLUSH_CORE_STACK_BYTES: usize = 2048;

const FLUSH_DONE_NONE: u8 = 0;
const FLUSH_DONE_OK: u8 = 1;
const FLUSH_DONE_ERR: u8 = 2;

/// One flush job: PSRAM framebuffer address (`*mut u8 as usize`,
/// stored so the slot stays a plain-word copy) plus up to
/// [`FLUSH_MAX_RECTS`] rects as `(x0, y0, w, h)` — the same meaning
/// as `write_window`'s `PhysicalRect` fields.
struct FlushJob {
    fb: usize,
    n_rects: u8,
    rects: [(u16, u16, u16, u16); FLUSH_MAX_RECTS],
}

/// Single-slot SPSC queue (see the protocol note above). Lives in
/// one `static mut`, mirroring the DMA bounce statics.
pub struct FlushQueue {
    job: UnsafeCell<FlushJob>,
    pending: AtomicBool,
    done: AtomicU8,
    busy_us: AtomicU32,
    last_flush_us: AtomicU32,
    error_count: AtomicU32,
}

// SAFETY: `job` is only touched under the pending/done atomic
// handshake (producer writes while `done == 0` and no job is in
// flight; worker reads after Acquire-loading `pending` and before
// Release-storing `done`), so concurrent `&FlushQueue` sharing
// across cores cannot alias the slot unsynchronized.
unsafe impl Sync for FlushQueue {}

static mut FLUSH_QUEUE: FlushQueue = FlushQueue {
    job: UnsafeCell::new(FlushJob {
        fb: 0,
        n_rects: 0,
        rects: [(0, 0, 0, 0); FLUSH_MAX_RECTS],
    }),
    pending: AtomicBool::new(false),
    done: AtomicU8::new(FLUSH_DONE_NONE),
    busy_us: AtomicU32::new(0),
    last_flush_us: AtomicU32::new(0),
    error_count: AtomicU32::new(0),
};

static mut FLUSH_CORE_STACK: Stack<FLUSH_CORE_STACK_BYTES> = Stack::new();

/// CPU0-side handle to the flush queue. Single producer: call
/// `submit` only from one context, and only after the previous job
/// was taken via `poll_done`/`wait_done`.
pub struct FlushHandle(pub &'static FlushQueue);

impl FlushHandle {
    /// Queues one flush job and returns immediately. `rects` holds
    /// at most [`FLUSH_MAX_RECTS`] panel-clipped `(x0, y0, w, h)`
    /// rects; `fb` is the PSRAM framebuffer as `*mut u8 as usize`
    /// and must stay alive + unmodified until the job is taken.
    /// Precondition: the previous job's result has been taken
    /// (via `wait_done`/`poll_done`) before resubmitting — the
    /// assert below catches the finished-but-untaken case.
    pub fn submit(&self, fb: usize, rects: &[(u16, u16, u16, u16)]) {
        assert!(
            rects.len() <= FLUSH_MAX_RECTS,
            "DISPLAY: flush job exceeds FLUSH_MAX_RECTS"
        );
        assert_eq!(
            self.0.done.load(Ordering::Acquire),
            FLUSH_DONE_NONE,
            "DISPLAY: submit while previous flush job not taken"
        );
        let n = rects.len();
        // SAFETY: single producer + previous result taken
        // (precondition), so the worker is not reading the slot.
        let job = unsafe { &mut *self.0.job.get() };
        job.fb = fb;
        job.n_rects = n as u8;
        job.rects[..n].copy_from_slice(rects);
        self.0.pending.store(true, Ordering::Release);
    }

    /// Non-blocking result take: `None` = no job finished yet (or
    /// the result was already taken); `Some(Ok(()))` / `Some(Err(()))`
    /// = the finished job's outcome, consumed exactly once.
    pub fn poll_done(&self) -> Option<Result<(), ()>> {
        match self.0.done.swap(FLUSH_DONE_NONE, Ordering::Acquire) {
            FLUSH_DONE_NONE => None,
            FLUSH_DONE_OK => Some(Ok(())),
            _ => Some(Err(())),
        }
    }

    /// Spins (`spin_loop`) until the in-flight job's result lands,
    /// then returns it (consuming the `done` state like `poll_done`).
    pub fn wait_done(&self) -> Result<(), ()> {
        loop {
            if let Some(result) = self.poll_done() {
                return result;
            }
            core::hint::spin_loop();
        }
    }

    /// Cumulative CPU1 busy time (microseconds) across finished jobs.
    pub fn busy_us(&self) -> u64 {
        // u32-backed counter (Xtensa has no AtomicU64); wraps every
        // ~71 min of busy time — callers must delta in wrapping space.
        self.0.busy_us.load(Ordering::Relaxed) as u64
    }

    /// Duration (microseconds) of the most recent finished job.
    pub fn last_flush_us(&self) -> u64 {
        self.0.last_flush_us.load(Ordering::Relaxed) as u64
    }

    /// Number of failed jobs since boot.
    pub fn error_count(&self) -> u32 {
        self.0.error_count.load(Ordering::Relaxed)
    }
}

/// Ownership-transfer wrapper for the display hand-off below.
struct DisplayTransfer(St77916Display);

// SAFETY: sound under the single-accessor invariant — the display
// is moved wholesale into the CPU1 closure before the core starts
// (the `start_app_core` entry-pointer Release/Acquire pair orders
// the hand-off), is never touched from CPU0 again, and its
// `&'static mut` DMA views (`TX_BOUNCE`, descriptor sets) have no
// other accessor after that point. It is also never dropped on
// CPU1 (the worker loop is diverging), so no peripheral-guard
// teardown runs on the bare core. If `St77916Display` itself
// proves `Send`, this wrapper is a no-op and can be dropped.
unsafe impl Send for DisplayTransfer {}

/// Starts CPU1 as the flush core, taking exclusive ownership of an
/// already-initialized `display` (panel init, including its probe
/// commands, stays on CPU0 in [`init`]). Call exactly once, after
/// `esp_hal::init`. The returned handle is the only way CPU0 talks
/// to the panel afterwards.
pub fn start_flush_core(
    cpu_ctrl: CPU_CTRL<'static>,
    display: St77916Display,
    sampler: crate::drivers::touch::TouchSampler<'static>,
) -> FlushHandle {
    // SAFETY: called once before any other access; the queue and
    // stack statics are single-instance by design (a second call
    // fails in `start_app_core` with `CoreAlreadyRunning`).
    let queue: &'static FlushQueue = unsafe { &*core::ptr::addr_of_mut!(FLUSH_QUEUE) };
    let stack = unsafe { &mut *core::ptr::addr_of_mut!(FLUSH_CORE_STACK) };
 // Paint the whole CPU1 stack before the worker starts: the
 // watermark scan in flush_stack_used_bytes then measures the
 // deepest touch directly.
 for i in 0..FLUSH_CORE_STACK_BYTES / 4 {
 unsafe {
 core::ptr::write_volatile(stack.bottom().add(i), crate::esp::board::STACK_PATTERN);
 }
 }
    let transfer = DisplayTransfer(display);
    let mut cpu_control = CpuControl::new(cpu_ctrl);
    let guard = cpu_control
        .start_app_core(stack, move || {
            flush_worker(queue, transfer.0, sampler);
        })
        .expect("DISPLAY: failed to start CPU1 flush core");
    // The worker runs for the lifetime of the firmware; forgetting
    // the guard keeps CPU1 unparked (dropping it would park the
    // flush core with no way to hand the display back).
    core::mem::forget(guard);
    FlushHandle(queue)
}

/// CPU1 flush-worker stack bytes ever touched (high-water:
/// capacity minus everything above the top of the longest
/// untouched watermark run). Diagnostic read only; the worker
/// owns the stack, scanned words are read_volatile so no
/// reference to live frames is created.
///
/// The scan cannot stop at the first non-pattern word from the
/// bottom: esp-hal's stack-bottom guard / entry-closure area
/// sits at the low end (the upward scan used to stop there, at
/// offset ~60, and report ~8 KiB used for a ~1 KiB high-water).
/// The untouched region is instead the *longest* contiguous run
/// of `STACK_PATTERN` words anywhere in the stack — between
/// that low guard area and the deepest live frame — so the
/// used bytes are capacity minus `end_of_longest_run * 4` (the
/// active frames lie above the run). Runs shorter than 16
/// words are treated as coincidental pattern words in live
/// data, not an untouched gap: then the full capacity is
/// returned as a conservative fallback.
pub(crate) fn flush_stack_used_bytes() -> u32 {
    let base = core::ptr::addr_of!(FLUSH_CORE_STACK) as *const u32;
    let pattern = crate::esp::board::STACK_PATTERN;
    let total_words = (FLUSH_CORE_STACK_BYTES / 4) as u32;
    let mut longest_len = 0u32;
    let mut longest_end = 0u32;
    let mut run_len = 0u32;
    for i in 0..total_words {
        let w = unsafe { core::ptr::read_volatile(base.add(i as usize)) };
        if w == pattern {
            run_len += 1;
            if run_len > longest_len {
                longest_len = run_len;
                longest_end = i + 1;
            }
        } else {
            run_len = 0;
        }
    }
    if longest_len < 16 {
        return FLUSH_CORE_STACK_BYTES as u32;
    }
    (FLUSH_CORE_STACK_BYTES as u32).saturating_sub(longest_end * 4)
}

/// CPU1 worker: spin-wait for jobs, flush them one by one. Never
/// returns. No logging, no embassy/rtos APIs — atomics and
/// `Instant::now()` only (see the systimer note above).
fn flush_worker(
    queue: &'static FlushQueue,
    mut display: St77916Display,
    mut sampler: crate::drivers::touch::TouchSampler<'static>,
) -> ! {
    let tq = crate::drivers::touch::touch_queue();
    let mut last_sample_us = Instant::now().duration_since_epoch().as_micros();
    loop {
        if !queue.pending.load(Ordering::Acquire) {
            // Idle between flush jobs: sample touch on CPU1 (~1 ms
            // cadence) so edge-detection latency no longer depends
            // on CPU0's step rate. During a job (~8 ms SPI writes)
            // sampling pauses; CST816S holds the contact level, so
            // edges land on the next tick instead of being lost.
            let now_us = Instant::now().duration_since_epoch().as_micros();
            if now_us.saturating_sub(last_sample_us) >= 1_000 {
                sampler.sample(tq);
                last_sample_us = now_us;
            }
            core::hint::spin_loop();
            continue;
        }
        queue.pending.store(false, Ordering::Relaxed);
        // Copy the job out first; the producer cannot overwrite the
        // slot until we Release-store `done` below and CPU0 takes it.
        let (fb_addr, n_rects, rects) = unsafe {
            let job = &*queue.job.get();
            (
                job.fb,
                (job.n_rects as usize).min(FLUSH_MAX_RECTS),
                job.rects,
            )
        };
        let t0 = Instant::now().duration_since_epoch().as_micros();
        // Validate every rect up front: a bad rect must fail the job
        // before any SPI traffic (and must never panic this bare
        // core via out-of-panel slicing in `write_window`).
        let mut areas = [PhysicalRect::EMPTY; FLUSH_MAX_RECTS];
        let mut ok = n_rects == 0 || fb_addr != 0;
        if ok {
            for (slot, &(x, y, w, h)) in areas[..n_rects].iter_mut().zip(rects.iter()) {
                let inside = x as u32 + w as u32 <= LCD_WIDTH as u32
                    && y as u32 + h as u32 <= LCD_HEIGHT as u32;
                match PhysicalRect::new(x, y, w, h) {
                    Some(area) if inside => *slot = area,
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if ok && n_rects > 0 {
            // SAFETY: producer guarantees the framebuffer is a live
            // `FB_LEN` PSRAM allocation, unmodified until this job's
            // `done` is taken on CPU0.
            let fb =
                unsafe { core::slice::from_raw_parts(fb_addr as *const u8, FB_LEN) };
            for area in &areas[..n_rects] {
                if display.write_window(*area, fb).is_err() {
                    ok = false;
                    break;
                }
            }
        }
        let elapsed = Instant::now()
            .duration_since_epoch()
            .as_micros()
            .saturating_sub(t0);
        // Stats first (Relaxed), outcome last (Release): a CPU0
        // observer that Acquire-takes `done` sees fresh counters.
        let elapsed32 = elapsed.min(u32::MAX as u64) as u32;
        queue.last_flush_us.store(elapsed32, Ordering::Relaxed);
        queue.busy_us.fetch_add(elapsed32, Ordering::Relaxed);
        if !ok {
            queue.error_count.fetch_add(1, Ordering::Relaxed);
        }
        queue.done.store(
            if ok {
                FLUSH_DONE_OK
            } else {
                FLUSH_DONE_ERR
            },
            Ordering::Release,
        );
    }
}

/// Packed ST77916 vendor initialization sequences, copied verbatim from
/// `esp_slint/bsp/src/drivers/display/panel_init.rs` (records encoded as
/// `command, data_len | 0x80_if_delay, data..., delay_ms_le_if_present`).
/// Inlined here (rather than a sibling `panel_init.rs` file) to keep the
/// firmware driver set flat: board/display/touch/backlight/surface.
mod panel_init {
    #[derive(Clone, Copy)]
    pub(crate) struct InitCommand<'a> {
        pub(crate) command: u8,
        pub(crate) data: &'a [u8],
        pub(crate) delay_ms: u16,
    }

    pub(crate) struct InitCommandIter<'a> {
        bytes: &'a [u8],
        offset: usize,
    }

    pub(crate) fn iter(bytes: &'static [u8]) -> InitCommandIter<'static> {
        InitCommandIter { bytes, offset: 0 }
    }

    impl<'a> Iterator for InitCommandIter<'a> {
        type Item = InitCommand<'a>;

        fn next(&mut self) -> Option<Self::Item> {
            let command = *self.bytes.get(self.offset)?;
            let flags = *self.bytes.get(self.offset + 1)?;
            self.offset += 2;

            let data_len = (flags & 0x7F) as usize;
            let data_start = self.offset;
            let data_end = data_start.checked_add(data_len)?;
            let data = self.bytes.get(data_start..data_end)?;
            self.offset = data_end;

            let delay_ms = if flags & 0x80 != 0 {
                let delay_end = self.offset.checked_add(2)?;
                let delay = self.bytes.get(self.offset..delay_end)?;
                self.offset = delay_end;
                u16::from_le_bytes([delay[0], delay[1]])
            } else {
                0
            };

            Some(InitCommand {
                command,
                data,
                delay_ms,
            })
        }
    }

    pub(crate) static DEFAULT: &[u8] = &[
        0xF0, 0x01, 0x28, 0xF2, 0x01, 0x28, 0x7C, 0x01, 0xD1, 0x83, 0x01, 0xE0, 0x84, 0x01, 0x61,
        0xF2, 0x01, 0x82, 0xF0, 0x01, 0x00, 0xF0, 0x01, 0x01, 0xF1, 0x01, 0x01, 0xB0, 0x01, 0x49,
        0xB1, 0x01, 0x4A, 0xB2, 0x01, 0x1F, 0xB4, 0x01, 0x46, 0xB5, 0x01, 0x34, 0xB6, 0x01, 0xD5,
        0xB7, 0x01, 0x30, 0xB8, 0x01, 0x04, 0xBA, 0x01, 0x00, 0xBB, 0x01, 0x08, 0xBC, 0x01, 0x08,
        0xBD, 0x01, 0x00, 0xC0, 0x01, 0x80, 0xC1, 0x01, 0x10, 0xC2, 0x01, 0x37, 0xC3, 0x01, 0x80,
        0xC4, 0x01, 0x10, 0xC5, 0x01, 0x37, 0xC6, 0x01, 0xA9, 0xC7, 0x01, 0x41, 0xC8, 0x01, 0x01,
        0xC9, 0x01, 0xA9, 0xCA, 0x01, 0x41, 0xCB, 0x01, 0x01, 0xD0, 0x01, 0x91, 0xD1, 0x01, 0x68,
        0xD2, 0x01, 0x68, 0xF5, 0x02, 0x00, 0xA5, 0xF1, 0x01, 0x10, 0xF0, 0x01, 0x00, 0xF0, 0x01,
        0x02, 0xE0, 0x0E, 0x70, 0x09, 0x12, 0x0C, 0x0B, 0x27, 0x38, 0x54, 0x4E, 0x19, 0x15, 0x15,
        0x2C, 0x2F, 0xE1, 0x0E, 0x70, 0x08, 0x11, 0x0C, 0x0B, 0x27, 0x38, 0x43, 0x4C, 0x18, 0x14,
        0x14, 0x2B, 0x2D, 0xF0, 0x01, 0x10, 0xF3, 0x01, 0x10, 0xE0, 0x01, 0x08, 0xE1, 0x01, 0x00,
        0xE2, 0x01, 0x0B, 0xE3, 0x01, 0x00, 0xE4, 0x01, 0xE0, 0xE5, 0x01, 0x06, 0xE6, 0x01, 0x21,
        0xE7, 0x01, 0x00, 0xE8, 0x01, 0x05, 0xE9, 0x01, 0x82, 0xEA, 0x01, 0xDF, 0xEB, 0x01, 0x89,
        0xEC, 0x01, 0x20, 0xED, 0x01, 0x14, 0xEE, 0x01, 0xFF, 0xEF, 0x01, 0x00, 0xF8, 0x01, 0xFF,
        0xF9, 0x01, 0x00, 0xFA, 0x01, 0x00, 0xFB, 0x01, 0x30, 0xFC, 0x01, 0x00, 0xFD, 0x01, 0x00,
        0xFE, 0x01, 0x00, 0xFF, 0x01, 0x00, 0x60, 0x01, 0x42, 0x61, 0x01, 0xE0, 0x62, 0x01, 0x40,
        0x63, 0x01, 0x40, 0x64, 0x01, 0x02, 0x65, 0x01, 0x00, 0x66, 0x01, 0x40, 0x67, 0x01, 0x03,
        0x68, 0x01, 0x00, 0x69, 0x01, 0x00, 0x6A, 0x01, 0x00, 0x6B, 0x01, 0x00, 0x70, 0x01, 0x42,
        0x71, 0x01, 0xE0, 0x72, 0x01, 0x40, 0x73, 0x01, 0x40, 0x74, 0x01, 0x02, 0x75, 0x01, 0x00,
        0x76, 0x01, 0x40, 0x77, 0x01, 0x03, 0x78, 0x01, 0x00, 0x79, 0x01, 0x00, 0x7A, 0x01, 0x00,
        0x7B, 0x01, 0x00, 0x80, 0x01, 0x38, 0x81, 0x01, 0x00, 0x82, 0x01, 0x04, 0x83, 0x01, 0x02,
        0x84, 0x01, 0xDC, 0x85, 0x01, 0x00, 0x86, 0x01, 0x00, 0x87, 0x01, 0x00, 0x88, 0x01, 0x38,
        0x89, 0x01, 0x00, 0x8A, 0x01, 0x06, 0x8B, 0x01, 0x02, 0x8C, 0x01, 0xDE, 0x8D, 0x01, 0x00,
        0x8E, 0x01, 0x00, 0x8F, 0x01, 0x00, 0x90, 0x01, 0x38, 0x91, 0x01, 0x00, 0x92, 0x01, 0x08,
        0x93, 0x01, 0x02, 0x94, 0x01, 0xE0, 0x95, 0x01, 0x00, 0x96, 0x01, 0x00, 0x97, 0x01, 0x00,
        0x98, 0x01, 0x38, 0x99, 0x01, 0x00, 0x9A, 0x01, 0x0A, 0x9B, 0x01, 0x02, 0x9C, 0x01, 0xE2,
        0x9D, 0x01, 0x00, 0x9E, 0x01, 0x00, 0x9F, 0x01, 0x00, 0xA0, 0x01, 0x38, 0xA1, 0x01, 0x00,
        0xA2, 0x01, 0x03, 0xA3, 0x01, 0x02, 0xA4, 0x01, 0xDB, 0xA5, 0x01, 0x00, 0xA6, 0x01, 0x00,
        0xA7, 0x01, 0x00, 0xA8, 0x01, 0x38, 0xA9, 0x01, 0x00, 0xAA, 0x01, 0x05, 0xAB, 0x01, 0x02,
        0xAC, 0x01, 0xDD, 0xAD, 0x01, 0x00, 0xAE, 0x01, 0x00, 0xAF, 0x01, 0x00, 0xB0, 0x01, 0x38,
        0xB1, 0x01, 0x00, 0xB2, 0x01, 0x07, 0xB3, 0x01, 0x02, 0xB4, 0x01, 0xDF, 0xB5, 0x01, 0x00,
        0xB6, 0x01, 0x00, 0xB7, 0x01, 0x00, 0xB8, 0x01, 0x38, 0xB9, 0x01, 0x00, 0xBA, 0x01, 0x09,
        0xBB, 0x01, 0x02, 0xBC, 0x01, 0xE1, 0xBD, 0x01, 0x00, 0xBE, 0x01, 0x00, 0xBF, 0x01, 0x00,
        0xC0, 0x01, 0x22, 0xC1, 0x01, 0xAA, 0xC2, 0x01, 0x65, 0xC3, 0x01, 0x74, 0xC4, 0x01, 0x47,
        0xC5, 0x01, 0x56, 0xC6, 0x01, 0x00, 0xC7, 0x01, 0x88, 0xC8, 0x01, 0x99, 0xC9, 0x01, 0x33,
        0xD0, 0x01, 0x11, 0xD1, 0x01, 0xAA, 0xD2, 0x01, 0x65, 0xD3, 0x01, 0x74, 0xD4, 0x01, 0x47,
        0xD5, 0x01, 0x56, 0xD6, 0x01, 0x00, 0xD7, 0x01, 0x88, 0xD8, 0x01, 0x99, 0xD9, 0x01, 0x33,
        0xF3, 0x01, 0x01, 0xF0, 0x01, 0x00, 0x21, 0x00, 0x11, 0x80, 0x78, 0x00, 0x29, 0x00,
    ];

    pub(crate) static NEW: &[u8] = &[
        0xF0, 0x01, 0x28, 0xF2, 0x01, 0x28, 0x73, 0x01, 0xF0, 0x7C, 0x01, 0xD1, 0x83, 0x01, 0xE0,
        0x84, 0x01, 0x61, 0xF2, 0x01, 0x82, 0xF0, 0x01, 0x00, 0xF0, 0x01, 0x01, 0xF1, 0x01, 0x01,
        0xB0, 0x01, 0x56, 0xB1, 0x01, 0x4D, 0xB2, 0x01, 0x24, 0xB4, 0x01, 0x87, 0xB5, 0x01, 0x44,
        0xB6, 0x01, 0x8B, 0xB7, 0x01, 0x40, 0xB8, 0x01, 0x86, 0xBA, 0x01, 0x00, 0xBB, 0x01, 0x08,
        0xBC, 0x01, 0x08, 0xBD, 0x01, 0x00, 0xC0, 0x01, 0x80, 0xC1, 0x01, 0x10, 0xC2, 0x01, 0x37,
        0xC3, 0x01, 0x80, 0xC4, 0x01, 0x10, 0xC5, 0x01, 0x37, 0xC6, 0x01, 0xA9, 0xC7, 0x01, 0x41,
        0xC8, 0x01, 0x01, 0xC9, 0x01, 0xA9, 0xCA, 0x01, 0x41, 0xCB, 0x01, 0x01, 0xD0, 0x01, 0x91,
        0xD1, 0x01, 0x68, 0xD2, 0x01, 0x68, 0xF5, 0x02, 0x00, 0xA5, 0xDD, 0x01, 0x4F, 0xDE, 0x01,
        0x4F, 0xF1, 0x01, 0x10, 0xF0, 0x01, 0x00, 0xF0, 0x01, 0x02, 0xE0, 0x0E, 0xF0, 0x0A, 0x10,
        0x09, 0x09, 0x36, 0x35, 0x33, 0x4A, 0x29, 0x15, 0x15, 0x2E, 0x34, 0xE1, 0x0E, 0xF0, 0x0A,
        0x0F, 0x08, 0x08, 0x05, 0x34, 0x33, 0x4A, 0x39, 0x15, 0x15, 0x2D, 0x33, 0xF0, 0x01, 0x10,
        0xF3, 0x01, 0x10, 0xE0, 0x01, 0x07, 0xE1, 0x01, 0x00, 0xE2, 0x01, 0x00, 0xE3, 0x01, 0x00,
        0xE4, 0x01, 0xE0, 0xE5, 0x01, 0x06, 0xE6, 0x01, 0x21, 0xE7, 0x01, 0x01, 0xE8, 0x01, 0x05,
        0xE9, 0x01, 0x02, 0xEA, 0x01, 0xDA, 0xEB, 0x01, 0x00, 0xEC, 0x01, 0x00, 0xED, 0x01, 0x0F,
        0xEE, 0x01, 0x00, 0xEF, 0x01, 0x00, 0xF8, 0x01, 0x00, 0xF9, 0x01, 0x00, 0xFA, 0x01, 0x00,
        0xFB, 0x01, 0x00, 0xFC, 0x01, 0x00, 0xFD, 0x01, 0x00, 0xFE, 0x01, 0x00, 0xFF, 0x01, 0x00,
        0x60, 0x01, 0x40, 0x61, 0x01, 0x04, 0x62, 0x01, 0x00, 0x63, 0x01, 0x42, 0x64, 0x01, 0xD9,
        0x65, 0x01, 0x00, 0x66, 0x01, 0x00, 0x67, 0x01, 0x00, 0x68, 0x01, 0x00, 0x69, 0x01, 0x00,
        0x6A, 0x01, 0x00, 0x6B, 0x01, 0x00, 0x70, 0x01, 0x40, 0x71, 0x01, 0x03, 0x72, 0x01, 0x00,
        0x73, 0x01, 0x42, 0x74, 0x01, 0xD8, 0x75, 0x01, 0x00, 0x76, 0x01, 0x00, 0x77, 0x01, 0x00,
        0x78, 0x01, 0x00, 0x79, 0x01, 0x00, 0x7A, 0x01, 0x00, 0x7B, 0x01, 0x00, 0x80, 0x01, 0x48,
        0x81, 0x01, 0x00, 0x82, 0x01, 0x06, 0x83, 0x01, 0x02, 0x84, 0x01, 0xD6, 0x85, 0x01, 0x04,
        0x86, 0x01, 0x00, 0x87, 0x01, 0x00, 0x88, 0x01, 0x48, 0x89, 0x01, 0x00, 0x8A, 0x01, 0x08,
        0x8B, 0x01, 0x02, 0x8C, 0x01, 0xD8, 0x8D, 0x01, 0x04, 0x8E, 0x01, 0x00, 0x8F, 0x01, 0x00,
        0x90, 0x01, 0x48, 0x91, 0x01, 0x00, 0x92, 0x01, 0x0A, 0x93, 0x01, 0x02, 0x94, 0x01, 0xDA,
        0x95, 0x01, 0x04, 0x96, 0x01, 0x00, 0x97, 0x01, 0x00, 0x98, 0x01, 0x48, 0x99, 0x01, 0x00,
        0x9A, 0x01, 0x0C, 0x9B, 0x01, 0x02, 0x9C, 0x01, 0xDC, 0x9D, 0x01, 0x04, 0x9E, 0x01, 0x00,
        0x9F, 0x01, 0x00, 0xA0, 0x01, 0x48, 0xA1, 0x01, 0x00, 0xA2, 0x01, 0x05, 0xA3, 0x01, 0x02,
        0xA4, 0x01, 0xD5, 0xA5, 0x01, 0x04, 0xA6, 0x01, 0x00, 0xA7, 0x01, 0x00, 0xA8, 0x01, 0x48,
        0xA9, 0x01, 0x00, 0xAA, 0x01, 0x07, 0xAB, 0x01, 0x02, 0xAC, 0x01, 0xD7, 0xAD, 0x01, 0x04,
        0xAE, 0x01, 0x00, 0xAF, 0x01, 0x00, 0xB0, 0x01, 0x48, 0xB1, 0x01, 0x00, 0xB2, 0x01, 0x09,
        0xB3, 0x01, 0x02, 0xB4, 0x01, 0xD9, 0xB5, 0x01, 0x04, 0xB6, 0x01, 0x00, 0xB7, 0x01, 0x00,
        0xB8, 0x01, 0x48, 0xB9, 0x01, 0x00, 0xBA, 0x01, 0x0B, 0xBB, 0x01, 0x02, 0xBC, 0x01, 0xDB,
        0xBD, 0x01, 0x04, 0xBE, 0x01, 0x00, 0xBF, 0x01, 0x00, 0xC0, 0x01, 0x10, 0xC1, 0x01, 0x47,
        0xC2, 0x01, 0x56, 0xC3, 0x01, 0x65, 0xC4, 0x01, 0x74, 0xC5, 0x01, 0x88, 0xC6, 0x01, 0x99,
        0xC7, 0x01, 0x01, 0xC8, 0x01, 0xBB, 0xC9, 0x01, 0xAA, 0xD0, 0x01, 0x10, 0xD1, 0x01, 0x47,
        0xD2, 0x01, 0x56, 0xD3, 0x01, 0x65, 0xD4, 0x01, 0x74, 0xD5, 0x01, 0x88, 0xD6, 0x01, 0x99,
        0xD7, 0x01, 0x01, 0xD8, 0x01, 0xBB, 0xD9, 0x01, 0xAA, 0xF3, 0x01, 0x01, 0xF0, 0x01, 0x00,
        0x21, 0x01, 0x00, 0x11, 0x81, 0x00, 0x78, 0x00, 0x29, 0x01, 0x00,
    ];
}
