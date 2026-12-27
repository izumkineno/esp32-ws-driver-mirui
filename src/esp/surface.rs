//! Tier-2 mirui `Surface` + `FramebufferAccess` for the ESP32-S3 board.
//!
//! Hardware dependencies: ST77916 QSPI panel (`display`), CST816S touch
//! (`touch`), LEDC backlight (`backlight`), and one PSRAM framebuffer
//! allocated from the esp-alloc PSRAM heap. The surface owns all four;
//! `board.rs` constructs them and passes them to [`BoardSurface::new`].
//!
//! Framebuffer (single-buffer, plan Option A1): 360x360 RGB565 =
//! 259,200 B, 32 B-aligned, allocated via `alloc_zeroed` + `Layout`
//! ONLY — an `AlignedFb` is never constructed by value
//! (`AlignedFb([0; 259200])` on the stack would smash it, plan §4.6f).
//! At this size first-fit lands it in External (PSRAM) regardless of
//! heap registration order; boot asserts pin alignment + the
//! `free_caps(External)` drop band [FB_LEN, FB_LEN + 4 KiB]. The buffer
//! is intentionally leaked for the process lifetime.
//!
//! Single-buffer rationale: `buffer_count() == 1` makes mirui's
//! `mirror_buffers` a no-op and the software renderer draws dirty
//! rects straight into this buffer (`persistence() == Persistent`).
//! The dashboard repaints ~1 Hz in small rects over a blocking,
//! vsync-less transport, so the theoretical mid-flush tear is
//! accepted in exchange for halving framebuffer PSRAM (259,200 B).
//!
//! Flush path (CPU1 offload): `flush` only queues the dirty rect
//! (<= 8 rects) on CPU0; `end_flush` submits ONE job (fb pointer +
//! rects) to the CPU1 flush core (`drivers::display::start_flush_core`),
//! which streams each rect via `write_window` in order. The single
//! in-flight slot is acknowledged at the next `begin_flush` (or
//! mid-frame when the queue fills): only then is the shadow
//! validity of the submitted rects invalidated (direct-path
//! bookkeeping) and transport errors surfaced to mirui.
//!
//! The S3 shadow-diff scan was retired with the offload: `flush`
//! always pushes mirui's dirty rect directly (no `flush-shadow`
//! build in this firmware). The shadow buffer/validity bits are
//! kept allocated and invalidated on ack so a future scan path can
//! reuse them; today nothing reads the shadow bytes.
//!
//! PSRAM coherence note: CPU0 renders into the framebuffer while a
//! CPU1 job may still be reading rects submitted for the previous
//! frame. The single-slot queue guarantees CPU1 never reads rects
//! outside the submitted set; the mid-flush tearing already
//! accepted for single-buffer operation is unchanged.
//!
//! Porting notes (migration): this module is the mirui-facing seam —
//! `Surface`/`FramebufferAccess` impls, the `poll_event`
//! read-once-per-drain machine, PointerUp->backlight cycling, and the
//! `FLUSH_MS`/`FLUSH_ERR` instrumentation. Swapping a panel/touch
//! *controller* touches this file as well as the driver file: the
//! concrete `FlushHandle`/`Cst816Touch`/`Backlight` fields on
//! `BoardSurface`, the `BoardSurface::new` constructor parameters, and
//! the `flush`/`end_flush` (queue + `FlushHandle::submit`) /
//! `poll_event` (`touch.read()` + `backlight.cycle()`) call sites.
//! Swapping the transport to DMA starts at `begin_flush`/`flush` here.
//!
//! Firmware-target policy (not shared `app/` behaviour): PointerUp ->
//! backlight-cycle (in `poll_event`) and the round-panel safe-area
//! insets (`safe_area_insets`) are this target's policy. The desktop
//! target has no tap-to-cycle policy; when a second panel size
//! arrives, parameterize the insets instead of hard-coding them here.

use alloc::alloc::{alloc_zeroed, Layout};
use alloc::vec::Vec;

