//! BLE central driver: scan for nearby peripherals and connect
//! to one at a time (trouble-host central, esp-radio `BleConnector`).
//! No GATT in v1: scan + connect + disconnect only — a connected
//! peer is held open (the link itself is the feature), attribute
//! traffic arrives with a later GATT stage.
//!
//! Lifecycle: nothing radio-related runs until [`start`] is called
//! (first entry to the BLE page): the controller needs heap, so it
//! is allocated lazily, not at boot. `start` is init-once until
//! reboot: `BleConnector::new` consumes the BT peripheral and a
//! failed init publishes `BLE_ST_FAILED` with no tasks spawned
//! (mirrors `wifi::start`'s honesty — a retry would re-take taken
//! singletons, so treat failure as terminal until reboot). Never
//! drop the connector: it owns the controller init guard and the
//! Stack below keeps it alive inside the leaked static slot.
//! Tasks spawned here:
//! - `ble_runner`: owns the trouble `Runner`; polls it forever
//!   (restarting after an error). Advertising reports reach the
//!   peer table through its `EventHandler` (see module discipline
//!   below).
//! - `ble_central`: the state machine — loads `BLE.CFG` from SD
//!   root, auto-connects the saved peer when flagged, scans while
//!   [`set_scan`] is on, connects on [`request_connect`], saves the
//!   new peer to `BLE.CFG`, forgets on [`set_forget`], drops the
//!   link on [`disconnect`].
//!
//! Heap notes (270,872 B internal total: 64 KiB reclaimed + 172,568 B
//! BSS + 32 KiB reclaimed D-cache; ~60 KiB boot baseline and the lazy
//! WiFi bring-up already costs ~50-60 KiB more): controller configured
//! with `max_connections=2` activity slots (one for scanning plus one
//! for connection initiation) while host resources stay sized to 1
//! connection / 1 L2CAP channel, and the packet pool (16 x 251 B),
//! peer/saved tables,
//! `HostResources`, `Stack`, `Runner` and both task futures are PSRAM
//! slices leaked to `'static` via the `alloc_psram_slice` precedent —
//! the internal heap only pays for the controller bring-up itself, and
//! those PSRAM allocations never touch the dram_seg main-stack budget.
//! BLE+coex added ~28.6 KiB of linked BSS, so BSS_HEAP was trimmed by
//! 36,864 B (to 172,568 B) to restore the CPU0 stack reserve to
//! ~71,272 B; `ESP_RTOS_CONFIG_SWITCH_STACK_SIZE=1024`
//! (.cargo/config.toml) also frees 2 KiB of dram_seg for that BSS. The
//! esp-radio controller task stack stays at its 8192 default until
//! measured.
//! All SD access goes through the `sd_ops` queue from the central
//! task (the main loop owns the card); saves are non-fatal — the
//! RAM mirrors stay authoritative on error.
//!
//! Mailbox/shared-state discipline: all tasks run on the CPU0
//! embassy executor and every shared-buffer access below is a
//! short synchronous copy between await points, so plain statics
//! are safe without locks (same reasoning as `wifi`/`audio_out`).
//! The scan `EventHandler` only does synchronous copies too — it
//! runs inside the runner's poll, never across an await. State,
//! peer count and active-peer are atomics for the UI/main loop.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering};

use bt_hci::controller::ExternalController;
use bt_hci::param::{AddrKind, BdAddr, LeAdvEventKind};
use embassy_executor::Spawner;
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Timer};
use esp_hal::peripherals::BT;
use esp_radio::ble::controller::BleConnector;
use trouble_host::connection::{
    ConnectConfig, Connection, ConnectionEvent, RequestedConnParams, ScanConfig,
};
use trouble_host::prelude::{EventHandler, Runner};
use trouble_host::scan::{LeAdvReportsIter, Scanner};
use trouble_host::{Address, HostResources, Packet, PacketPool, Stack};

/// State codes published to the model/UI.
pub const BLE_ST_OFF: u8 = 0;
pub const BLE_ST_INIT: u8 = 1;
pub const BLE_ST_SCAN: u8 = 2;
pub const BLE_ST_CONNECTING: u8 = 3;
pub const BLE_ST_CONNECTED: u8 = 4;
pub const BLE_ST_FAILED: u8 = 5;

/// Peer-table capacity (scan dedup cap).
pub const BLE_PEERS_MAX: usize = 5;
/// `active_peer()` value: no active peer.
pub const BLE_ACTIVE_NONE: u8 = 0xFF;
/// `active_peer()` value: the saved `BLE.CFG` peer is active.
pub const BLE_ACTIVE_SAVED: u8 = 0xFE;

const CONN_REQ_NONE: u8 = BLE_ACTIVE_NONE;
const CONNECT_TIMEOUT_MS: u64 = 10_000;
const FAILED_HOLD_MS: u64 = 1_000;

