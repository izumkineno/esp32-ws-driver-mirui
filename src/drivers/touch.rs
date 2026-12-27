//! CST816S single-point capacitive touch driver + CPU1 sampler.
//!
//! Hardware dependencies: CST816S controller at I2C address 0x15 on the
//! shared I2C0 bus (`crate::esp::i2c_bus`, spinlock-serialized with the
//! PCF85063A RTC on CPU0; pins + reset pulse sequenced in `board.rs`);
//! TP_INT held as a pulled-up `Input` (currently polled reads only —
//! the line is kept owned for a future ISR-driven follow-up, plan §6 (1)).
//! Construct only AFTER the EXIO_PIN1 touch-reset pulse (board.rs) and
//! after the shared bus is installed (board.rs does both, in order).
//!
//! Porting notes (migration): the wire protocol below is controller-
//! specific; [`TouchSampler`] is the cross-core edge-detect layer
//! (samples on CPU1, edges queued in [`TouchQueue`] for CPU0).
//! Moving to another touch controller means replacing `read()`'s
//! register parsing and keeping `TouchSampler`'s semantics.

use esp_hal::{
    gpio::{Input, InputConfig, InputPin, Pull},
    i2c::master::Error as I2cError,
};
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicU16, Ordering},
};

pub const CST816S_ADDRESS: u8 = 0x15;
/// Touch bounds derived from the panel geometry — `display::LCD_WIDTH` /
/// `LCD_HEIGHT` is the single geometry source (see the size/flash
/// checklist in `board.rs`); do not hard-code a second copy here.
pub const TOUCH_WIDTH: u16 = crate::drivers::display::LCD_WIDTH as u16;
pub const TOUCH_HEIGHT: u16 = crate::drivers::display::LCD_HEIGHT as u16;

const DATA_START_REG: u8 = 0x02;
const CHIP_ID_REG: u8 = 0xA7;
const AUTO_SLEEP_REG: u8 = 0xFE;
const POINT_NUM_MAX: u8 = 1;

/// One touch contact in panel pixels (0..[`TOUCH_WIDTH`], already
/// bounds-checked by [`Cst816Touch::read`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TouchPoint {
    pub x: u16,
    pub y: u16,
}

pub struct Cst816Touch<'d> {
    interrupt: Input<'d>,
}

impl<'d> Cst816Touch<'d> {
    /// Creates a CST816S driver after the controller reset pulse is
    /// complete. Verifies the chip ID (reg 0xA7) and disables auto-sleep
    /// (reg 0xFE), mirroring esp_slint `touch/mod.rs:37-43` and the
    /// ESP-IDF driver it follows. Transfers go through the shared bus,
    /// which must already be installed by `board::init`.
    pub fn new(interrupt_pin: impl InputPin + 'd) -> Result<Self, I2cError> {
        let mut chip_id = [0u8; 1];
        crate::esp::i2c_bus::write_read(CST816S_ADDRESS, &[CHIP_ID_REG], &mut chip_id)?;
        crate::dlog!(
            "[DEBUG][{}] TOUCH: CST816S chip id=0x{:02X}",
            module_path!(),
            chip_id[0]
        );
        crate::esp::i2c_bus::write(CST816S_ADDRESS, &[AUTO_SLEEP_REG, 1])?;
        crate::dlog!("[INFO][{}] TOUCH: automatic sleep disabled", module_path!());

        let interrupt = Input::new(interrupt_pin, InputConfig::default().with_pull(Pull::Up));

        Ok(Self { interrupt })
    }