use esp_hal::time::Instant;
use mirui::{
    core::cache::InspectCaches,
    render::{
        texture::{ColorFormat, Texture},
        RenderError,
    },
    surface::{
        BackbufferPersistence, DisplayInfo, FramebufferAccess, InputEvent, PointerButton,
        PointerKind, RedrawStrategy, SafeAreaInsets, Surface,
    },
    types::{Fixed, PhysicalRect},
};

use crate::drivers::{
    backlight::Backlight,
    display::{self, FlushHandle},
    touch::{inject_pop, touch_queue, TouchEdge},
};

const PHYS_W: u16 = display::LCD_WIDTH as u16;
const PHYS_H: u16 = display::LCD_HEIGHT as u16;

/// One framebuffer: 360*360*2 = 259,200 bytes, RGB565Swapped.
pub const FB_LEN: usize = display::LCD_WIDTH * display::LCD_HEIGHT * 2;
/// Framebuffer row stride in bytes (RGB565, 2 B/px; mirrors the
/// `row_stride` walk in `display::write_window`).
const ROW_STRIDE_BYTES: usize = display::LCD_WIDTH * 2;

/// Diff-scan block size in bytes: `display.rs` streams rows in
/// <= 64 B SPI chunks (`SPI_CHUNK_BYTES`, the esp-hal FIFO limit);
/// the S3 scan compares the pushed rect in the same 64 B
/// granularity (absolute row blocks, so validity survives rects
/// pushed at different origins).
const SCAN_CHUNK_BYTES: usize = 64;

/// 64 B blocks per framebuffer row (720 B -> 11 full blocks + one
/// trailing 16 B block).
const BLOCKS_PER_ROW: usize =
    (ROW_STRIDE_BYTES + SCAN_CHUNK_BYTES - 1) / SCAN_CHUNK_BYTES;

/// `shadow_valid` storage: one bit per scan block,
/// ceil(12 * 360 / 64) = 68 words = 544 B, PSRAM in `new`.
const SHADOW_VALID_WORDS: usize =
    (BLOCKS_PER_ROW * display::LCD_HEIGHT + 63) / 64;
const SHADOW_VALID_BYTES: usize = SHADOW_VALID_WORDS * 8;

/// Byte range `[lo, hi)` of scan block `k` within a framebuffer row
/// (the last block is the short 16 B tail).
fn block_range(k: usize) -> (usize, usize) {
    let lo = k * SCAN_CHUNK_BYTES;
    (lo, (lo + SCAN_CHUNK_BYTES).min(ROW_STRIDE_BYTES))
}

/// Per-rect 64 B chunk count as pushed by `display::write_window`:
/// per row, ceil(row bytes / 64). Used for the `FLUSH_MS` scanned /
/// pushed accounting and the `full_est` scaling denominator.
fn rect_chunks(area: PhysicalRect) -> u64 {
    (area.height() as u64) * ((area.width() as u64 * 2 + 63) / 64)
}

/// Full-frame chunk count used to scale a measured scanned-area
/// flush time into the `full_est` B2-trigger estimate (plan Step 3
/// instrumentation: `full_est` = write time * 4050 / scanned
/// chunks; a scaled extrapolation, not a measured full-frame time).
const FULL_FRAME_CHUNKS: u64 = 4050;

const FLUSH_LOG_INTERVAL_US: u64 = 1_000_000;
/// Max rects per `FlushHandle` job (Contract: 至多 8 个 rect).
const MAX_FLUSH_RECTS: usize = 8;

#[repr(C, align(32))]
struct AlignedFb(pub [u8; FB_LEN]);