#[derive(Clone, Copy)]
struct PeerEntry {
    /// Display order (MSB first); wire order is its reverse.
    mac: [u8; 6],
    /// 0 = public, 1 = random.
    addr_type: u8,
    rssi: i16,
    name_len: u8,
    /// Zero-filled beyond `name_len`.
    name: [u8; 32],
    connectable: bool,
}

impl PeerEntry {
    const EMPTY: Self = Self {
        mac: [0; 6],
        addr_type: 0,
        rssi: 0,
        name_len: 0,
        name: [0; 32],
        connectable: false,
    };
}

#[derive(Clone, Copy)]
struct SavedPeer {
    mac: [u8; 6],
    addr_type: u8,
    name_len: u8,
    name: [u8; 32],
    auto_connect: bool,
}

impl SavedPeer {
    const EMPTY: Self = Self {
        mac: [0; 6],
        addr_type: 0,
        name_len: 0,
        name: [0; 32],
        auto_connect: false,
    };
}

// --- Mailboxes and shared state (see module docs) ---
static STARTED: AtomicBool = AtomicBool::new(false);
static BLE_STATE: AtomicU8 = AtomicU8::new(BLE_ST_OFF);
static PEER_COUNT: AtomicU8 = AtomicU8::new(0);
static ACTIVE_PEER: AtomicU8 = AtomicU8::new(BLE_ACTIVE_NONE);
static SCAN_ON: AtomicBool = AtomicBool::new(false);
static CONN_REQ: AtomicU8 = AtomicU8::new(CONN_REQ_NONE);
static DISCONN_REQ: AtomicBool = AtomicBool::new(false);
static FORGET_REQ: AtomicBool = AtomicBool::new(false);
static SAVED_PRESENT: AtomicBool = AtomicBool::new(false);

// Peer/saved tables live in PSRAM (allocated in `start`): every
// dram_seg byte counts against the main-stack guard (see the heap
// note in esp/board.rs). Pointers stay null until `start` runs;
// copy fns null-check, the runner handler only fires post-start.
static PEERS_PTR: AtomicUsize = AtomicUsize::new(0);
static SAVED_PTR: AtomicUsize = AtomicUsize::new(0);

/// SAFETY: caller guarantees the table is allocated (post-`start`
/// writers) or null-checked (copy fns). Synchronous copies only.
unsafe fn peers_mut() -> &'static mut [PeerEntry; BLE_PEERS_MAX] {
    &mut *(PEERS_PTR.load(Ordering::Relaxed) as *mut [PeerEntry; BLE_PEERS_MAX])
}

/// SAFETY: see `peers_mut`.
unsafe fn saved_mut() -> &'static mut SavedPeer {
    &mut *(SAVED_PTR.load(Ordering::Relaxed) as *mut SavedPeer)
}

/// Current state (`BLE_ST_*`).
pub fn state() -> u8 {
    BLE_STATE.load(Ordering::Relaxed)
}

/// Number of distinct peers in the scan table.
pub fn peer_count() -> u8 {
    PEER_COUNT.load(Ordering::Relaxed)
}

/// Active peer: table index, `BLE_ACTIVE_SAVED`, or `BLE_ACTIVE_NONE`.
pub fn active_peer() -> u8 {
    ACTIVE_PEER.load(Ordering::Relaxed)
}

/// Turn scanning on/off (consumed by the central task; publishing
/// takes effect on its next mailbox tick, no restart needed).
pub fn set_scan(on: bool) {
    SCAN_ON.store(on, Ordering::Relaxed);
}

/// Ask the central task to connect to peer `idx` (snapshot of its
/// mac/addr_type/name is taken when the request is consumed).
pub fn request_connect(idx: u8) {
    CONN_REQ.store(idx, Ordering::Relaxed);
}

/// Ask the central task to forget the saved peer: disconnect if
/// connected, delete `BLE.CFG`, clear the saved mirrors.
pub fn set_forget() {
    FORGET_REQ.store(true, Ordering::Relaxed);
}

/// Ask the central task to drop the current connection.
pub fn disconnect() {
    DISCONN_REQ.store(true, Ordering::Relaxed);
}

/// Copy peer `idx` out (false = invalid idx). `name_out` is
/// zero-filled beyond the name length (the table keeps it so).
pub fn copy_peer(
    idx: u8,
    name_out: &mut [u8; 32],
    mac_out: &mut [u8; 6],
    rssi_out: &mut i16,
    conn_out: &mut bool,
) -> bool {
    let idx = idx as usize;
    if idx >= PEER_COUNT.load(Ordering::Relaxed) as usize || PEERS_PTR.load(Ordering::Relaxed) == 0 {
        return false;
    }
    // SAFETY: synchronous copy; writers are sync copies too (see
    // module docs).
    let entry = unsafe { &peers_mut()[idx] };
    *mac_out = entry.mac;
    *rssi_out = entry.rssi;
    *conn_out = entry.connectable;
    name_out.copy_from_slice(&entry.name);
    true
}