    /// Reads the first CST816S contact, if one is currently present.
    ///
    /// Parses reg 0x02, `[points, x_high, x_low, y_high, y_lo]`, caps the
    /// point count at one, and drops out-of-panel coordinates
    /// (>= [`TOUCH_WIDTH`] / [`TOUCH_HEIGHT`]) as `Ok(None)` (esp_slint
    /// `touch/mod.rs:69-87`). That `Ok(None)` is deliberately
    /// indistinguishable from a genuine no-touch sample: callers (the
    /// surface) therefore synthesize PointerUp at the last known
    /// contact coordinates on release. There is intentionally no
    /// distinct out-of-range signal (accepted for now).
    pub fn read(&mut self) -> Result<Option<TouchPoint>, I2cError> {
        let mut data = [0u8; 5];
        crate::esp::i2c_bus::write_read(CST816S_ADDRESS, &[DATA_START_REG], &mut data)?;

        let point_count = data[0].min(POINT_NUM_MAX);
        if point_count == 0 {
            return Ok(None);
        }

        let x = (((data[1] & 0x0F) as u16) << 8) | data[2] as u16;
        let y = (((data[3] & 0x0F) as u16) << 8) | data[4] as u16;

        if x >= TOUCH_WIDTH || y >= TOUCH_HEIGHT {
            return Ok(None);
        }

        Ok(Some(TouchPoint { x, y }))
    }

    /// TP_INT asserted level (low with touch data / finger down).
    /// Kept for a future INT-gated sampler; `TouchSampler`
    /// currently polls registers unconditionally (~1 ms on CPU1).
    #[allow(dead_code)]
    pub fn interrupt_asserted(&self) -> bool {
        self.interrupt.is_low()
    }

}

/// One edge-detected touch transition, produced on CPU1 by
/// [`TouchSampler`] and consumed on CPU0 by the surface's
/// `poll_event` (which maps edges onto mirui `InputEvent`s).
/// Coordinates are panel pixels; `Up` carries the last contact point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TouchEdge {
    Down,
    Move,
    Up,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TouchEvent {
    pub edge: TouchEdge,
    pub x: i32,
    pub y: i32,
}

/// Ring capacity in edges. CPU0 drains at step rate (<= 25 ms);
/// the sampler emits at most one edge per ~1 ms tick and only on
/// coordinate change, so 32 leaves comfortable headroom.
pub const TOUCH_QUEUE_CAP: usize = 32;

/// SPSC ring (CPU1 producer, CPU0 consumer) of touch edges.
/// Monotonic u16 head/tail counters (wrapping); occupancy is their
/// wrapping difference, slot index is counter % capacity. A full
/// ring drops the newest event: a dropped edge self-heals (the
/// sampler's `was_touching` still tracks the finger; an unpaired
/// Up is ignored by the recognizer, and the next Down re-syncs).
pub struct TouchQueue {
    buf: UnsafeCell<[TouchEvent; TOUCH_QUEUE_CAP]>,
    head: AtomicU16,
    tail: AtomicU16,
}

// SAFETY: single-producer / single-consumer discipline below orders
// slot access through the Release-store / Acquire-load head-tail
// handshake, so concurrent `&TouchQueue` sharing cannot alias a
// live slot unsynchronized.
unsafe impl Sync for TouchQueue {}

impl TouchQueue {
    /// Producer side (CPU1): enqueue one edge; `false` when full.
    pub fn push(&self, ev: TouchEvent) -> bool {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= TOUCH_QUEUE_CAP as u16 {
            return false;
        }
        // SAFETY: slot is free (occupancy < capacity) and only the
        // producer writes it; the consumer reads only slots below
        // the published head.
        unsafe {
            *self.buf.get().cast::<TouchEvent>().add((head as usize) % TOUCH_QUEUE_CAP) = ev;
        }
        self.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }

    /// Consumer side (CPU0): dequeue the oldest edge, if any.
    pub fn pop(&self) -> Option<TouchEvent> {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        // SAFETY: slot below the Acquire-loaded head was published
        // by the producer's Release store and stays ours until we
        // Release-store the advanced tail.
        let ev = unsafe {
            *self.buf.get().cast::<TouchEvent>().add((tail as usize) % TOUCH_QUEUE_CAP)
        };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(ev)
    }

    /// True when an unconsumed edge is queued (CPU0 wake check).
    pub fn is_pending(&self) -> bool {
        self.head.load(Ordering::Acquire) != self.tail.load(Ordering::Relaxed)
    }
}