/// Allocates one zeroed, 32 B-aligned `FB_LEN` block from the heap
/// (PSRAM by size; see module docs). Never constructs `AlignedFb`
/// by value. The allocation is intentionally never freed.
///
/// # Safety (internal)
/// `alloc_zeroed` returns unique, zeroed storage valid for `layout`
/// (or null); the returned `&'static mut` is the sole accessor and
/// lives for the process lifetime.
fn alloc_framebuffer() -> &'static mut AlignedFb {
    let layout = Layout::from_size_align(FB_LEN, 32).expect("SURFACE: framebuffer layout");
    let ptr = unsafe { alloc_zeroed(layout) };
    assert!(
        !ptr.is_null(),
        "SURFACE: framebuffer alloc_zeroed returned null (PSRAM heap registered before surface?)"
    );
    assert_eq!(ptr as usize % 32, 0, "SURFACE: framebuffer not 32B aligned");
    unsafe { &mut *(ptr as *mut AlignedFb) }
}
/// Allocates the zeroed `shadow_valid` bitset from PSRAM via
/// `alloc_caps(External)` — at 544 B a plain `alloc_zeroed` could
/// land in internal DRAM (same forced-External pattern as the ui1
/// digit backing in `main.rs`). All bits clear at boot: every
/// scan block starts invalid, so the first flush touching a block
/// always writes it. Intentionally never freed.
///
/// # Safety (internal)
/// As `alloc_framebuffer`: unique, zeroed storage valid for
/// `layout` (or null); the returned `&'static mut` is the sole
/// accessor and lives for the process lifetime.
fn alloc_shadow_valid() -> &'static mut [u64; SHADOW_VALID_WORDS] {
    let layout =
        Layout::from_size_align(SHADOW_VALID_BYTES, 32).expect("SURFACE: shadow-valid layout");
    let ptr = unsafe {
        esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout)
    };
    assert!(
        !ptr.is_null(),
        "SURFACE: shadow-valid alloc_caps returned null (PSRAM heap registered before surface?)"
    );
    assert_eq!(ptr as usize % 32, 0, "SURFACE: shadow-valid not 32B aligned");
    unsafe { &mut *(ptr as *mut [u64; SHADOW_VALID_WORDS]) }
}

/// Length in bytes of one framebuffer snapshot (360x360 RGB565Swapped).
pub const SNAPSHOT_LEN: usize = FB_LEN;

/// Published framebuffer base pointer (set once in `BoardSurface::new`).
static FB_PTR: core::sync::atomic::AtomicPtr<u8> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
/// Lazily allocated (once, in `service_snapshot`) snapshot staging
/// buffer in PSRAM; null until the first serviced snapshot.
static STAGING_PTR: core::sync::atomic::AtomicPtr<u8> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
/// Requested snapshot generation (bumped by `request_snapshot`).
static SNAP_REQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Serviced snapshot generation (stored by `service_snapshot`).
static SNAP_DONE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Request a fresh framebuffer snapshot, coalescing with any
/// already-pending request: only bumps `SNAP_REQ` (to `SNAP_DONE + 1`)
/// when no unserviced request is outstanding.
pub fn request_snapshot() {
    use core::sync::atomic::Ordering;
    loop {
        let done = SNAP_DONE.load(Ordering::Acquire);
        let req = SNAP_REQ.load(Ordering::Acquire);
        if req > done {
            return;
        }
        if SNAP_REQ
            .compare_exchange_weak(
                req,
                done.wrapping_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            return;
        }
    }
}

/// Generation of the most recently serviced snapshot (0 = none yet).
pub fn snapshot_gen() -> u32 {
    SNAP_DONE.load(core::sync::atomic::Ordering::Acquire)
}