/// Whether a saved peer (from `BLE.CFG` or a successful connect) exists.
pub fn saved_present() -> bool {
    SAVED_PRESENT.load(Ordering::Relaxed)
}

/// Copy the saved peer name; returns its length (0 = none saved).
pub fn copy_saved_name(out: &mut [u8; 32]) -> usize {
    if !SAVED_PRESENT.load(Ordering::Relaxed) || SAVED_PTR.load(Ordering::Relaxed) == 0 {
        *out = [0; 32];
        return 0;
    }
    // SAFETY: synchronous copy (see module docs).
    let saved = unsafe { &*saved_mut() };
    out.copy_from_slice(&saved.name);
    saved.name_len as usize
}

/// Copy the saved peer MAC (false = none saved).
pub fn copy_saved_mac(out: &mut [u8; 6]) -> bool {
    if !SAVED_PRESENT.load(Ordering::Relaxed) || SAVED_PTR.load(Ordering::Relaxed) == 0 {
        *out = [0; 6];
        return false;
    }
    // SAFETY: synchronous copy (see module docs).
    *out = unsafe { saved_mut().mac };
    true
}

fn set_state(state: u8) {
    BLE_STATE.store(state, Ordering::Relaxed);
}

fn publish_saved(saved: &SavedPeer) {
    // SAFETY: synchronous copy (see module docs).
    unsafe { *saved_mut() = *saved };
    SAVED_PRESENT.store(true, Ordering::Relaxed);
}

fn clear_saved() {
    // SAFETY: synchronous copy (see module docs).
    unsafe { *saved_mut() = SavedPeer::EMPTY };
    SAVED_PRESENT.store(false, Ordering::Relaxed);
}

// --- PSRAM packet pool (clone of trouble's StaticPacketPool shape) ---
const POOL_MTU: usize = 251;
const POOL_N: usize = 16;

static POOL_BASE: AtomicUsize = AtomicUsize::new(0);
static POOL_FREE: AtomicU32 = AtomicU32::new(0);

/// Packet backed by one PSRAM pool slot; Drop returns the slot.
pub struct PsramPacket {
    slot: u8,
}

impl Packet for PsramPacket {}

fn packet_ptr(slot: u8) -> *mut u8 {
    let base = POOL_BASE.load(Ordering::Relaxed);
    (base as *mut u8).wrapping_add(slot as usize * POOL_MTU)
}

impl AsRef<[u8]> for PsramPacket {
    fn as_ref(&self) -> &[u8] {
        if POOL_BASE.load(Ordering::Relaxed) == 0 {
            return &[];
        }
        // SAFETY: the slot is exclusively ours while allocated
        // (free-mask claim in `allocate`); backing is 'static PSRAM.
        unsafe { core::slice::from_raw_parts(packet_ptr(self.slot), POOL_MTU) }
    }
}

impl AsMut<[u8]> for PsramPacket {
    fn as_mut(&mut self) -> &mut [u8] {
        if POOL_BASE.load(Ordering::Relaxed) == 0 {
            return &mut [];
        }
        // SAFETY: same exclusivity argument as `AsRef`.
        unsafe { core::slice::from_raw_parts_mut(packet_ptr(self.slot), POOL_MTU) }
    }
}

impl Drop for PsramPacket {
    fn drop(&mut self) {
        POOL_FREE.fetch_or(1u32 << self.slot, Ordering::Relaxed);
    }
}

/// Custom packet pool over the PSRAM backing installed by [`start`]
/// (trouble's `DefaultPacketPool` would put its buffers in internal
/// BSS; see module heap notes).
pub struct PsramPool;

impl PacketPool for PsramPool {
    type Packet = PsramPacket;
    const MTU: usize = POOL_MTU;

    fn allocate() -> Option<Self::Packet> {
        loop {
            let free = POOL_FREE.load(Ordering::Relaxed);
            if free == 0 {
                return None;
            }
            let slot = free.trailing_zeros() as u8;
            if POOL_FREE
                .compare_exchange_weak(
                    free,
                    free & !(1u32 << slot),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                return Some(PsramPacket { slot });
            }
        }
    }

    fn capacity() -> usize {
        POOL_N
    }
}

type BleController = ExternalController<BleConnector<'static>, 1>;
type BleResources = HostResources<BleController, PsramPool, 1, 1>;
type BleStack = Stack<'static, BleController, PsramPool>;

