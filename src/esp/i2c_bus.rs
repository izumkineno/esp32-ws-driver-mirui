//! Shared I2C0 bus, serialized across CPU0 and the CPU1 touch sampler.
//!
//! One `esp_hal` blocking `I2c` master (GPIO10 SCL / GPIO11 SDA at
//! 400 kHz; pins selected in `board.rs`) serves every runtime I2C0
//! device:
//! - CST816S touch at 0x15 — CPU0 at construction (`drivers::touch`),
//!   then the CPU1 idle sampler between flush jobs.
//! - PCF85063A RTC at 0x51 — CPU0 (`drivers::rtc`, NTP task path).
//!
//! The TCA9554 expander (0x20) is boot-sequencing only and never goes
//! through this module: `board::init` uses its local I2C handle for
//! those writes, then moves the handle here after the last one.
//!
//! [`install`] is called exactly once, from `board::init`, before the
//! CPU1 flush core starts. [`write`]/[`write_read`] spin on an atomic
//! lock, so callers must never re-enter (no `I2c` method calls back
//! into this module) and must not hold the bus across an `.await` —
//! neither builtin does: the transfer runs to completion under the
//! guard.

use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, Ordering},
};

use esp_hal::{i2c::master::I2c, Blocking};

struct SharedBus {
    locked: AtomicBool,
    i2c: UnsafeCell<Option<I2c<'static, Blocking>>>,
}

// SAFETY: the only users are the CPU0 main/NTP task and the CPU1 idle
// touch sampler, and every access to `i2c` (including `install`)
// happens while holding `locked` via the RAII guard below, whose
// Acquire/Release pairing makes each holder's accesses happen-before
// the next holder's. No interrupt handler uses I2C, and a transfer is
// a single synchronous blocking call (~0.2 ms), so spinning on the
// lock serializes both cores without the interrupt masking a
// `critical_section::Mutex` would need.
unsafe impl Sync for SharedBus {}

static BUS: SharedBus = SharedBus {
    locked: AtomicBool::new(false),
    i2c: UnsafeCell::new(None),
};

/// Releases the bus lock on drop, including panic unwinds.
struct BusGuard;

impl Drop for BusGuard {
    fn drop(&mut self) {
        BUS.locked.store(false, Ordering::Release);
    }
}

fn acquire() -> BusGuard {
    while BUS
        .locked
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    BusGuard
}

/// Runs `f` with the installed bus under the lock.
///
/// # Panics
/// Panics if called before [`install`].
fn with_bus<R>(f: impl FnOnce(&mut I2c<'static, Blocking>) -> R) -> R {
    let _guard = acquire();
    // SAFETY: `_guard` holds the lock for this whole call, so no other
    // core or task can access the cell concurrently, and the Release
    // store in `BusGuard::drop` publishes this call's accesses to the
    // next acquirer (Acquire).
    let slot = unsafe { &mut *BUS.i2c.get() };
    let i2c = slot
        .as_mut()
        .expect("shared I2C0 bus used before i2c_bus::install");
    f(i2c)
}

/// Installs the I2C0 master as the shared bus. Called once by
/// `board::init` after the last boot-only TCA9554 write.
///
/// # Panics
/// Panics if the bus was already installed.
pub(crate) fn install(i2c: I2c<'static, Blocking>) {
    let _guard = acquire();
    // SAFETY: same lock discipline as `with_bus`; at boot the CPU1
    // flush core (the only other runtime bus user) has not started yet.
    let slot = unsafe { &mut *BUS.i2c.get() };
    assert!(slot.is_none(), "shared I2C0 bus installed twice");
    *slot = Some(i2c);
}

/// Writes `bytes` to the device at `address`, under the bus lock.
///
/// # Panics
/// Panics if called before [`install`].
pub(crate) fn write(address: u8, bytes: &[u8]) -> Result<(), esp_hal::i2c::master::Error> {
    with_bus(|i2c| i2c.write(address, bytes))
}

/// Writes `bytes`, then reads into `read`, under the bus lock.
///
/// # Panics
/// Panics if called before [`install`].
pub(crate) fn write_read(
    address: u8,
    bytes: &[u8],
    read: &mut [u8],
) -> Result<(), esp_hal::i2c::master::Error> {
    with_bus(|i2c| i2c.write_read(address, bytes, read))
}