/// Service a pending snapshot request: copy the live framebuffer
/// into the staging buffer and publish the serviced generation.
/// Called between frames from the synchronous CPU0 main loop;
/// no-ops when no request is pending or no framebuffer exists yet.
/// The staging buffer is allocated lazily on first service via
/// `alloc_framebuffer` (same PSRAM placement pattern as the
/// framebuffer itself — never internal heap) and leaked for the
/// process lifetime, like the framebuffer.
pub fn service_snapshot() {
    use core::sync::atomic::Ordering;
    let req = SNAP_REQ.load(Ordering::Acquire);
    if req == SNAP_DONE.load(Ordering::Acquire) {
        return;
    }
    let fb = FB_PTR.load(Ordering::Acquire);
    if fb.is_null() {
        return;
    }
    let mut staging = STAGING_PTR.load(Ordering::Acquire);
    if staging.is_null() {
        // Only the CPU0 main loop calls this, so the lazy alloc is
        // single-threaded; the returned `&'static mut` is dropped
        // and the (leaked) allocation is addressed via `STAGING_PTR`.
        let staging_fb = alloc_framebuffer();
        staging = staging_fb.0.as_mut_ptr();
        STAGING_PTR.store(staging, Ordering::Release);
    }
    // SAFETY: `fb` is the live `FB_LEN` framebuffer published in
    // `BoardSurface::new`; `staging` is a leaked `FB_LEN` allocation
    // (see above) disjoint from `fb`. Both stay valid for the
    // process lifetime; `copy_nonoverlapping` transfers `FB_LEN`
    // initialized bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(fb, staging, FB_LEN);
    }
    SNAP_DONE.store(req, Ordering::Release);
}

/// Borrow `len` bytes (clamped) of the staging snapshot at `off`.
/// `None` when no staging buffer exists yet or `off` is past the end.
///
/// # Safety note (race)
/// The returned slice borrows the leaked staging buffer. A later
/// `service_snapshot` may rewrite that buffer while a previously
/// returned slice is still being served (theoretical race); clients
/// are protected by comparing the `X-Shot-Gen` header against a
/// fresh `snapshot_gen()` and discarding torn reads. The buffer is
/// never freed and is mutated only by `service_snapshot`.
pub fn snapshot_slice(off: usize, len: usize) -> Option<&'static [u8]> {
    let staging = STAGING_PTR.load(core::sync::atomic::Ordering::Acquire);
    if staging.is_null() || off >= SNAPSHOT_LEN {
        return None;
    }
    let n = len.min(SNAPSHOT_LEN - off);
    // SAFETY: `staging` points at the leaked `FB_LEN`-byte staging
    // allocation (usize-valid for the process lifetime, never freed);
    // `off < SNAPSHOT_LEN` and `n` clamped to `SNAPSHOT_LEN - off`
    // keep the slice in bounds. See the race note above.
    Some(unsafe { core::slice::from_raw_parts(staging.add(off), n) })
}

/// Tier-2 board surface: single PSRAM framebuffer presented through
/// the CPU1 flush core (see `FlushHandle`), polled CST816S touch in,
/// LEDC backlight cycled on touch release.
pub struct BoardSurface {
    /// CPU0 end of the single-slot CPU1 flush queue. The display
    /// itself is owned exclusively by the CPU1 worker.
    handle: FlushHandle,
    /// Cached framebuffer address (`&mut buffer.0 as *mut u8 as
    /// usize`, taken once in `new`) handed to `FlushHandle::submit`
    /// without re-borrowing `buffer` at submit time.
    fb_ptr: usize,
    backlight: Backlight<'static>,
    buffer: &'static mut AlignedFb,
    /// S3 shadow: PSRAM copy of the last successfully flushed
    /// bytes (259,200 B, same allocation pattern as `buffer`).
    /// Only scan-path (small) flushes read/write it; direct-push
    /// areas invalidate their blocks instead of copying.
    shadow: &'static mut AlignedFb,
    /// Per-scan-block validity bits for `shadow` (bit
    /// `row * BLOCKS_PER_ROW + k`); clear = the block's shadow
    /// bytes are unknown/stale, so the block counts as changed.
    shadow_valid: &'static mut [u64; SHADOW_VALID_WORDS],
    /// Rects queued by `flush` on CPU0, not yet submitted. Elements
    /// are `(x, y, w, h)` — `write_window`'s area decomposed.
    pending_rects: [(u16, u16, u16, u16); MAX_FLUSH_RECTS],
    pending_len: usize,
    /// Copy of the rects of the in-flight CPU1 job, kept so the ack
    /// path can invalidate their shadow blocks on success.
    submitted_rects: [(u16, u16, u16, u16); MAX_FLUSH_RECTS],
    submitted_len: usize,
    in_flight: bool,
    /// A mid-frame ack (queue-full / `end_flush` wait) failed; the
    /// error is re-reported as `Err` by the next `begin_flush`.
    deferred_err: bool,
    /// `board_uptime` micros of the last `FLUSH_MS` log line (1 s throttle).
    last_flush_log_us: u64,
}