static mut TOUCH_QUEUE: TouchQueue = TouchQueue {
    buf: UnsafeCell::new([TouchEvent {
        edge: TouchEdge::Down,
        x: 0,
        y: 0,
    }; TOUCH_QUEUE_CAP]),
    head: AtomicU16::new(0),
    tail: AtomicU16::new(0),
};

/// The single cross-core touch queue (CPU1 sampler -> CPU0 surface).
pub fn touch_queue() -> &'static TouchQueue {
    // SAFETY: static single instance, same pattern as FLUSH_QUEUE.
    unsafe { &*core::ptr::addr_of!(TOUCH_QUEUE) }
}

/// Second [`TouchQueue`] for CPU0-injected synthetic edges (remote
/// debug `cmd=touch` tap/drag scripts driven by `logic::debug_ops`).
/// Producer: CPU0 main loop only (`debug_ops::service`). Consumer:
/// CPU0 (`surface::poll_event`, drained before the real queue).
/// The CPU1 sampler keeps using [`TOUCH_QUEUE`] untouched, so the
/// cross-core SPSC contract of the original queue is preserved.
static mut INJECT_QUEUE: TouchQueue = TouchQueue {
    buf: UnsafeCell::new([TouchEvent {
        edge: TouchEdge::Down,
        x: 0,
        y: 0,
    }; TOUCH_QUEUE_CAP]),
    head: AtomicU16::new(0),
    tail: AtomicU16::new(0),
};

fn inject_queue() -> &'static TouchQueue {
    // SAFETY: static single instance, same pattern as TOUCH_QUEUE.
    unsafe { &*core::ptr::addr_of!(INJECT_QUEUE) }
}

/// Enqueue one CPU0-injected synthetic edge. Producer is the CPU0
/// main loop only (`debug_ops::service`, tick-paced tap/drag script);
/// consumer is `poll_event` on the same core. Returns `false` when
/// full (drop-newest, same [`TouchQueue::push`] semantics).
pub fn inject_push(ev: TouchEvent) -> bool {
    inject_queue().push(ev)
}

/// Dequeue the oldest CPU0-injected synthetic edge, if any.
/// Consumer is `poll_event` on CPU0 only.
pub fn inject_pop() -> Option<TouchEvent> {
    inject_queue().pop()
}

/// CPU1-side touch sampler: owns the CST816S driver, polls it, and
/// edge-detects samples into [`TouchQueue`] events. Edge semantics
/// mirror mirui's porting-doc `map_touch_sample`: first contact ->
/// Down, coordinate change -> Move (unchanged samples emit
/// nothing), release -> Up at the last contact coordinates. I2C
/// errors hold state (no false Up).
pub struct TouchSampler<'d> {
    touch: Option<Cst816Touch<'d>>,
    was_touching: bool,
    last_x: u16,
    last_y: u16,
}

impl<'d> TouchSampler<'d> {
    pub fn new(touch: Option<Cst816Touch<'d>>) -> Self {
        Self {
            touch,
            was_touching: false,
            last_x: 0,
            last_y: 0,
        }
    }

    /// One poll: read the controller once and queue any edge.
    pub fn sample(&mut self, queue: &TouchQueue) {
        let Some(touch) = self.touch.as_mut() else {
            return;
        };
        match touch.read() {
            Ok(Some(point)) => {
                let edge = if !self.was_touching {
                    Some(TouchEdge::Down)
                } else if point.x != self.last_x || point.y != self.last_y {
                    Some(TouchEdge::Move)
                } else {
                    None
                };
                self.last_x = point.x;
                self.last_y = point.y;
                self.was_touching = true;
                if let Some(edge) = edge {
                    queue.push(TouchEvent {
                        edge,
                        x: i32::from(point.x),
                        y: i32::from(point.y),
                    });
                }
            }
            Ok(None) => {
                if self.was_touching {
                    self.was_touching = false;
                    queue.push(TouchEvent {
                        edge: TouchEdge::Up,
                        x: i32::from(self.last_x),
                        y: i32::from(self.last_y),
                    });
                }
            }
            Err(_) => {}
        }
    }
}