/// Bring the controller up (once): runner + central tasks spawned.
/// On connector init or task spawn failure the state publishes
/// `BLE_ST_FAILED` and no live controller is left running; treat
/// that as terminal until reboot (the BT singleton is consumed
/// either way — see module docs).
pub fn start(spawner: Spawner, bt: BT<'static>) {
    if STARTED.swap(true, Ordering::Relaxed) {
        crate::dlog!("[BLE] start() called again; init-once, ignored");
        return;
    }
    set_state(BLE_ST_INIT);
    crate::dlog!("[BLE] starting controller (2 activity slots, 1 host connection)");

    // PSRAM packet-pool backing (never freed; leaked 'static).
    let backing = crate::esp::board::alloc_psram_slice::<u8>(POOL_MTU * POOL_N);
    POOL_BASE.store(backing.as_ptr() as usize, Ordering::Relaxed);
    POOL_FREE.store((1u32 << POOL_N) - 1, Ordering::Relaxed);
    // Peer/saved tables in PSRAM (see statics note); the allocator
    // zeroes, which matches PeerEntry::EMPTY / SavedPeer::EMPTY.
    let peers_slot = crate::esp::board::alloc_psram_slice::<PeerEntry>(BLE_PEERS_MAX);
    PEERS_PTR.store(peers_slot.as_ptr() as usize, Ordering::Relaxed);
    let saved_slot = crate::esp::board::alloc_psram_slice::<SavedPeer>(1);
    SAVED_PTR.store(saved_slot.as_ptr() as usize, Ordering::Relaxed);

    // esp-radio maps max_connections to the controller's activity-slot
    // count on ESP32-S3: 1 slot only covers scanning, leaving no slot
    // for connection initiation. Use 2 slots (scan + one connection)
    // while HostResources<..., 1, 1> caps actual host connections to 1.
    let connector = match BleConnector::new(
        bt,
        esp_radio::ble::Config::default().with_max_connections(2).with_scan_duplicate_list_count(10),
    ) {
        Ok(c) => c,
        Err(error) => {
            crate::dlog!("[BLE] connector init failed: {:?}", error);
            set_state(BLE_ST_FAILED);
            return;
        }
    };
    let controller: BleController = ExternalController::new(connector);

    // HostResources contains ownership types and must be initialized
    // through MaybeUninit::write (the PSRAM slice is zero-filled);
    // the stack borrows it for 'static.
    let resources_slot =
        crate::esp::board::alloc_psram_slice::<core::mem::MaybeUninit<BleResources>>(1);
    resources_slot[0].write(BleResources::new());
    let resources: &'static mut BleResources =
        unsafe { &mut *resources_slot[0].as_mut_ptr() };
    // Fixed static-random own address (display C6:4D:3C:2D:1E:01;
    // `Address::random` takes wire order). Only used as the scan /
    // connecting own-address type — never advertised.
    let stack = trouble_host::new(controller, resources)
        .set_random_address(Address::random([0x01, 0x1e, 0x2d, 0x3c, 0x4d, 0xc6]))
        .build();
    // MaybeUninit::write, not assignment: the PSRAM slice is
    // zero-filled, so the slot holds no initialized BleStack yet.
    let stack_slot =
        crate::esp::board::alloc_psram_slice::<core::mem::MaybeUninit<BleStack>>(1);
    stack_slot[0].write(stack);
    let stack: &'static BleStack = unsafe { &*stack_slot[0].as_ptr() };
    // Runner lives in PSRAM too: passed by value its ~1.4 KiB storage
    // lands in the executor task pool in dram_seg (link stack guard).
    // MaybeUninit::write again: the zero-filled slot is uninitialized.
    let runner_slot =
        crate::esp::board::alloc_psram_slice::<core::mem::MaybeUninit<Runner<'static, BleController, PsramPool>>>(1);
    runner_slot[0].write(stack.runner());
    let runner: &'static mut Runner<'static, BleController, PsramPool> =
        unsafe { &mut *runner_slot[0].as_mut_ptr() };

    // embassy-executor 0.10: the task fn builds the spawn token; the
    // spawner enqueues it. Any failure publishes BLE_ST_FAILED so the
    // UI never reports success for a controller with no tasks.
    match ble_runner(runner) {
        Ok(token) => {
            let _ = spawner.spawn(token);
        }
        Err(_) => {
            crate::dlog!("[BLE] runner spawn failed");
            set_state(BLE_ST_FAILED);
            return;
        }
    }
    match ble_central(stack) {
        Ok(token) => {
            let _ = spawner.spawn(token);
        }
        Err(_) => {
            crate::dlog!("[BLE] central spawn failed");
            set_state(BLE_ST_FAILED);
            return;
        }
    }
    crate::dlog!("[BLE] runner + central tasks spawned");
}

/// Pin-move a future into PSRAM so its large state machine does not
/// live in the executor task pool in dram_seg (stack-guard budget).
struct PsramFuture<F: core::future::Future + 'static> {
    fut: *mut F,
}

impl<F: core::future::Future + 'static> core::future::Future for PsramFuture<F> {
    type Output = F::Output;
    fn poll(
        mut self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<F::Output> {
        // SAFETY: 'static PSRAM allocation, pinned by construction
        // (never moved after `psram_future`), polled only here.
        unsafe { core::pin::Pin::new_unchecked(&mut *self.fut).poll(cx) }
    }
}