impl mirui::render::DefaultRenderer for BoardSurface {
    type Factory = mirui::render::SwRendererFactory;

    fn default_renderer(&self) -> Self::Factory {
        mirui::render::SwRendererFactory::platform_default()
    }
}

impl BoardSurface {
    /// Allocates the PSRAM framebuffer, S3 shadow buffer, and
    /// shadow-valid bitset (each with its placement assert) and
    /// logs the one-time `SURFACE buffer_count=1` boot line.
    /// Backlight is already at its 100 % init duty (tier 0,
    /// `backlight::init`), so the first tap cycles 100 % -> 50 %.
    ///
    /// Heap totals must have been captured before this call (board.rs
    /// does, pre-allocation) so the drop-band assert below measures
    /// exactly this allocation.
    pub fn new(handle: FlushHandle, backlight: Backlight<'static>) -> Self {
        let external_before =
            esp_alloc::HEAP.free_caps(esp_alloc::MemoryCapability::External.into());
        let fb = alloc_framebuffer();
        let fb_ptr = &mut fb.0 as *mut u8 as usize;
        // Publish for the snapshot seam (`service_snapshot` copies
        // from this pointer; set once, before any frame is drawn).
        FB_PTR.store(
            fb_ptr as *mut u8,
            core::sync::atomic::Ordering::Release,
        );
        let external_after =
            esp_alloc::HEAP.free_caps(esp_alloc::MemoryCapability::External.into());
        let drop = external_before.saturating_sub(external_after);
        assert!(
            (FB_LEN..=FB_LEN + 4096).contains(&drop),
            "SURFACE: framebuffer placement drop {} outside [{}..={}] (PSRAM heap?)",
            drop,
            FB_LEN,
            FB_LEN + 4096
        );
        crate::dlog!(
            "[INFO][{}] SURFACE buffer_count=1 fb_len={} align=32 psram_drop={}",
            module_path!(),
            FB_LEN,
            drop
        );

        // S3 shadow + validity bits, measured/asserted separately
        // so the framebuffer drop-band assert/log above stay
        // byte-identical and every PSRAM placement is pinned on
        // its own (a shadow landing in internal DRAM fails loudly
        // here instead of silently never matching the panel).
        let shadow_before =
            esp_alloc::HEAP.free_caps(esp_alloc::MemoryCapability::External.into());
        let shadow = alloc_framebuffer();
        let shadow_valid = alloc_shadow_valid();
        let shadow_after =
            esp_alloc::HEAP.free_caps(esp_alloc::MemoryCapability::External.into());
        let shadow_drop = shadow_before.saturating_sub(shadow_after);
        let shadow_bytes = FB_LEN + SHADOW_VALID_BYTES;
        assert!(
            (shadow_bytes..=shadow_bytes + 4096).contains(&shadow_drop),
            "SURFACE: shadow placement drop {} outside [{}..={}] (PSRAM heap?)",
            shadow_drop,
            shadow_bytes,
            shadow_bytes + 4096
        );
        crate::dlog!(
            "[INFO][{}] SURFACE shadow_len={} shadow_valid_bytes={} psram_drop={}",
            module_path!(),
            FB_LEN,
            SHADOW_VALID_BYTES,
            shadow_drop
        );

        Self {
            handle,
            fb_ptr,
            backlight,
            buffer: fb,
            shadow,
            shadow_valid,
            pending_rects: [(0, 0, 0, 0); MAX_FLUSH_RECTS],
            pending_len: 0,
            submitted_rects: [(0, 0, 0, 0); MAX_FLUSH_RECTS],
            submitted_len: 0,
            in_flight: false,
            deferred_err: false,
            last_flush_log_us: 0,
        }
    }

