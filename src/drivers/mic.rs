//! ICS-43434 digital microphone capture driver (I2S1 RX).
//!
//! Lazy bring-up: `mic_task` spawns idle and only allocates buffers
//! and initializes I2S1 on the first capture request. Each request
//! starts one DMA RX transfer, converts 16 kHz mono i16 LE PCM into
//! a PSRAM capture buffer (right slot only, `raw >> 14` per the
//! official ESP-IDF demo scaling), then stops RX again before
//! publishing the result. Idle/save never runs a DMA stream, so
//! main-loop SD stalls cannot trip DescriptorEmpty. State is shared
//! with the logic layer through atomics only (Xtensa has no
//! AtomicU64).

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use embassy_time::Timer;
use esp_hal::{
    dma::{aligned::DmaAlignedMut, DmaDescriptor, DmaRxStreamBuf},
    i2s::master::{Channels, DataFormat, I2s, Polarity, TdmConfig, TdmUnitConfig},
    peripherals::{DMA_CH3, GPIO15, GPIO2, GPIO39, I2S1},
    time::Rate,
};

pub const SAMPLE_RATE_HZ: u32 = 16_000;
pub const SAMPLES_PER_MS: u32 = 16;
pub const MAX_CAPTURE_MS: u32 = 5_000;
pub const MAX_CAPTURE_SAMPLES: usize = 80_000;
pub const MAX_CAPTURE_BYTES: usize = 160_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureStats {
    pub samples: u32,
    pub peak: u16,
    pub rms: u16,
    pub clipped: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureResult {
    Done(CaptureStats),
    Error(u32), // 1 I2S config, 2 alloc/DMA buffer, 3 RX start, 4 DMA runtime
}

const DOWNLOAD_STAGE_BYTES: usize = 8192;
// DmaRxStreamBuf splits the *total* buffer across the descriptors.
// At 32-bit slots / 16 kHz (64-128 KiB/s) a small stream buffer
// trips DescriptorEmpty whenever the cooperative main loop stalls
// (page switch/heavy redraw ~100 ms), parking the mic task. 32 KiB
// in PSRAM gives ~0.25-0.5 s of slack without spending internal RAM;
// GDMA can access PSRAM and esp-hal invalidates the cached stream
// on read.
const DMA_BUF_BYTES: usize = 32 * 1024;
const DMA_DESC_COUNT: usize = 16;

/// True from an accepted request until `take_result`.
static BUSY: AtomicBool = AtomicBool::new(false);
/// Pending capture target in samples for the task (0 = none).
static REQ_SAMPLES: AtomicU32 = AtomicU32::new(0);
/// Request accepted until done/error.
static CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Last capture completed with a valid buffer.
static CAPTURE_DONE: AtomicBool = AtomicBool::new(false);
/// Completed sample count.
static CAPTURE_LEN: AtomicU32 = AtomicU32::new(0);
static RESULT_READY: AtomicBool = AtomicBool::new(false);
static RESULT_ERR: AtomicU32 = AtomicU32::new(0);
static RESULT_SAMPLES: AtomicU32 = AtomicU32::new(0);
static RESULT_PEAK: AtomicU32 = AtomicU32::new(0);
static RESULT_RMS: AtomicU32 = AtomicU32::new(0);
static RESULT_CLIPPED: AtomicU32 = AtomicU32::new(0);
/// PSRAM capture buffer base (0 = not yet allocated); never freed,
/// written only through the raw pointer by the mic task.
static CAPTURE_BUF: AtomicUsize = AtomicUsize::new(0);
/// PSRAM download staging buffer base (0 = not yet allocated).
static STAGE_BUF: AtomicUsize = AtomicUsize::new(0);

/// Start one capture of `samples` (already validated by logic::mic).
/// Returns false if a request/capture/result is already pending.
pub fn request_capture(samples: u32) -> bool {
    if samples == 0 || samples as usize > MAX_CAPTURE_SAMPLES {
        return false;
    }
    if BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    CAPTURE_DONE.store(false, Ordering::Release);
    CAPTURE_ACTIVE.store(true, Ordering::Release);
    RESULT_ERR.store(0, Ordering::Release);
    RESULT_SAMPLES.store(0, Ordering::Release);
    REQ_SAMPLES.store(samples, Ordering::Release);
    true
}

/// Consume the completed Done/Error result once; clears BUSY.
pub fn take_result() -> Option<CaptureResult> {
    if !RESULT_READY.swap(false, Ordering::AcqRel) {
        return None;
    }
    let err = RESULT_ERR.load(Ordering::Acquire);
    BUSY.store(false, Ordering::Release);
    if err != 0 {
        Some(CaptureResult::Error(err))
    } else {
        Some(CaptureResult::Done(CaptureStats {
            samples: RESULT_SAMPLES.load(Ordering::Acquire),
            peak: RESULT_PEAK.load(Ordering::Acquire) as u16,
            rms: RESULT_RMS.load(Ordering::Acquire) as u16,
            clipped: RESULT_CLIPPED.load(Ordering::Acquire),
        }))
    }
}

/// Copy a chunk of the last completed capture into a driver-owned PSRAM
/// staging buffer and return (total_bytes, chunk). Returns None when no
/// completed capture is currently available or an error is pending.
/// Single caller contract: only the WiFi HTTP task calls this, serially.
pub fn capture_download_chunk(off: usize, len: usize) -> Option<(u32, &'static [u8])> {
    if !CAPTURE_DONE.load(Ordering::Acquire) || CAPTURE_ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    let cap = CAPTURE_BUF.load(Ordering::Acquire);
    let stage = STAGE_BUF.load(Ordering::Acquire);
    if cap == 0 || stage == 0 {
        return None;
    }
    let total = CAPTURE_LEN.load(Ordering::Acquire) as usize * 2;
    if off >= total {
        return Some((total as u32, &[]));
    }
    let n = len.min(DOWNLOAD_STAGE_BYTES).min(total - off);
    // SAFETY: single-caller contract (only the WiFi HTTP task calls
    // this, serially), so the returned alias of the staging buffer
    // is never re-entered while in use; the live capture buffer is
    // never exposed. The capture pointer stays valid (allocated
    // once, never freed) and CAPTURE_DONE/CAPTURE_ACTIVE gate reads
    // against concurrent task writes.
    unsafe {
        core::ptr::copy_nonoverlapping((cap as *const u8).add(off), stage as *mut u8, n);
        Some((
            total as u32,
            core::slice::from_raw_parts(stage as *const u8, n),
        ))
    }
}

/// True while a completed capture buffer is available to read.
pub fn capture_ready() -> bool {
    CAPTURE_DONE.load(Ordering::Acquire)
        && !CAPTURE_ACTIVE.load(Ordering::Acquire)
        && CAPTURE_BUF.load(Ordering::Acquire) != 0
        && CAPTURE_LEN.load(Ordering::Acquire) > 0
}

/// Copy up to `dst.len()` bytes of the last completed capture into
/// `dst` (PCM byte offset `off`). Returns `Some(bytes_written)` (0
/// past EOF) or `None` when no completed capture is available.
/// Main-loop SD writer calls this directly; the WiFi download path
/// clones through its own staging buffer, so the two readers never
/// alias. The caller must prevent a new capture request while
/// reading (logic::mic gates the SD save against CMD_MIC).
pub fn capture_read(off: usize, dst: &mut [u8]) -> Option<usize> {
    if !CAPTURE_DONE.load(Ordering::Acquire) || CAPTURE_ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    let cap = CAPTURE_BUF.load(Ordering::Acquire);
    if cap == 0 {
        return None;
    }
    let total = CAPTURE_LEN.load(Ordering::Acquire) as usize * 2;
    if off >= total {
        return Some(0);
    }
    let n = dst.len().min(total - off);
    // SAFETY: completed capture, never freed; CAPTURE_ACTIVE false
    // and new requests are gated by logic::mic while saving.
    unsafe {
        core::ptr::copy_nonoverlapping((cap as *const u8).add(off), dst.as_mut_ptr(), n);
    }
    Some(n)
}

/// Integer floor sqrt (no floats/libm).
fn isqrt_u64(mut n: u64) -> u64 {
    let mut res: u64 = 0;
    let mut bit: u64 = 1 << 62;
    while bit != 0 {
        if n >= res + bit {
            n -= res + bit;
            res = (res >> 1) + bit;
        } else {
            res >>= 1;
        }
        bit >>= 2;
    }
    res
}

/// One-shot caps allocation; never freed. Null on OOM/bad layout.
fn alloc_caps(size: usize, align: usize, internal: bool) -> *mut u8 {
    let Ok(layout) = alloc::alloc::Layout::from_size_align(size, align) else {
        return core::ptr::null_mut();
    };
    let cap = if internal {
        esp_alloc::MemoryCapability::Internal
    } else {
        esp_alloc::MemoryCapability::External
    };
    // SAFETY: layout from constants; the allocation is leaked by
    // design (single owner, never freed).
    unsafe { esp_alloc::HEAP.alloc_caps(cap.into(), layout) }
}

fn report_error(code: u32) {
    CAPTURE_DONE.store(false, Ordering::Release);
    CAPTURE_ACTIVE.store(false, Ordering::Release);
    RESULT_ERR.store(code, Ordering::Release);
    RESULT_READY.store(true, Ordering::Release);
}

/// Publish `code` for the pending request, then park: future
/// requests are consumed and failed fast with the same code
/// instead of timing out. Never returns, never panics.
async fn fail(code: u32) -> ! {
    // Claim the request that triggered this failure so the park
    // loop does not re-report it after `take_result` cleared BUSY.
    let _ = REQ_SAMPLES.swap(0, Ordering::AcqRel);
    report_error(code);
    loop {
        if REQ_SAMPLES.swap(0, Ordering::AcqRel) != 0 {
            report_error(code);
        }
        Timer::after_millis(5).await;
    }
}

/// Microphone task: owns I2S1 RX. Spawns idle; allocates and
/// initializes on the first capture request, then starts one RX
/// transfer per request and stops it at the requested sample count.
#[embassy_executor::task]
pub async fn mic_task(
    i2s: I2S1<'static>,
    ch: DMA_CH3<'static>,
    bclk: GPIO15<'static>,
    ws: GPIO2<'static>,
    din: GPIO39<'static>,
) {
    // Lazy init: no allocation or I2S setup until first request.
    while REQ_SAMPLES.load(Ordering::Acquire) == 0 {
        Timer::after_millis(5).await;
    }

    // (1) PSRAM capture buffer: MAX_CAPTURE_BYTES, align 32.
    let cap_ptr = alloc_caps(MAX_CAPTURE_BYTES, 32, false);
    if cap_ptr.is_null() {
        fail(2).await;
    }
    CAPTURE_BUF.store(cap_ptr as usize, Ordering::Release);

    // (2) PSRAM download staging buffer: 8192 B, align 16.
    let stage_ptr = alloc_caps(DOWNLOAD_STAGE_BYTES, 16, false);
    if stage_ptr.is_null() {
        fail(2).await;
    }
    STAGE_BUF.store(stage_ptr as usize, Ordering::Release);

    // (3) PSRAM DMA stream buffer: 32 KiB, align 64 (GDMA-capable
    // PSRAM; internal RAM is kept for descriptors only).
    let dma_ptr = alloc_caps(DMA_BUF_BYTES, 64, false);
    if dma_ptr.is_null() {
        fail(2).await;
    }
    // SAFETY: fresh internal allocation exclusively owned here;
    // zeroed so the slice reference is fully initialized.
    unsafe { core::ptr::write_bytes(dma_ptr, 0, DMA_BUF_BYTES) };
    let dma_slice: &'static mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(dma_ptr, DMA_BUF_BYTES) };

    // (4) Internal descriptors: 16 x 12 B = 192 B, align 64 (slice
    // size a multiple of 64, as DMA cache maintenance requires).
    let desc_bytes = DMA_DESC_COUNT * core::mem::size_of::<DmaDescriptor>();
    let desc_ptr = alloc_caps(desc_bytes, 64, true);
    if desc_ptr.is_null() {
        fail(2).await;
    }
    // SAFETY: descriptor array exclusively owned; every element is
    // initialized to EMPTY before a slice reference is created.
    for i in 0..DMA_DESC_COUNT {
        unsafe {
            core::ptr::write(
                desc_ptr.cast::<DmaDescriptor>().add(i),
                DmaDescriptor::EMPTY,
            )
        };
    }
    let desc_slice: &'static mut [DmaDescriptor] = unsafe {
        core::slice::from_raw_parts_mut(desc_ptr.cast::<DmaDescriptor>(), DMA_DESC_COUNT)
    };

    let descs = match DmaAlignedMut::new(desc_slice) {
        Ok(v) => v,
        Err(_) => fail(2).await,
    };
    let buf = match DmaAlignedMut::new(dma_slice) {
        Ok(v) => v,
        Err(_) => fail(2).await,
    };
    let stream = match DmaRxStreamBuf::new(descs, buf) {
        Ok(v) => v,
        Err(_) => fail(2).await,
    };

    // (5) I2S1 RX: TDM Philips, 32-bit slots, right channel only
    // (left slot ignored), WS active low.
    let rx_unit = TdmUnitConfig::new_tdm_philips()
        .with_sample_rate(Rate::from_hz(SAMPLE_RATE_HZ))
        .with_data_format(DataFormat::Data32Channel32)
        .with_channels(Channels::RIGHT);
    let cfg = TdmConfig::new_tdm_philips()
        .with_rx_config(rx_unit)
        .with_ws_polarity(Polarity::ActiveLow);
    let i2s = match I2s::new(i2s, ch, cfg) {
        Ok(v) => v,
        Err(_) => fail(1).await,
    };
    let mut rx = i2s
        .into_async()
        .i2s_rx
        .with_bclk(bclk)
        .with_ws(ws)
        .with_din(din)
        .build();
    let mut stream = stream;

    let mut scratch = [0u8; 256];
    // 4-byte word assembly across pop boundaries within one
    // capture; a new capture restarts RX at a fresh frame boundary.
    let mut carry = [0u8; 4];

    loop {
        // Idle with RX stopped: no DMA buffer, no continuous drain,
        // so main-loop SD stalls during WAV saving cannot trip
        // DescriptorEmpty. Start a transfer only for a request.
        let cap_target = loop {
            let req = REQ_SAMPLES.swap(0, Ordering::AcqRel);
            if req != 0 {
                break req.min(MAX_CAPTURE_SAMPLES as u32);
            }
            Timer::after_millis(5).await;
        };
        let mut transfer = match rx.read(stream) {
            Ok(v) => v,
            Err((_, rx0, stream0)) => {
                rx = rx0;
                stream = stream0;
                fail(3).await;
            }
        };
        crate::dlog!("[MIC] RX started 16000Hz right-slot");

        let mut carry_len = 0usize;
        let mut cap_len: u32 = 0;
        let mut peak: u32 = 0;
        let mut sum_sq: u64 = 0;
        let mut clipped: u32 = 0;

        'capture: loop {
            if transfer.wait_for_available_async().await.is_err() {
                fail(4).await;
            }
            while transfer.available_bytes() > 0 {
                let n = transfer.pop(&mut scratch);
                if n == 0 {
                    break;
                }
                for &byte in &scratch[..n] {
                    carry[carry_len] = byte;
                    carry_len += 1;
                    if carry_len < 4 {
                        continue;
                    }
                    carry_len = 0;
                    // 24-bit sample in bits 31:8; `>> 14` is the
                    // official +12 dB voice scaling.
                    let raw = i32::from_le_bytes(carry);
                    let shifted = raw >> 14;
                    if shifted < i16::MIN as i32 || shifted > i16::MAX as i32 {
                        clipped += 1;
                    }
                    let sample = shifted.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                    let abs = (sample as i32).unsigned_abs();
                    if abs > peak {
                        peak = abs;
                    }
                    let v = sample as i64;
                    sum_sq += (v * v) as u64;
                    // SAFETY: cap_ptr exclusively owned by this task;
                    // cap_len < cap_target <= MAX_CAPTURE_SAMPLES
                    // keeps the write inside the capture buffer.
                    let dst = unsafe { cap_ptr.add(cap_len as usize * 2) };
                    let le = sample.to_le_bytes();
                    unsafe { core::ptr::copy_nonoverlapping(le.as_ptr(), dst, 2) };
                    cap_len += 1;
                    if cap_len >= cap_target {
                        break 'capture;
                    }
                }
            }
        }

        // Stop the DMA before publishing the result so the buffer
        // stays immutable while the host or SD path reads it.
        let (rx_back, stream_back) = transfer.stop();
        rx = rx_back;
        stream = stream_back;
        let rms = isqrt_u64(sum_sq / u64::from(cap_target));
        RESULT_SAMPLES.store(cap_target, Ordering::Release);
        RESULT_PEAK.store(peak, Ordering::Release);
        RESULT_RMS.store(rms as u32, Ordering::Release);
        RESULT_CLIPPED.store(clipped, Ordering::Release);
        CAPTURE_LEN.store(cap_target, Ordering::Release);
        RESULT_ERR.store(0, Ordering::Release);
        CAPTURE_DONE.store(true, Ordering::Release);
        CAPTURE_ACTIVE.store(false, Ordering::Release);
        RESULT_READY.store(true, Ordering::Release);
    }
}