fn psram_future<F: core::future::Future + 'static>(f: F) -> PsramFuture<F> {
    let slot = crate::esp::board::alloc_psram_slice::<core::mem::MaybeUninit<F>>(1);
    slot[0].write(f);
    PsramFuture {
        fut: slot[0].as_mut_ptr(),
    }
}

#[embassy_executor::task]
async fn ble_runner(runner: &'static mut Runner<'static, BleController, PsramPool>) {
    psram_future(runner_loop(runner)).await;
}

async fn runner_loop(mut runner: &'static mut Runner<'static, BleController, PsramPool>) {
    loop {
        let handler = ScanHandler;
        match runner.run_with_handler(&handler).await {
            Ok(()) => crate::dlog!("[BLE] runner exited; restarting"),
            Err(error) => crate::dlog!("[BLE] runner error: {:?}; restarting", error),
        }
        Timer::after_millis(100).await;
    }
}

/// Advertising reports -> peer table (synchronous copies only).
struct ScanHandler;

impl EventHandler for ScanHandler {
    fn on_adv_reports(&self, mut reports: LeAdvReportsIter<'_>) {
        while let Some(Ok(report)) = reports.next() {
            note_report(
                report.addr.raw(),
                report.addr_kind.as_raw(),
                report.rssi,
                report.event_kind,
                report.data,
            );
        }
    }
}

fn note_report(
    addr_wire: &[u8],
    addr_kind_raw: u8,
    rssi: i8,
    event_kind: LeAdvEventKind,
    data: &[u8],
) {
    if addr_wire.len() < 6 {
        return;
    }
    // Store display order (MSB first); HCI wire order is reversed.
    let mut mac = [0u8; 6];
    for (i, b) in mac.iter_mut().enumerate() {
        *b = addr_wire[5 - i];
    }
    let addr_type = addr_kind_raw & 1;
    let connectable = matches!(
        event_kind,
        LeAdvEventKind::AdvInd | LeAdvEventKind::AdvDirectInd
    );
    let (name, name_len) = extract_name(data);
    // SAFETY: synchronous copy; runs inside the runner poll with no
    // await in between (see module docs).
    unsafe {
        let count = PEER_COUNT.load(Ordering::Relaxed) as usize;
        let mut found = None;
        for i in 0..count {
            if peers_mut()[i].mac == mac && peers_mut()[i].addr_type == addr_type {
                found = Some(i);
                break;
            }
        }
        match found {
            Some(i) => {
                peers_mut()[i].rssi = i16::from(rssi);
                peers_mut()[i].connectable = connectable;
                if name_len > 0 {
                    peers_mut()[i].name = name;
                    peers_mut()[i].name_len = name_len;
                }
            }
            None if count < BLE_PEERS_MAX => {
                peers_mut()[count] = PeerEntry {
                    mac,
                    addr_type,
                    rssi: i16::from(rssi),
                    name_len,
                    name,
                    connectable,
                };
                PEER_COUNT.store((count + 1) as u8, Ordering::Relaxed);
                crate::dlog!(
                    "[BLE] peer {}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X} rssi={}",
                    if addr_type == 1 { "rand" } else { "pub" },
                    mac[0], mac[1], mac[2], mac[3], mac[4], mac[5],
                    rssi
                );
            }
            // Table full: new addresses are ignored, existing ones
            // still update above.
            None => {}
        }
    }
}

/// Extract a display name from advertising data: complete local
/// name (0x09) preferred, else shortened (0x08), else empty.
fn extract_name(data: &[u8]) -> ([u8; 32], u8) {
    let mut complete = ([0u8; 32], 0u8);
    let mut shortened = ([0u8; 32], 0u8);
    let mut i = 0usize;
    while i < data.len() {
        let len = data[i] as usize;
        if len == 0 || i + 1 + len > data.len() {
            break;
        }
        let payload = &data[i + 2..i + 1 + len];
        match data[i + 1] {
            0x09 => copy_name(payload, &mut complete),
            0x08 => copy_name(payload, &mut shortened),
            _ => {}
        }
        i += 1 + len;
    }
    if complete.1 > 0 { complete } else { shortened }
}

fn copy_name(payload: &[u8], out: &mut ([u8; 32], u8)) {
    let n = payload.len().min(32);
    out.0 = [0; 32];
    out.0[..n].copy_from_slice(&payload[..n]);
    out.1 = n as u8;
}