    /// Directly set the LEDC backlight PWM duty (0..=100 %), used by
    /// the screen-test backlight slider. `Backlight::set_duty` clamps
    /// and logs the applied duty/failure; no touch-release cycle runs
    /// in `poll_event`.
    pub(crate) fn set_backlight(&mut self, pct: u8) {
        self.backlight.set_duty(pct);
    }


    /// Clears the validity bits of every scan block intersecting
    /// `rect`, word-wise (a rect row spans at most
    /// BLOCKS_PER_ROW = 12 bits, i.e. <= 2 words), called from the
    /// CPU1 ack Ok arm only: the panel provably shows those blocks,
    /// and clearing forces any future scan to re-send them rather
    /// than trusting stale shadow bytes.
    fn invalidate_rect(&mut self, rect: PhysicalRect) {
        if rect.is_empty() {
            return;
        }
        let seg_lo = rect.x() as usize * 2;
        let seg_hi = seg_lo + rect.width() as usize * 2;
        let first_k = seg_lo / SCAN_CHUNK_BYTES;
        let last_k = (seg_hi - 1) / SCAN_CHUNK_BYTES;
        for row in 0..rect.height() as usize {
            let y = rect.y() as usize + row;
            let bit_lo = y * BLOCKS_PER_ROW + first_k;
            let bit_hi = y * BLOCKS_PER_ROW + last_k;
            let (w0, w1) = (bit_lo >> 6, bit_hi >> 6);
            for wi in w0..=w1 {
                let lo_bit = if wi == w0 { bit_lo & 63 } else { 0 };
                let hi_bit = if wi == w1 { bit_hi & 63 } else { 63 };
                let mask = if lo_bit == 0 && hi_bit == 63 {
                    u64::MAX
                } else {
                    ((1u64 << (hi_bit - lo_bit + 1)) - 1) << lo_bit
                };
                self.shadow_valid[wi] &= !mask;
            }
        }
    }

}

impl BoardSurface {
    /// Hands the queued rects to the CPU1 flush core as ONE job.
    /// Precondition (enforced by callers): no job is in flight —
    /// the queue is single-slot, so a second submit would overwrite
    /// the running job. Copies the rects into `submitted_rects`
    /// first so the ack path can do its bookkeeping after the
    /// pending queue has been reused.
    fn submit_pending(&mut self) {
        if self.pending_len == 0 {
            return;
        }
        debug_assert!(!self.in_flight, "SURFACE: submit while job in flight");
        self.submitted_rects = self.pending_rects;
        self.submitted_len = self.pending_len;
        self.handle
            .submit(self.fb_ptr, &self.pending_rects[..self.pending_len]);
        self.in_flight = true;
        self.pending_len = 0;
    }

    /// Waits for the in-flight CPU1 job and applies its outcome.
    /// Ok: shadow validity of every submitted rect is invalidated
    /// (the direct-push bookkeeping the old synchronous
    /// `write_pushed` Ok arm did) and the throttled `FLUSH_MS`
    /// line is logged with the worker-measured `last_flush_us`.
    /// Err: shadow untouched (retry re-sends), `FLUSH_ERR` logged
    /// with the worker error count, `Err(BackendFailure)` returned
    /// so mirui rejects and retries the whole frame.
    fn ack_in_flight(&mut self) -> Result<(), RenderError> {
        if !self.in_flight {
            return Ok(());
        }
        let submitted = self.submitted_rects;
        let count = self.submitted_len;
        let result = self.handle.wait_done();
        self.in_flight = false;
        self.submitted_len = 0;
        match result {
            Ok(()) => {
                let mut pushed_chunks = 0u64;
                for &(x, y, w, h) in &submitted[..count] {
                    if let Some(rect) = PhysicalRect::new(x, y, w, h) {
                        pushed_chunks += rect_chunks(rect);
                        self.invalidate_rect(rect);
                    }
                }
                let dt_us = self.handle.last_flush_us();
                let now_us = Instant::now().duration_since_epoch().as_micros();
                if now_us >= self.last_flush_log_us + FLUSH_LOG_INTERVAL_US {
                    self.last_flush_log_us = now_us;
                    let scanned_chunks = pushed_chunks.max(1);
                    let full_est_us =
                        dt_us.saturating_mul(FULL_FRAME_CHUNKS) / scanned_chunks;
                    crate::dlog!(
                        "FLUSH_MS last={}ms full_est={}ms chunks={} scanned={} rects={} err_count={}",
                        dt_us / 1000,
                        full_est_us / 1000,
                        pushed_chunks,
                        pushed_chunks,
                        count,
                        self.handle.error_count()
                    );
                }
                Ok(())
            }
            Err(()) => {
                // Never swallowed silently: a silent retry loop would
                // be indistinguishable from a byte-order fault.
                let byte_len: usize = submitted[..count]
                    .iter()
                    .map(|&(_, _, w, h)| w as usize * h as usize * 2)
                    .sum();
                crate::dlog!(
                    "[WARN][{}] FLUSH_ERR rects={} len={} err_count={}",
                    module_path!(),
                    count,
                    byte_len,
                    self.handle.error_count()
                );
                Err(RenderError::BackendFailure)
            }
        }
    }

    /// Frees the single queue slot if a job is in flight, then
    /// submits the pending rects. Used mid-frame (`flush` queue
    /// full) and by `end_flush`. A failed ack is stashed in
    /// `deferred_err` (`flush`/`end_flush` always return Ok here);
    /// the next `begin_flush` re-reports it as `Err`.
    fn submit_pending_after_ack(&mut self) {
        if self.pending_len == 0 {
            return;
        }
        if self.in_flight && self.ack_in_flight().is_err() {
            self.deferred_err = true;
        }
        self.submit_pending();
    }
}

impl InspectCaches for BoardSurface {}

impl Surface for BoardSurface {
    fn display_info(&self) -> DisplayInfo {
        DisplayInfo {
            width: PHYS_W,
            height: PHYS_H,
            scale: Fixed::ONE,
            format: ColorFormat::RGB565Swapped,
        }
    }

    fn physical_size(&self) -> (u32, u32) {
        (u32::from(PHYS_W), u32::from(PHYS_H))
    }

    fn safe_area_insets(&self) -> SafeAreaInsets {
        // Round-panel safe area (plan Step 3).
        SafeAreaInsets {
            top: Fixed::from_int(12),
            right: Fixed::ZERO,
            bottom: Fixed::from_int(12),
            left: Fixed::ZERO,
        }
    }

    fn begin_flush(&mut self) -> Result<(), RenderError> {
        // Acknowledge the previous frame's CPU1 job: Ok invalidates
        // the submitted rects' shadow blocks (and logs FLUSH_MS);
        // Err returns BackendFailure so mirui rejects this frame
        // and retries it whole (the failed rects were not recorded
        // as pushed). A mid-frame ack failure stashed by `flush` /
        // `end_flush` is re-reported here (it was already logged as
        // FLUSH_ERR at ack time). No D-Cache Clean: CPU1 still
        // copies from the PSRAM framebuffer into the DRAM bounce
        // buffer itself, cache-coherently.
        if self.deferred_err {
            self.deferred_err = false;
            return Err(RenderError::BackendFailure);
        }
        self.ack_in_flight()
    }