fn log_mac(tag: &str, mac: &[u8; 6]) {
    crate::dlog!(
        "[BLE] {} {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        tag, mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    );
}

// --- Saved peer (SD root file BLE.CFG) ---
// Format: magic(8) + ver(1) + mac(6) + addr_type(1) + name_len(1)
// + name (<=31 B) + auto_connect(1). Total <= 49 B, one chunk.
// All SD access goes through the sd_ops queue (main loop owns the
// card); sequences hold the ops lock.
const BLE_PATH: &[u8] = b"BLE.CFG";
const BLE_MAGIC: &[u8; 8] = b"MIRUIB1\0";
const BLE_VER: u8 = 1;

enum SavedLoad {
    Found(SavedPeer),
    NotFound,
    Retryable,
}

async fn ops_exec_retry(op: u32, path: &[u8], data: &[u8], want: u32) -> (u32, u32) {
    for _ in 0..100 {
        let r = crate::logic::sd_ops::execute(op, path, b"", 0, data, want).await;
        if r.0 != crate::logic::sd_ops::RESP_BUSY {
            return r;
        }
        Timer::after_millis(10).await;
    }
    (crate::logic::sd_ops::RESP_BUSY, 0)
}

fn peer_to_bytes(peer: &SavedPeer, out: &mut [u8; 49]) -> usize {
    let n = peer.name_len as usize;
    out[..8].copy_from_slice(BLE_MAGIC);
    out[8] = BLE_VER;
    out[9..15].copy_from_slice(&peer.mac);
    out[15] = peer.addr_type;
    out[16] = peer.name_len;
    out[17..17 + n].copy_from_slice(&peer.name[..n]);
    out[17 + n] = u8::from(peer.auto_connect);
    18 + n
}

fn peer_from_bytes(b: &[u8]) -> Option<SavedPeer> {
    if b.len() < 18 || &b[..8] != BLE_MAGIC || b[8] != BLE_VER {
        return None;
    }
    let addr_type = b[15];
    let name_len = b[16] as usize;
    if addr_type > 1 || name_len > 31 || b.len() != 18 + name_len {
        return None;
    }
    let mut peer = SavedPeer::EMPTY;
    peer.mac.copy_from_slice(&b[9..15]);
    peer.addr_type = addr_type;
    peer.name_len = name_len as u8;
    peer.name[..name_len].copy_from_slice(&b[17..17 + name_len]);
    peer.auto_connect = b[17 + name_len] != 0;
    Some(peer)
}

async fn load_saved() -> SavedLoad {
    use crate::logic::sd_ops as ops;
    ops::acquire_seq().await;
    let (code, len) = ops_exec_retry(ops::OP_READ, BLE_PATH, &[], 64).await;
    let parsed = if code == 0 {
        peer_from_bytes(ops::response_bytes(len))
    } else {
        None
    };
    ops::release_result();
    ops::release_seq();
    match (code, parsed) {
        (0, Some(peer)) => SavedLoad::Found(peer),
        (0, None) => SavedLoad::NotFound,
        // Missing file is normal; a missing card/FS must not block
        // bringing the BLE controller up (scan/connect need no SD;
        // a later connect re-saves BLE.CFG once a card is present).
        (4, _) => SavedLoad::NotFound,
        (c, _) if c == crate::drivers::sd_write::WErr::NotMount as u32
            || c == crate::drivers::sd_write::WErr::NotFs as u32 =>
        {
            crate::dlog!("[BLE] BLE.CFG unavailable (code={}); starting without saved peer", c);
            SavedLoad::NotFound
        }
        _ => SavedLoad::Retryable,
    }
}

async fn save_saved(peer: &SavedPeer) {
    use crate::logic::sd_ops as ops;
    let mut buf = [0u8; 49];
    let n = peer_to_bytes(peer, &mut buf);
    ops::acquire_seq().await;
    let (c1, _) = ops_exec_retry(ops::OP_WRITE_BEGIN, BLE_PATH, &[], 0).await;
    ops::release_result();
    let mut codes = (c1, 0u32, 0u32);
    if c1 == 0 {
        let (c2, _) = ops_exec_retry(ops::OP_WRITE_CHUNK, b"", &buf[..n], 0).await;
        ops::release_result();
        codes.1 = c2;
        if c2 == 0 {
            let (c3, _) = ops_exec_retry(ops::OP_WRITE_FINISH, b"", &[], 0).await;
            ops::release_result();
            codes.2 = c3;
        }
    }
    ops::release_seq();
    if codes.0 == 0 && codes.1 == 0 && codes.2 == 0 {
        crate::dlog!("[BLE] peer saved to SD BLE.CFG");
    } else {
        // Non-fatal: the RAM mirror stays authoritative.
        crate::dlog!(
            "[BLE] save BLE.CFG failed (begin={} chunk={} finish={}); mirror kept in RAM",
            codes.0, codes.1, codes.2
        );
    }
}

async fn forget_saved() {
    use crate::logic::sd_ops as ops;
    ops::acquire_seq().await;
    let (code, _) = ops_exec_retry(ops::OP_DELETE, BLE_PATH, &[], 0).await;
    ops::release_result();
    ops::release_seq();
    crate::dlog!("[BLE] saved peer forgotten (delete code={})", code);
}

enum PhaseEnd {
    ConnectRequested,
    ForgetRequested,
    ScanOff,
    ScanError,
}

/// Snapshot (mac, addr_type, name, name_len) for a connect request,
/// taken at consume time. None if idx left the table meanwhile.
fn peer_snapshot(idx: u8) -> Option<([u8; 6], u8, [u8; 32], u8)> {
    let idx = idx as usize;
    if idx >= PEER_COUNT.load(Ordering::Relaxed) as usize {
        return None;
    }
    // SAFETY: synchronous copy (see module docs).
    let entry = unsafe { &peers_mut()[idx] };
    Some((entry.mac, entry.addr_type, entry.name, entry.name_len))
}

async fn try_connect(
    stack: &'static BleStack,
    mac: [u8; 6],
    addr_type: u8,
) -> Option<Connection<'static, PsramPool>> {
    // Stored display order -> HCI wire order for BdAddr.
    let mut wire = mac;
    wire.reverse();
    let kind = if addr_type == 1 {
        AddrKind::RANDOM
    } else {
        AddrKind::PUBLIC
    };
    let filter = [Address::new(kind, BdAddr::new(wire))];
    let mut central = stack.central();
    let config = ConnectConfig {
        scan_config: ScanConfig {
            filter_accept_list: &filter,
            ..ScanConfig::default()
        },
        connect_params: RequestedConnParams {
            min_connection_interval: Duration::from_millis(30),
            max_connection_interval: Duration::from_millis(50),
            max_latency: 0,
            min_event_length: Duration::from_millis(0),
            max_event_length: Duration::from_millis(0),
            supervision_timeout: Duration::from_millis(2_000),
        },
    };
    // On timeout the dropped connect future cancels the pending
    // LE Create Connection inside the host (its OnDrop guard).
    match select(
        central.connect(&config),
        Timer::after_millis(CONNECT_TIMEOUT_MS),
    )
    .await
    {
        Either::First(Ok(conn)) => Some(conn),
        Either::First(Err(error)) => {
            crate::dlog!("[BLE] connect error: {:?}", error);
            None
        }
        Either::Second(_) => {
            crate::dlog!("[BLE] connect timeout");
            None
        }
    }
}