    fn flush(&mut self, area: PhysicalRect) -> Result<(), RenderError> {
        if area.is_empty() {
            return Ok(());
        }
        debug_assert!(
            area.x() as u32 + area.width() as u32 <= PHYS_W as u32
                && area.y() as u32 + area.height() as u32 <= PHYS_H as u32,
            "SURFACE: flush area outside panel bounds"
        );
        // Queue full: free the single CPU1 slot (wait + ack the
        // in-flight job, if any) and submit the full batch, so this
        // rect always has a pending slot. Transport errors are NOT
        // reported from here — `flush` always returns Ok and the
        // failure surfaces at the next `begin_flush` (deferred_err
        // for a mid-frame ack, direct ack otherwise).
        if self.pending_len >= MAX_FLUSH_RECTS {
            self.submit_pending_after_ack();
        }
        self.pending_rects[self.pending_len] =
            (area.x(), area.y(), area.width(), area.height());
        self.pending_len += 1;
        Ok(())
    }

    fn end_flush(&mut self) -> Result<(), RenderError> {
        // Single buffer: the frame is already in place. Submit the
        // queued rects as one CPU1 job (waiting out any in-flight
        // job first when this frame overflowed the queue mid-way);
        // the job's outcome is acknowledged at `begin_flush`.
        self.submit_pending_after_ack();
        Ok(())
    }

    fn abort_flush(&mut self) {
        // No-op by design: an in-flight CPU1 job keeps running to
        // completion (its pixels land on the panel), and any
        // failure it reports is deferred to the next `begin_flush`,
        // which returns Err so mirui retries the frame.
    }

    /// Pops one edge, CPU0-injected queue first, then the CPU1
    /// touch queue (the sampler on CPU1 polls the CST816S ~every
    /// 1 ms and edge-detects there); `None` when both are empty,
    /// which ends the host's drain for this step. Edges queued
    /// mid-drain are picked up by the same drain or the next step.
    /// Coordinates are identity-mapped (panel MADCTL 0x00),
    /// matching the former `map_touch_sample`.
    ///
    /// Backlight: the `Backlight` field is driven directly by
    /// `BoardSurface::set_backlight` (screen-test page slider); the
    /// legacy touch-release `cycle()` path remains unused here. Any
    /// future tap-to-cycle policy added in `poll_event` MUST be gated
    /// on `!injected` so remote synthetic taps cannot change panel
    /// brightness.
    fn poll_event(&mut self) -> Option<InputEvent> {
        let (ev, _injected) = match inject_pop() {
            Some(ev) => (ev, true),
            None => (touch_queue().pop()?, false),
        };
        let x = Fixed::from_int(ev.x);
        let y = Fixed::from_int(ev.y);
        Some(match ev.edge {
            TouchEdge::Down => InputEvent::PointerDown {
                kind: PointerKind::Touch,
                id: 0,
                button: PointerButton::Primary,
                x,
                y,
            },
            TouchEdge::Move => InputEvent::PointerMove {
                kind: PointerKind::Touch,
                id: 0,
                x,
                y,
            },
            TouchEdge::Up => InputEvent::PointerUp {
                kind: PointerKind::Touch,
                id: 0,
                button: PointerButton::Primary,
                x,
                y,
            },
        })
    }

    fn persistence(&self) -> BackbufferPersistence {
        BackbufferPersistence::Persistent
    }

    fn redraw_strategy(&self) -> RedrawStrategy {
        RedrawStrategy::Adaptive
    }

    fn buffer_count(&self) -> usize {
        1
    }
}

impl FramebufferAccess for BoardSurface {
    fn framebuffer(&mut self) -> Texture<'_> {
        Texture::new(
            &mut self.buffer.0,
            PHYS_W,
            PHYS_H,
            ColorFormat::RGB565Swapped,
        )
        .expect("static buffer matches PHYS_W * PHYS_H * 2")
    }

    fn all_buffers(&mut self) -> Vec<Texture<'_>> {
        // Single-buffer surface: mirui guards `mirror_buffers` with
        // `buffer_count() <= 1` (render/factory.rs) and never calls
        // this; return the one buffer for trait completeness.
        alloc::vec![Texture::new(
            &mut self.buffer.0,
            PHYS_W,
            PHYS_H,
            ColorFormat::RGB565Swapped,
        )
        .expect("static buffer matches PHYS_W * PHYS_H * 2")]
    }
}