/// Scan until a mailbox event ends the phase. Reports keep landing
/// in the peer table via the runner's `EventHandler` meanwhile.
async fn scan_phase(stack: &'static BleStack) -> PhaseEnd {
    let mut scanner = Scanner::new(stack.central());
    let mut config = ScanConfig::default();
    config.interval = Duration::from_millis(100);
    config.window = Duration::from_millis(50);
    set_state(BLE_ST_SCAN);
    crate::dlog!("[BLE] scan start");
    let session = match scanner.scan(&config).await {
        Ok(session) => {
            crate::dlog!("[BLE] scan on");
            session
        }
        Err(error) => {
            crate::dlog!("[BLE] scan start failed: {:?}", error);
            set_state(BLE_ST_FAILED);
            Timer::after_millis(FAILED_HOLD_MS).await;
            return PhaseEnd::ScanError;
        }
    };
    loop {
        if FORGET_REQ.load(Ordering::Relaxed) {
            crate::dlog!("[BLE] scan off forget");
            drop(session);
            return PhaseEnd::ForgetRequested;
        }
        if CONN_REQ.load(Ordering::Relaxed) != CONN_REQ_NONE {
            crate::dlog!("[BLE] scan off connect");
            drop(session);
            // Let the runner process the queued scan-disable
            // (LeSetScanEnable(false)) before the central task issues
            // filter-list / LE Create Connection commands; otherwise
            // those HCI commands fail immediately.
            Timer::after_millis(100).await;
            return PhaseEnd::ConnectRequested;
        }
        if !SCAN_ON.load(Ordering::Relaxed) {
            drop(session);
            return PhaseEnd::ScanOff;
        }
        Timer::after_millis(50).await;
    }
}

/// Hold the link until the peer drops us or a mailbox asks for a
/// disconnect / forget / new connection. Disconnect requests are
/// peeked (not consumed) here except DISCONN_REQ, so the main loop
/// still observes forget/connect after the link ends.
async fn wait_connected(conn: Connection<'static, PsramPool>) {
    loop {
        if !conn.is_connected() {
            return;
        }
        let want_down = DISCONN_REQ.swap(false, Ordering::Relaxed)
            || FORGET_REQ.load(Ordering::Relaxed)
            || CONN_REQ.load(Ordering::Relaxed) != CONN_REQ_NONE;
        if want_down {
            crate::dlog!("[BLE] disconnect request");
            conn.disconnect();
            // `is_connected()` becomes false as soon as the host
            // records DisconnectRequest, so wait for the actual
            // Disconnected event; resuming scan while the controller
            // still has the link pending can wedge scan start.
            let mut got_disconnected = false;
            for _ in 0..20 {
                match select(conn.next(), Timer::after_millis(100)).await {
                    Either::First(ConnectionEvent::Disconnected { .. }) => {
                        got_disconnected = true;
                        break;
                    }
                    Either::First(_) | Either::Second(_) => {}
                }
            }
            crate::dlog!("[BLE] disconnect done={}", got_disconnected);
            return;
        }
        match select(conn.next(), Timer::after_millis(50)).await {
            Either::First(ConnectionEvent::Disconnected { .. }) => return,
            Either::First(_) | Either::Second(_) => {}
        }
    }
}

#[embassy_executor::task]
async fn ble_central(stack: &'static BleStack) {
    psram_future(central_loop(stack)).await;
}

async fn central_loop(stack: &'static BleStack) {
    // (a) Load BLE.CFG; transient SD errors retry every ~2 s,
    // NotFound / unparseable stops (saved_present stays false).
    let saved = loop {
        match load_saved().await {
            SavedLoad::Found(peer) => break Some(peer),
            SavedLoad::NotFound => break None,
            SavedLoad::Retryable => Timer::after_millis(2_000).await,
        }
    };

    let mut conn: Option<Connection<'static, PsramPool>> = None;

    // (b) Auto-connect the saved peer when flagged.
    if let Some(peer) = &saved {
        publish_saved(peer);
        log_mac("saved peer", &peer.mac);
        if peer.auto_connect {
            set_state(BLE_ST_CONNECTING);
            ACTIVE_PEER.store(BLE_ACTIVE_SAVED, Ordering::Relaxed);
            match try_connect(stack, peer.mac, peer.addr_type).await {
                Some(c) => {
                    crate::dlog!("[BLE] auto-connected to saved peer");
                    conn = Some(c);
                    set_state(BLE_ST_CONNECTED);
                }
                None => {
                    crate::dlog!("[BLE] auto-connect failed; proceeding to scan");
                    set_state(BLE_ST_FAILED);
                    Timer::after_millis(FAILED_HOLD_MS).await;
                    ACTIVE_PEER.store(BLE_ACTIVE_NONE, Ordering::Relaxed);
                }
            }
        }
    }

    loop {
        // (e) Forget wins in every state (checked between phases;
        // the waits below re-check on their own ticks).
        if FORGET_REQ.swap(false, Ordering::Relaxed) {
            if let Some(c) = conn.take() {
                c.disconnect();
            }
            ACTIVE_PEER.store(BLE_ACTIVE_NONE, Ordering::Relaxed);
            forget_saved().await;
            clear_saved();
            set_state(if SCAN_ON.load(Ordering::Relaxed) {
                BLE_ST_SCAN
            } else {
                BLE_ST_OFF
            });
            crate::dlog!("[BLE] forget handled");
            continue;
        }

        // (e) Connected: hold until the link ends or a mailbox
        // asks for down / forget / a new connection.
        if conn.is_some() {
            let c = conn.take().expect("checked above");
            wait_connected(c).await;
            ACTIVE_PEER.store(BLE_ACTIVE_NONE, Ordering::Relaxed);
            if SCAN_ON.load(Ordering::Relaxed) {
                set_state(BLE_ST_SCAN);
            } else {
                set_state(BLE_ST_OFF);
            }
            continue;
        }

        // (d) Consume a connect request (not connected/connecting).
        let req = CONN_REQ.swap(CONN_REQ_NONE, Ordering::Relaxed);
        if req != CONN_REQ_NONE {
            match peer_snapshot(req) {
                Some((mac, addr_type, name, name_len)) => {
                    set_state(BLE_ST_CONNECTING);
                    ACTIVE_PEER.store(req, Ordering::Relaxed);
                    log_mac("connecting", &mac);
                    match try_connect(stack, mac, addr_type).await {
                        Some(c) => {
                            conn = Some(c);
                            set_state(BLE_ST_CONNECTED);
                            let peer = SavedPeer {
                                mac,
                                addr_type,
                                name_len,
                                name,
                                auto_connect: true,
                            };
                            publish_saved(&peer);
                            save_saved(&peer).await;
                        }
                        None => {
                            crate::dlog!("[BLE] connect failed");
                            set_state(BLE_ST_FAILED);
                            Timer::after_millis(FAILED_HOLD_MS).await;
                            ACTIVE_PEER.store(BLE_ACTIVE_NONE, Ordering::Relaxed);
                        }
                    }
                }
                None => crate::dlog!("[BLE] connect request for stale peer {}; ignored", req),
            }
            continue;
        }

        // Stale disconnect asks while idle are consumed here so
        // they cannot kill a later link.
        let _ = DISCONN_REQ.swap(false, Ordering::Relaxed);

        // (c)/(f) Scan while asked, else OFF.
        if SCAN_ON.load(Ordering::Relaxed) {
            match scan_phase(stack).await {
                PhaseEnd::ConnectRequested
                | PhaseEnd::ForgetRequested
                | PhaseEnd::ScanOff
                | PhaseEnd::ScanError => {}
            }
            continue;
        }
        set_state(BLE_ST_OFF);
        Timer::after_millis(100).await;
    }
}
