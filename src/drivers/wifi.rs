//! WiFi debug/provisioning driver: SoftAP + STA coexistence with
//! an HTTP configuration portal (adapted from esp_slint's
//! `bsp/src/features/wifi_portal.rs`, which is the same flow as
//! xiaozhi-esp32's WiFi provisioning: join the device hotspot,
//! open the portal page, pick a network from the scan list, enter
//! the password, the device joins that network as a station).
//!
//! Lifecycle: nothing radio-related runs until [`start`] is called
//! (first entry to the WiFi debug page): the radio needs
//! ~50-60 KiB of internal heap, so it is allocated lazily, not at
//! boot. `start` brings the AP up immediately (`MIRUI-WIFI`, open,
//! 192.168.4.1) with the station interface enabled alongside.
//! Tasks spawned here:
//! - `wifi_controller`: owns `WifiController`; polls the mailboxes
//!   below (AP on/off, credentials, scan requests), applies mode
//!   changes, scans, connects/retries the station.
//! - `net_task` x2: embassy-net runners for the AP (static IP) and
//!   STA (DHCP) stacks.
//! - `run_dhcp`: edge-dhcp server on the AP stack (hands out
//!   192.168.4.x to portal clients).
//! - `http_server`: portal on the AP stack, port 80.
//! - Saved station credentials persist in SD root file
//!   `WIFI.CFG`: loaded at controller start (auto-connect after
//!   reboot), overwritten by each new `/config` save, erased by
//!   `POST /config/forget` (portal 清除已保存 WiFi button).
//!
//! Mailbox/shared-state discipline: all tasks run on the CPU0
//! embassy executor and every shared-buffer access below is a
//! short synchronous copy between await points, so plain statics
//! are safe without locks (same reasoning as `audio_out`).
//! `CONN_STATE`/`SCAN_STATE` are atomics for the UI/main loop.

use alloc::string::String;
use core::{fmt::Write as _, net::Ipv4Addr};
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_executor::Spawner;
use embassy_futures::select::{select, Either};
use embassy_net::{
    tcp::TcpSocket,
    udp::{PacketMetadata, UdpMetadata, UdpSocket},
    IpAddress, IpEndpoint, IpListenEndpoint, Ipv4Cidr, Runner, Stack, StackResources,
    StaticConfigV4,
};
use embassy_time::{Duration, Timer};
use embedded_io_async::Write;
use esp_hal::peripherals::WIFI;
use esp_hal::rng::Rng;
use esp_radio::wifi::{
    ap::AccessPointConfig, scan::ScanConfig, sta::StationConfig, AuthenticationMethodConfig,
    Config, ConnectionError, ControllerConfig, DisconnectReason, Interface, Password,
    PowerSaveMode, Ssid, WifiController,
};

pub const AP_SSID_STR: &str = "MIRUI-WIFI";
pub const AP_IP_STR: &str = "192.168.4.1";
pub const AP_ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 168, 4, 1);

/// Connection-state codes published to the model/UI.
pub const WIFI_ST_OFF: u32 = 0;
pub const WIFI_ST_AP_ON: u32 = 1;
pub const WIFI_ST_CONNECTING: u32 = 2;
pub const WIFI_ST_CONNECTED: u32 = 3;
pub const WIFI_ST_FAILED: u32 = 4;

/// Scan-state codes served to the portal page JSON.
pub const SCAN_IDLE: u32 = 0;
pub const SCAN_RUNNING: u32 = 1;
pub const SCAN_DONE: u32 = 2;
pub const SCAN_FAILED: u32 = 3;

const MAX_SCAN: usize = 16;
const AP_CMD_NONE: u32 = 0;
const AP_CMD_ON: u32 = 1;
const AP_CMD_OFF: u32 = 2;

#[derive(Clone, Copy)]
struct Credentials {
    ssid: [u8; 32],
    ssid_len: u8,
    password: [u8; 64],
    password_len: u8,
}

#[derive(Clone, Copy)]
struct ScanEntry {
    ssid: [u8; 33],
    ssid_len: u8,
    rssi: i8,
    secured: bool,
}

// --- Mailboxes and shared state (see module docs) ---
static AP_CMD: AtomicU32 = AtomicU32::new(AP_CMD_NONE);
static CRED_PENDING: AtomicU32 = AtomicU32::new(0);
static FORGET_PENDING: AtomicU32 = AtomicU32::new(0);
static SCAN_REQ: AtomicU32 = AtomicU32::new(0);
static CONN_STATE: AtomicU32 = AtomicU32::new(WIFI_ST_OFF);
static SCAN_STATE: AtomicU32 = AtomicU32::new(SCAN_IDLE);
static SCAN_COUNT: AtomicU32 = AtomicU32::new(0);
static ACCESS_TOKEN: AtomicU32 = AtomicU32::new(0);
static NET_IP: AtomicU32 = AtomicU32::new(0);
static DISCONNECT_REASON: AtomicU32 = AtomicU32::new(0);
static TOKEN_FAIL_COUNT: AtomicU32 = AtomicU32::new(0);
static TOKEN_LOCK_UNTIL_MS: AtomicU32 = AtomicU32::new(0);

/// Last station disconnect reason code (`DisconnectReason as u32`),
/// 0 = none recorded yet.
pub fn disconnect_reason_code() -> u32 {
    DISCONNECT_REASON.load(Ordering::Relaxed)
}

static mut MAILBOX_CRED: Credentials = Credentials {
    ssid: [0; 32],
    ssid_len: 0,
    password: [0; 64],
    password_len: 0,
};
static mut STA_SSID: [u8; 32] = [0; 32];
static mut STA_SSID_LEN: u8 = 0;
/// Scan results, PSRAM-backed (see `scan_entries_mut`).
static mut SCAN_ENTRIES_PTR: *mut ScanEntry = core::ptr::null_mut();

/// Lazily PSRAM-allocated scan results (CPU0-only single accessor,
/// like `sd_browser::entries_mut`): the first call allocates
/// zero-filled PSRAM via `alloc_psram_slice`, matching the former
/// `[ScanEntry; MAX_SCAN]` static (every field is zero bytes).
fn scan_entries_mut() -> &'static mut [ScanEntry; MAX_SCAN] {
    // SAFETY: CPU0-only; the pointer is set once and never freed.
    unsafe {
        let slot = core::ptr::addr_of_mut!(SCAN_ENTRIES_PTR);
        if (*slot).is_null() {
            *slot = crate::esp::board::alloc_psram_slice::<ScanEntry>(MAX_SCAN).as_mut_ptr();
        }
        &mut *(*slot).cast::<[ScanEntry; MAX_SCAN]>()
    }
}

/// Queue an AP on/off change for the controller task.
pub fn set_ap(on: bool) {
    AP_CMD.store(if on { AP_CMD_ON } else { AP_CMD_OFF }, Ordering::Relaxed);
}

/// Current connection state (`WIFI_ST_*`).
pub fn state() -> u32 {
    CONN_STATE.load(Ordering::Relaxed)
}

/// File-manager access token (6 digits, generated at start,
/// shown on the device WiFi page; 0 = WiFi not started).
pub fn access_token() -> u32 {
    ACCESS_TOKEN.load(Ordering::Relaxed)
}

/// Station IPv4 packed as (a<<24)|(b<<16)|(c<<8)|d, 0 = no lease.
pub fn sta_ipv4_packed() -> u32 {
    NET_IP.load(Ordering::Relaxed)
}

/// AP IPv4 packed (192.168.4.1).
pub fn ap_ipv4_packed() -> u32 {
    (192 << 24) | (168 << 16) | (4 << 8) | 1
}

/// Address to show on the device page: the STA lease once the
/// station is connected, 0 while it has none.
pub fn primary_ipv4_packed() -> u32 {
    // The broadcast address shown on the device page is the LAN
    // address the router assigned once the station connects; no
    // lease (not connected yet) means nothing to show — the AP
    // address is already printed as static page text.
    NET_IP.load(Ordering::Relaxed)
}

/// Ask the controller task to run a WiFi scan (results land in
/// the scan snapshot the portal JSON serves).
pub fn request_scan() {
    // Publish RUNNING synchronously: portal JS polls right after
    // requesting and stops on IDLE/DONE, so the state must not lag
    // the controller's 200 ms mailbox tick.
    SCAN_COUNT.store(0, Ordering::Relaxed);
    SCAN_STATE.store(SCAN_RUNNING, Ordering::Relaxed);
    SCAN_REQ.store(1, Ordering::Relaxed);
}

/// Copy the station SSID being connected/connected to (0 if none).
pub fn copy_sta_ssid(out: &mut [u8; 32]) -> usize {
    // SAFETY: synchronous copy; writers are sync copies too (see
    // module docs).
    let len = unsafe { STA_SSID_LEN as usize }.min(32);
    out[..len].copy_from_slice(&unsafe { STA_SSID }[..len]);
    len
}

fn set_state(state: u32) {
    CONN_STATE.store(state, Ordering::Relaxed);
}

fn set_connected_ssid(ssid: &str) {
    let bytes = ssid.as_bytes();
    let len = bytes.len().min(SSID_COPY_MAX);
    unsafe {
        STA_SSID[..len].copy_from_slice(&bytes[..len]);
        STA_SSID_LEN = len as u8;
    }
}

const SSID_COPY_MAX: usize = 32;

/// One-shot PSRAM buffer for the long-lived portal tasks (never
/// freed; the tasks run until reboot). Keeps socket buffers out
/// of DRAM/task futures so the main stack keeps its headroom
/// (the audio frame queue uses the same pattern).
fn alloc_psram_slice(len: usize) -> &'static mut [u8] {
    let layout = alloc::alloc::Layout::array::<u8>(len).expect("layout");
    let ptr = unsafe {
        esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout)
    } as *mut u8;
    assert!(!ptr.is_null(), "psram slice alloc failed");
    unsafe { core::slice::from_raw_parts_mut(ptr, len) }
}

fn ssid_of(bytes: &[u8]) -> Ssid {
    let text = core::str::from_utf8(bytes).unwrap_or("");
    Ssid::try_from(text).unwrap_or_default()
}

fn ap_config() -> AccessPointConfig {
    AccessPointConfig::default()
        .with_ssid(ssid_of(AP_SSID_STR.as_bytes()))
        .with_authentication(AuthenticationMethodConfig::Open)
        .with_channel(1)
}

fn station_config(cred: Credentials) -> StationConfig {
    let ssid = ssid_of(&cred.ssid[..cred.ssid_len as usize]);
    let auth = if cred.password_len == 0 {
        AuthenticationMethodConfig::Open
    } else {
        let text = core::str::from_utf8(&cred.password[..cred.password_len as usize])
            .unwrap_or("");
        AuthenticationMethodConfig::Wpa2Personal(
            Password::try_from(text).unwrap_or_default(),
        )
    };
    StationConfig::default()
        .with_ssid(ssid)
        .with_authentication(auth)
}

fn wifi_config(ap_enabled: bool, cred: Option<Credentials>) -> Config {
    let station = cred.map(station_config).unwrap_or_default();
    if ap_enabled {
        Config::AccessPointStation(station, ap_config())
    } else {
        Config::Station(station)
    }
}

fn apply_config(
    controller: &mut WifiController<'static>,
    ap_enabled: bool,
    cred: Option<Credentials>,
) -> bool {
    match controller.set_config(&wifi_config(ap_enabled, cred)) {
        Ok(()) => {
            crate::dlog!("[WIFI] mode applied, ap={}", ap_enabled);
            true
        }
        Err(error) => {
            crate::dlog!("[WIFI] mode change failed: {:?}", error);
            set_state(WIFI_ST_FAILED);
            false
        }
    }
}

/// One-shot PSRAM-backed `StackResources<5>` for one embassy-net
/// stack (never freed; the net tasks run until reboot). Each call
/// allocates independently (one for AP, one for STA). Five sockets
/// cover DHCP client + HTTP TCP + NTP UDP + DNS queries.
fn stack_resources_psram() -> &'static mut StackResources<5> {
    let ptr = crate::esp::board::alloc_psram_slice::<core::mem::MaybeUninit<StackResources<5>>>(1)
        .as_mut_ptr()
        .cast::<StackResources<5>>();
    // SAFETY: `ptr` is a freshly allocated, properly aligned
    // one-element PSRAM allocation that is never freed or aliased
    // (single CPU0 caller in `start`); it is initialized before
    // the `&mut` reference to it is formed.
    unsafe {
        ptr.write(StackResources::<5>::new());
        &mut *ptr
    }
}

/// Bring the radio up (once): AP immediately on with the station
/// interface alongside, both network stacks, DHCP + HTTP portal.
/// On init failure the state publishes `WIFI_ST_FAILED` and no
/// tasks are spawned (the caller may retry `start` later — the
/// interface singletons are only taken on the success path... in
/// practice a failed `WifiController::new` leaves them taken, so
/// a retry is a no-op in `Interface::station()`'s expect; treat
/// failure as terminal until reboot).
pub fn start(spawner: Spawner, wifi: WIFI<'static>) {
    crate::dlog!("[WIFI] starting: AP {} @ {}", AP_SSID_STR, AP_IP_STR);
    let ap_interface = Interface::access_point();
    let sta_interface = Interface::station();
    let initial = Config::AccessPointStation(StationConfig::default(), ap_config());
    let mut controller = match WifiController::new(
        wifi,
        // Stage 3a (P3): static RX buffers are an internal-only hard
        // reservation (~1.6 KiB each, held until deinit). 4 static +
        // rx_ba_win 4 keeps static >= ba_win (esp-radio's AMPDU RX
        // recommendation) and ba_win < dynamic_rx (16) / 2*static (8),
        // saving ~3.2 KiB steady heap for a smaller Block-Ack window
        // (lower peak RX throughput / AP-compat margin).
        // Stage 2 (P1): cap dynamic/queue peaks at 16 (defaults 32) to
        // shrink the transfer-time heap peak; burst size 16 in .cargo
        // config keeps the advertised RX window within the queue.
        ControllerConfig::default()
            .with_static_rx_buf_num(4)
            .with_rx_ba_win(4)
            .with_dynamic_rx_buf_num(16)
            .with_dynamic_tx_buf_num(16)
            .with_rx_queue_size(16)
            .with_tx_queue_size(16)
            .with_initial_config(initial),
    ) {
        Ok(c) => c,
        Err(error) => {
            crate::dlog!("[WIFI] controller init failed: {:?}", error);
            set_state(WIFI_ST_FAILED);
            return;
        }
    };
    if let Err(error) = controller.set_power_saving(PowerSaveMode::None) {
        crate::dlog!("[WIFI] power saving config failed: {:?}", error);
    }

    let rng = Rng::new();
    let seed = ((rng.random() as u64) << 32) | (rng.random() as u64);
    ACCESS_TOKEN.store(100_000 + (seed % 900_000) as u32, Ordering::Relaxed);
    // Serial-only on purpose: the dlog ring is served over HTTP
    // (`/api/debug/log`), so the file-manager token must never enter it.
    esp_println::println!("[WIFI] file-manager token {}", ACCESS_TOKEN.load(Ordering::Relaxed));
    let ap_net = embassy_net::Config::ipv4_static(StaticConfigV4 {
        address: Ipv4Cidr::new(AP_ADDRESS, 24),
        gateway: None,
        dns_servers: Default::default(),
    });
    let sta_net = embassy_net::Config::dhcpv4(Default::default());
    // StackResources<5>: DHCP client + HTTP TCP listen/connection(s)
    // + NTP UDP (STA only) + DNS, with margin. Socket state is CPU0-only
    // and non-DMA, so it lives in PSRAM (`stack_resources_psram`)
    // instead of internal BSS.
    let (ap_stack, ap_runner) = embassy_net::new(
        ap_interface,
        ap_net,
        stack_resources_psram(),
        seed,
    );
    let (sta_stack, sta_runner) = embassy_net::new(
        sta_interface,
        sta_net,
        stack_resources_psram(),
        seed,
    );
    set_state(WIFI_ST_AP_ON);
    macro_rules! spawn {
        ($t:expr) => {
            match $t {
                Ok(token) => {
                    let _ = spawner.spawn(token);
                }
                Err(_) => crate::dlog!("[WIFI] spawn failed"),
            }
        };
    }
    spawn!(wifi_controller(controller, sta_stack));
    spawn!(net_task(ap_runner));
    spawn!(net_task(sta_runner));
    spawn!(run_dhcp(ap_stack));
    spawn!(http_server(ap_stack, sta_stack));
    spawn!(crate::logic::time_sync::run(sta_stack));
    crate::dlog!("[WIFI] controller + network tasks spawned");
}

/// Translate a station disconnect reason into an actionable hint.
fn describe_disconnect_reason(reason: DisconnectReason) -> &'static str {
    match reason {
        DisconnectReason::FourWayHandshakeTimeout
        | DisconnectReason::HandshakeTimeout
        | DisconnectReason::MicFailure => "password mismatch (handshake failed)",
        DisconnectReason::AuthenticationFailed
        | DisconnectReason::_802_1xAuthenticationFailed => "authentication rejected",
        DisconnectReason::NoAccessPointFoundWithCompatibleSecurity
        | DisconnectReason::NoAccessPointFoundInAuthmodeThreshold => {
            "AP security incompatible"
        }
        DisconnectReason::NoAccessPointFound => "AP not found (check SSID, 2.4 GHz only)",
        DisconnectReason::NoAccessPointFoundInRssiThreshold => "AP signal too weak",
        DisconnectReason::BeaconTimeout | DisconnectReason::AssociationFailed => {
            "association failed (weak signal or AP refused)"
        }
        DisconnectReason::AssociationLeave | DisconnectReason::AuthenticationLeave => {
            "kicked by AP (MAC filter or client limit?)"
        }
        _ => "other disconnect reason",
    }
}

fn note_connected_ssid(controller: &WifiController<'static>) {
    if let Ok(info) = controller.ap_info() {
        set_connected_ssid(info.ssid.as_str());
    }
}

// --- Saved station credentials (SD root file WIFI.CFG) ---
// Loaded by the controller at start (auto-connect after reboot),
// overwritten by every new /config save, erased by
// POST /config/forget. Format: magic(8) + ssid_len(1) + ssid +
// pwd_len(1) + password. All SD access goes through the sd_ops
// queue (main loop owns the card); sequences hold the ops lock.
const CRED_PATH: &[u8] = b"WIFI.CFG";
const CRED_MAGIC: &[u8; 8] = b"MIRUIW1\0";

enum SavedCreds {
    Found(Credentials),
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

fn creds_to_bytes(cred: &Credentials, out: &mut [u8; 106]) -> usize {
    let sl = cred.ssid_len as usize;
    let pl = cred.password_len as usize;
    out[..8].copy_from_slice(CRED_MAGIC);
    out[8] = cred.ssid_len;
    out[9..9 + sl].copy_from_slice(&cred.ssid[..sl]);
    let po = 9 + sl;
    out[po] = cred.password_len;
    out[po + 1..po + 1 + pl].copy_from_slice(&cred.password[..pl]);
    po + 1 + pl
}

fn creds_from_bytes(b: &[u8]) -> Option<Credentials> {
    if b.len() < 10 || &b[..8] != CRED_MAGIC {
        return None;
    }
    let sl = b[8] as usize;
    if sl == 0 || sl > 32 || 9 + sl >= b.len() {
        return None;
    }
    let pl = b[9 + sl] as usize;
    if pl > 64 || 10 + sl + pl > b.len() {
        return None;
    }
    let mut c = Credentials {
        ssid: [0; 32],
        ssid_len: sl as u8,
        password: [0; 64],
        password_len: pl as u8,
    };
    c.ssid[..sl].copy_from_slice(&b[9..9 + sl]);
    c.password[..pl].copy_from_slice(&b[10 + sl..10 + sl + pl]);
    Some(c)
}

async fn save_credentials(cred: &Credentials) {
    use crate::logic::sd_ops as ops;
    let mut buf = [0u8; 106];
    let n = creds_to_bytes(cred, &mut buf);
    ops::acquire_seq().await;
    let (c1, _) = ops_exec_retry(ops::OP_WRITE_BEGIN, CRED_PATH, &[], 0).await;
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
    crate::dlog!(
        "[WIFI] credentials saved to SD WIFI.CFG (begin={} chunk={} finish={})",
        codes.0, codes.1, codes.2
    );
}

async fn load_saved_credentials() -> SavedCreds {
    use crate::logic::sd_ops as ops;
    ops::acquire_seq().await;
    let (code, len) = ops_exec_retry(ops::OP_READ, CRED_PATH, &[], 256).await;
    let parsed = if code == 0 {
        creds_from_bytes(ops::response_bytes(len))
    } else {
        None
    };
    ops::release_result();
    ops::release_seq();
    match (code, parsed) {
        (0, Some(cred)) => SavedCreds::Found(cred),
        (0, None) => SavedCreds::NotFound,
        (4, _) => SavedCreds::NotFound,
        _ => SavedCreds::Retryable,
    }
}

async fn forget_saved_credentials() {
    use crate::logic::sd_ops as ops;
    ops::acquire_seq().await;
    let (code, _) = ops_exec_retry(ops::OP_DELETE, CRED_PATH, &[], 0).await;
    ops::release_result();
    ops::release_seq();
    crate::dlog!("[WIFI] saved credentials forgotten (delete code={})", code);
}

#[embassy_executor::task]
async fn wifi_controller(mut controller: WifiController<'static>, sta_stack: Stack<'static>) {
    // `start` applied AP+STA already; mirror that here.
    let mut ap_enabled = true;
    let mut last_cred: Option<Credentials> = None;
    let mut connected = false;
    let mut failed = false;
    let mut need_connect = false;
    let mut retry_ticks: u32 = 0;
    let mut saved_load_pending = true;
    let mut saved_load_ticks: u32 = 25;
    set_state(WIFI_ST_AP_ON);
    crate::dlog!("[WIFI] controller task started (AP on)");

    loop {
        // Publish the STA lease (device page shows it as the
        // file-manager address alongside the AP address).
        match sta_stack.config_v4() {
            Some(cfg) => {
                let o = cfg.address.address().octets();
                NET_IP.store(
                    ((o[0] as u32) << 24) | ((o[1] as u32) << 16) | ((o[2] as u32) << 8) | o[3] as u32,
                    Ordering::Relaxed,
                );
            }
            None => NET_IP.store(0, Ordering::Relaxed),
        }
        match AP_CMD.swap(AP_CMD_NONE, Ordering::Relaxed) {
            AP_CMD_ON if !ap_enabled => {
                ap_enabled = true;
                apply_config(&mut controller, true, last_cred);
                if last_cred.is_some() {
                    // The mode switch drops the association; rejoin
                    // at once instead of waiting out the retry backoff.
                    connected = false;
                    failed = false;
                    need_connect = true;
                    retry_ticks = 0;
                }
            }
            AP_CMD_OFF if ap_enabled => {
                ap_enabled = false;
                apply_config(&mut controller, false, last_cred);
                if last_cred.is_some() {
                    connected = false;
                    failed = false;
                    need_connect = true;
                    retry_ticks = 0;
                }
            }
            _ => {}
        }

        if FORGET_PENDING.swap(0, Ordering::Relaxed) != 0 {
            crate::dlog!("[WIFI] forget requested: clearing saved credentials");
            forget_saved_credentials().await;
            last_cred = None;
            connected = false;
            failed = false;
            need_connect = false;
            retry_ticks = 0;
            saved_load_pending = false;
            set_connected_ssid("");
            apply_config(&mut controller, ap_enabled, None);
        }

        if CRED_PENDING.swap(0, Ordering::Relaxed) != 0 {
            // SAFETY: http task wrote the mailbox synchronously
            // before raising the flag (module docs).
            let cred = unsafe { MAILBOX_CRED };
            crate::dlog!(
                "[WIFI] credentials received, ssid_len={}, password_len={}",
                cred.ssid_len, cred.password_len
            );
            last_cred = Some(cred);
            failed = false;
            connected = false;
            need_connect = true;
            retry_ticks = 0;
            let ssid = ssid_of(&cred.ssid[..cred.ssid_len as usize]);
            set_connected_ssid(ssid.as_str());
            apply_config(&mut controller, ap_enabled, last_cred);
            saved_load_pending = false;
            save_credentials(&cred).await;
        }

        if saved_load_pending && last_cred.is_none() {
            saved_load_ticks = saved_load_ticks.saturating_sub(1);
            if saved_load_ticks == 0 {
                saved_load_ticks = 25;
                match load_saved_credentials().await {
                    SavedCreds::Found(cred) => {
                        crate::dlog!("[WIFI] saved credentials loaded (ssid_len={})", cred.ssid_len);
                        last_cred = Some(cred);
                        failed = false;
                        connected = false;
                        need_connect = true;
                        retry_ticks = 0;
                        saved_load_pending = false;
                        let ssid = ssid_of(&cred.ssid[..cred.ssid_len as usize]);
                        set_connected_ssid(ssid.as_str());
                        apply_config(&mut controller, ap_enabled, last_cred);
                    }
                    SavedCreds::NotFound => saved_load_pending = false,
                    SavedCreds::Retryable => {}
                }
            }
        }

        if SCAN_REQ.swap(0, Ordering::Relaxed) != 0 {
            SCAN_STATE.store(SCAN_RUNNING, Ordering::Relaxed);
            match select(
                controller.scan_async(&ScanConfig::default().with_max(MAX_SCAN)),
                Timer::after(Duration::from_secs(10)),
            )
            .await
            {
                Either::First(Ok(results)) => {
                    crate::dlog!("[WIFI] scan finished: {} result(s)", results.len());
                    let mut count = 0usize;
                    for ap in &results {
                        if count >= MAX_SCAN {
                            break;
                        }
                        let bytes = ap.ssid.as_str().as_bytes();
                        let len = bytes.len().min(32);
                        let entry = &mut scan_entries_mut()[count];
                        entry.ssid = [0; 33];
                        entry.ssid[..len].copy_from_slice(&bytes[..len]);
                        entry.ssid_len = len as u8;
                        entry.rssi = ap.signal_strength;
                        entry.secured = !matches!(
                            ap.auth_method,
                            Some(esp_radio::wifi::AuthenticationMethod::None)
                        );
                        count += 1;
                        crate::dlog!(
                            "[WIFI] scan[{}] {:?} {}dBm secured={}",
                            count - 1,
                            ap.ssid.as_str(),
                            ap.signal_strength,
                            entry.secured
                        );
                    }
                    SCAN_COUNT.store(count as u32, Ordering::Relaxed);
                    SCAN_STATE.store(SCAN_DONE, Ordering::Relaxed);
                }
                Either::First(Err(error)) => {
                    crate::dlog!("[WIFI] scan failed: {:?}", error);
                    SCAN_COUNT.store(0, Ordering::Relaxed);
                    SCAN_STATE.store(SCAN_FAILED, Ordering::Relaxed);
                }
                Either::Second(_) => {
                    crate::dlog!("[WIFI] scan timed out");
                    SCAN_COUNT.store(0, Ordering::Relaxed);
                    SCAN_STATE.store(SCAN_FAILED, Ordering::Relaxed);
                }
            }
            retry_ticks = 0;
        }

        if need_connect {
            need_connect = false;
            if last_cred.is_some() {
                set_state(WIFI_ST_CONNECTING);
                crate::dlog!("[WIFI] connecting...");
                match controller.connect_async().await {
                    Ok(info) => {
                        crate::dlog!("[WIFI] connected to {}", info.ssid.as_str());
                        set_connected_ssid(info.ssid.as_str());
                        connected = true;
                        failed = false;
                    }
                    Err(ConnectionError::Failed(info)) => {
                        DISCONNECT_REASON.store(info.reason as u32, Ordering::Relaxed);
                        crate::dlog!(
                            "[WIFI] connect failed: reason={:?} rssi={} -> {}",
                            info.reason,
                            info.rssi,
                            describe_disconnect_reason(info.reason)
                        );
                        connected = false;
                        failed = true;
                    }
                    Err(ConnectionError::WifiError(error)) => {
                        crate::dlog!("[WIFI] connect failed: {:?}", error);
                        connected = false;
                        failed = true;
                    }
                    Err(_) => {
                        crate::dlog!("[WIFI] connect failed (other)");
                        connected = false;
                        failed = true;
                    }
                }
            }
            retry_ticks = 100; // ~20 s at the 200 ms loop tick
        } else if last_cred.is_some() && !connected {
            retry_ticks = retry_ticks.saturating_sub(1);
            if retry_ticks == 0 {
                need_connect = true;
            }
        }

        // Track link loss / late association outside connect_async.
        if !need_connect {
            let now_connected = controller.is_connected();
            if now_connected && !connected {
                connected = true;
                failed = false;
                note_connected_ssid(&controller);
            } else if connected && !now_connected {
                connected = false;
                failed = true;
                retry_ticks = 100;
            }
        }

        set_state(if connected {
            WIFI_ST_CONNECTED
        } else if need_connect {
            WIFI_ST_CONNECTING
        } else if failed && last_cred.is_some() {
            WIFI_ST_FAILED
        } else if ap_enabled {
            WIFI_ST_AP_ON
        } else if last_cred.is_some() {
            WIFI_ST_FAILED
        } else {
            WIFI_ST_OFF
        });
        Timer::after_millis(200).await;
    }
}

#[embassy_executor::task(pool_size = 2)]
async fn net_task(mut runner: Runner<'static, Interface>) {
    crate::dlog!("[WIFI] network runner started");
    runner.run().await;
}

#[embassy_executor::task]
async fn run_dhcp(stack: Stack<'static>) {
    use edge_dhcp::{
        server::{Server as DhcpServer, ServerOptions},
        Packet,
    };

    // Packet metadata in leaked PSRAM slices instead of task-future
    // arrays held across await points.
    let rx_metadata = crate::esp::board::alloc_psram_slice::<PacketMetadata>(8);
    rx_metadata.fill(PacketMetadata::EMPTY);
    let tx_metadata = crate::esp::board::alloc_psram_slice::<PacketMetadata>(8);
    tx_metadata.fill(PacketMetadata::EMPTY);
    let rx_buffer = alloc_psram_slice(1024);
    let tx_buffer = alloc_psram_slice(1024);
    let mut socket = UdpSocket::new(
        stack,
        rx_metadata,
        rx_buffer,
        tx_metadata,
        tx_buffer,
    );
    let dhcp_endpoint = IpEndpoint::new(IpAddress::v4(0, 0, 0, 0), 67);

    crate::dlog!("[WIFI] DHCP binding UDP port 67");
    loop {
        match socket.bind(dhcp_endpoint) {
            Ok(()) => {
                crate::dlog!("[WIFI] DHCP UDP port 67 ready");
                break;
            }
            Err(error) => {
                crate::dlog!("[WIFI] DHCP bind failed: {:?}", error);
                Timer::after_millis(100).await;
            }
        }
    }

    fn dhcp_now() -> u64 {
        embassy_time::Instant::now().as_secs()
    }

    let mut gateway_buffer = [AP_ADDRESS];
    let server_options = ServerOptions::new(AP_ADDRESS, Some(&mut gateway_buffer));
    let mut dhcp_server: DhcpServer<fn() -> u64, 16> = DhcpServer::new(dhcp_now, AP_ADDRESS);
    let request_buffer = alloc_psram_slice(1024);
    let response_buffer = alloc_psram_slice(1024);

    loop {
        let Ok((length, metadata)) = socket.recv_from(request_buffer).await else {
            continue;
        };
        crate::dlog!("[WIFI] DHCP received {} bytes from {:?}", length, metadata);
        let Ok(request) = Packet::decode(&request_buffer[..length]) else {
            continue;
        };
        let mut option_buffer = edge_dhcp::Options::buf();
        let Some(reply) = dhcp_server.handle_request(&mut option_buffer, &server_options, &request)
        else {
            continue;
        };
        let Ok(response) = reply.encode(response_buffer) else {
            continue;
        };
        let dhcp_reply_endpoint = UdpMetadata {
            endpoint: IpEndpoint::new(IpAddress::v4(255, 255, 255, 255), 68),
            local_address: Some(IpAddress::v4(192, 168, 4, 1)),
            meta: Default::default(),
        };
        if let Err(error) = socket.send_to(response, dhcp_reply_endpoint).await {
            crate::dlog!("[WIFI] DHCP response send failed: {:?}", error);
        }
    }
}

enum HttpBody {
    Static(&'static [u8]),
    Dynamic(String),
}

impl HttpBody {
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Static(body) => body,
            Self::Dynamic(body) => body.as_bytes(),
        }
    }
}

#[embassy_executor::task]
async fn http_server(ap_stack: Stack<'static>, sta_stack: Stack<'static>) {
    // One task serves both stacks (the executor task pool is
    // full with separate portal tasks): accept on either socket.
    // Sockets persist across connections; after each serve the
    // closing socket is aborted (after close()+flush) so its
    // TIME_WAIT cannot stall the next accept for seconds — the
    // pattern the pre-existing portal used. FS responses carry
    // Content-Length so the abort RST cannot strand a body the
    // client has yet to frame-read.
    let mut ap_socket = TcpSocket::new(ap_stack, alloc_psram_slice(4096), alloc_psram_slice(2048));
    let mut sta_socket = TcpSocket::new(sta_stack, alloc_psram_slice(4096), alloc_psram_slice(2048));
    ap_socket.set_timeout(Some(Duration::from_secs(30)));
    sta_socket.set_timeout(Some(Duration::from_secs(30)));
    crate::dlog!("[WIFI] HTTP portal on port 80 (AP+STA)");
    let request = alloc_psram_slice(4096);
    let endpoint = IpListenEndpoint { addr: None, port: 80 };

    loop {
        let sta_won = match select(
            ap_socket.accept(endpoint),
            sta_socket.accept(endpoint),
        )
        .await
        {
            Either::First(Ok(())) => false,
            Either::First(Err(_)) => {
                ap_socket.abort();
                continue;
            }
            Either::Second(Ok(())) => true,
            Either::Second(Err(_)) => {
                sta_socket.abort();
                continue;
            }
        };
        let socket = if sta_won { &mut sta_socket } else { &mut ap_socket };
        let mut length = 0usize;
        loop {
            if length == request.len() {
                break;
            }
            match socket.read(&mut request[length..]).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    length += read;
                    if request_complete(&request[..length]) {
                        break;
                    }
                }
            }
        }
        crate::dlog!("[WIFI] HTTP request, {} bytes", length);
        let mut release_fs = false;
        let mut is_fs = false;
        let (mut header, body): (String, HttpBody) = if request.starts_with(b"GET /api/wifi/scan ") {
            crate::dlog!("[WIFI] HTTP scan requested");
            request_scan();
            (
                String::from(
                    "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                ),
                HttpBody::Static(br#"{"ok":true}"#),
            )
        } else if request.starts_with(b"GET /api/wifi/results ") {
            (
                String::from(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                ),
                HttpBody::Dynamic(wifi_results_json()),
            )
        } else if request.starts_with(b"GET /api/status ") {
            (
                String::from(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                ),
                HttpBody::Dynamic(status_json()),
            )
        } else if request.starts_with(b"GET /api/debug/status") {
            handle_debug_status(&request[..length])
        } else if request.starts_with(b"GET /api/debug/log") {
            handle_debug_log(&request[..length])
        } else if request.starts_with(b"GET /api/debug/shot") {
            handle_debug_shot(&request[..length]).await
        } else if request.starts_with(b"GET /api/debug/mic") {
            handle_debug_mic(&request[..length])
        } else if request.starts_with(b"POST /api/debug/cmd") {
            handle_debug_cmd(&request[..length]).await
        } else if request.starts_with(b"POST /api/debug/reboot") {
            handle_debug_reboot(&request[..length])
        } else if request.starts_with(b"GET /api/fs/") || request.starts_with(b"POST /api/fs/") {
            crate::logic::sd_ops::acquire_seq().await;
            let (h, b, rel) = handle_fs_request(&request[..length]).await;
            release_fs = rel;
            is_fs = true;
            (h, b)
        } else {
            let kind = process_request(&request[..length]);
            (
                String::from(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n",
                ),
                HttpBody::Static(if kind == 1 {
                    CONFIG_SAVED_HTML
                } else if kind == 2 {
                    FORGOT_HTML
                } else if request.starts_with(b"GET /files") {
                    FILES_HTML
                } else {
                    PORTAL_HTML
                }),
            )
        };
        // FS responses carry an explicit length so clients never
        // wait on connection close (the abort after close() can
        // RST away an unlength-prefixed body still inbound).
        if is_fs && find_bytes(header.as_bytes(), b"Content-Length").is_none() {
            let blen = body.as_bytes().len();
            let mut h = String::with_capacity(header.len() + 24);
            h.push_str(&header[..header.len() - 2]);
            h.push_str(&alloc::format!("Content-Length: {}\r\n\r\n", blen));
            header = h;
        }
        let _ = socket.write_all(header.as_bytes()).await;
        let _ = socket.write_all(body.as_bytes()).await;
        let _ = socket.flush().await;
        if is_fs {
            crate::logic::sd_ops::release_seq();
        }
        if release_fs {
            crate::dlog!("[WIFI] fs response sent");
        }
        if release_fs {
            crate::logic::sd_ops::release_result();
        }
        socket.close();
        Timer::after_millis(20).await;
        socket.abort();
    }
}

fn fs_error_name(code: u32) -> &'static str {
    match code {
        0 => "ok",
        1 => "io",
        2 => "notfs",
        3 => "unsupported",
        4 => "notfound",
        5 => "exists",
        6 => "badpath",
        7 => "badname",
        8 => "isdir",
        9 => "notdir",
        10 => "nospace",
        11 => "badchain",
        12 => "nomount",
        13 => "notempty",
        240 => "busy",
        241 => "timeout",
        _ => "error",
    }
}

fn fs_err_body_name(name: &str) -> HttpBody {
    let mut s = String::from("{\"ok\":false,\"error\":\"");
    s.push_str(name);
    s.push_str("\"}");
    HttpBody::Dynamic(s)
}

fn fs_json_header(status: &str) -> String {
    let mut h = String::from("HTTP/1.1 ");
    h.push_str(status);
    h.push_str("\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n");
    h
}

fn find_bytes_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

fn token_ok(request: &[u8]) -> bool {
    // Board uptime in ms (wraps with the u32; lock comparison below
    // uses a wrapping i32 difference so the wrap stays safe).
    let now_ms = (crate::esp::board::board_uptime_ns() / 1_000_000) as u32;
    let lock_until = TOKEN_LOCK_UNTIL_MS.load(Ordering::Relaxed);
    if lock_until != 0 && (lock_until as i32).wrapping_sub(now_ms as i32) > 0 {
        return false;
    }
    // Raw x-token value: skip blanks, then take until blank/CR/LF.
    let Some(p) = find_bytes_ci(request, b"x-token:") else {
        return false;
    };
    let rest = &request[p + 8..];
    let start = rest.iter().position(|b| *b != b' ' && *b != b'\t').unwrap_or(rest.len());
    let end = rest[start..]
        .iter()
        .position(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .map_or(rest.len(), |o| start + o);
    let raw = &rest[start..end];
    if raw.is_empty() {
        return false;
    }
    // Track 1: boot 6-digit token (all-digit values only).
    let boot = ACCESS_TOKEN.load(Ordering::Relaxed);
    let mut boot_ok = false;
    if boot != 0 && raw.iter().all(|b| b.is_ascii_digit()) {
        let mut v: u32 = 0;
        for &b in raw {
            v = v.saturating_mul(10).saturating_add((b - b'0') as u32);
        }
        boot_ok = v == boot;
    }
    // Track 2: SD DEBUG.CFG token (false while disabled/absent).
    if boot_ok || crate::logic::debug_log::token_matches(raw) {
        TOKEN_FAIL_COUNT.store(0, Ordering::Relaxed);
        TOKEN_LOCK_UNTIL_MS.store(0, Ordering::Relaxed);
        return true;
    }
    let fails = TOKEN_FAIL_COUNT.load(Ordering::Relaxed).saturating_add(1);
    if fails >= 10 {
        TOKEN_LOCK_UNTIL_MS.store(now_ms.wrapping_add(60_000), Ordering::Relaxed);
        TOKEN_FAIL_COUNT.store(0, Ordering::Relaxed);
    } else {
        TOKEN_FAIL_COUNT.store(fails, Ordering::Relaxed);
    }
    false
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_into(src: &[u8], out: &mut [u8]) -> usize {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < src.len() && n < out.len() {
        match src[i] {
            b'%' if i + 2 < src.len() => match (hex_val(src[i + 1]), hex_val(src[i + 2])) {
                (Some(h), Some(l)) => {
                    out[n] = (h << 4) | l;
                    n += 1;
                    i += 3;
                }
                _ => {
                    out[n] = src[i];
                    n += 1;
                    i += 1;
                }
            },
            b'+' => {
                out[n] = b' ';
                n += 1;
                i += 1;
            }
            b => {
                out[n] = b;
                n += 1;
                i += 1;
            }
        }
    }
    n
}

fn query_value(request: &[u8], key: &[u8], out: &mut [u8]) -> Option<usize> {
    let line_end = find_bytes(request, b"\r\n").unwrap_or(request.len());
    let line = &request[..line_end];
    let mut needle = [0u8; 24];
    if key.len() + 1 > needle.len() {
        return None;
    }
    needle[..key.len()].copy_from_slice(key);
    needle[key.len()] = b'=';
    let start = find_bytes(line, &needle[..key.len() + 1])? + key.len() + 1;
    let rest = &line[start..];
    let end = rest
        .iter()
        .position(|&b| b == b'&' || b == b' ')
        .unwrap_or(rest.len());
    Some(percent_decode_into(&rest[..end], out))
}

fn query_number(request: &[u8], key: &[u8], default: u32) -> u32 {
    let mut buf = [0u8; 16];
    let Some(n) = query_value(request, key, &mut buf) else {
        return default;
    };
    let mut v: u32 = 0;
    let mut seen = false;
    for &b in &buf[..n] {
        if b.is_ascii_digit() {
            v = v.saturating_mul(10).saturating_add((b - b'0') as u32);
            seen = true;
        } else {
            break;
        }
    }
    if seen { v } else { default }
}

fn fs_releasable(code: u32) -> bool {
    code != crate::logic::sd_ops::RESP_BUSY && code != crate::logic::sd_ops::RESP_TIMEOUT
}

/// `/api/fs/*` handler (token-gated). Returns (header, body,
/// release-result-slot-after-write).
async fn handle_fs_request(request: &[u8]) -> (String, HttpBody, bool) {
    use crate::logic::sd_ops as ops;
    if !token_ok(request) {
        return (
            fs_json_header("401 Unauthorized"),
            fs_err_body_name("unauthorized"),
            false,
        );
    }
    let ok_json = || -> HttpBody { HttpBody::Static(br#"{"ok":true}"#) };
    let mut src_buf = [0u8; 16];
    let backend = match query_value(request, b"src", &mut src_buf) {
        Some(n) if src_buf[..n].eq_ignore_ascii_case(b"sd") => ops::BACKEND_SD,
        Some(n)
            if src_buf[..n].eq_ignore_ascii_case(b"flash")
                || src_buf[..n].eq_ignore_ascii_case(b"internal") =>
        {
            ops::BACKEND_INTERNAL
        }
        _ => ops::BACKEND_AUTO,
    };
    let mut path = [0u8; 160];
    let plen = query_value(request, b"path", &mut path).unwrap_or(0);
    let qpath = &path[..plen];
    if request.starts_with(b"GET /api/fs/list") {
        let (code, len) = ops::execute_on(backend, ops::OP_LIST, qpath, b"", 0, &[], 0).await;
        if code == 0 {
            return (
                fs_json_header("200 OK"),
                HttpBody::Static(ops::response_list(len)),
                true,
            );
        }
        return (
            fs_json_header("200 OK"),
            fs_err_body_name(fs_error_name(code)),
            fs_releasable(code),
        );
    }
    if request.starts_with(b"GET /api/fs/read") {
        let off = query_number(request, b"off", 0);
        let want = query_number(request, b"len", 8192).min(8192);
        let (code, len) = ops::execute_on(backend, ops::OP_READ, qpath, b"", off, &[], want).await;
        if code == 0 {
            let mut h = String::from(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: ",
            );
            let _ = core::fmt::Write::write_fmt(&mut h, format_args!("{}\r\nConnection: close\r\n\r\n", len));
            return (h, HttpBody::Static(ops::response_bytes(len)), true);
        }
        return (
            fs_json_header("200 OK"),
            fs_err_body_name(fs_error_name(code)),
            fs_releasable(code),
        );
    }
    if request.starts_with(b"POST /api/fs/") {
        let header_end = match find_bytes(request, b"\r\n\r\n") {
            Some(v) => v,
            None => {
                return (
                    fs_json_header("400 Bad Request"),
                    fs_err_body_name("badpath"),
                    false,
                );
            }
        };
        let body = &request[header_end + 4..];
        let mut fpath = [0u8; 160];
        let (code, _len) = if request.starts_with(b"POST /api/fs/write/begin") {
            let n = form_value(body, b"path", &mut fpath).unwrap_or(0);
            ops::execute_on(backend, ops::OP_WRITE_BEGIN, &fpath[..n], b"", 0, &[], 0).await
        } else if request.starts_with(b"POST /api/fs/write/chunk") {
            ops::execute_on(backend, ops::OP_WRITE_CHUNK, b"", b"", 0, body, 0).await
        } else if request.starts_with(b"POST /api/fs/write/finish") {
            ops::execute_on(backend, ops::OP_WRITE_FINISH, b"", b"", 0, &[], 0).await
        } else if request.starts_with(b"POST /api/fs/write/abort") {
            ops::execute_on(backend, ops::OP_ABORT, b"", b"", 0, &[], 0).await
        } else if request.starts_with(b"POST /api/fs/delete") {
            let n = form_value(body, b"path", &mut fpath).unwrap_or(0);
            ops::execute_on(backend, ops::OP_DELETE, &fpath[..n], b"", 0, &[], 0).await
        } else if request.starts_with(b"POST /api/fs/rename") {
            let mut to = [0u8; 64];
            let from_n = form_value(body, b"from", &mut fpath).unwrap_or(0);
            let to_n = form_value(body, b"to", &mut to).unwrap_or(0);
            let from = fpath[..from_n].to_vec();
            let to = to[..to_n].to_vec();
            ops::execute_on(backend, ops::OP_RENAME, &from, &to, 0, &[], 0).await
        } else if request.starts_with(b"POST /api/fs/mkdir") {
            let n = form_value(body, b"path", &mut fpath).unwrap_or(0);
            ops::execute_on(backend, ops::OP_MKDIR, &fpath[..n], b"", 0, &[], 0).await
        } else {
            return (
                fs_json_header("404 Not Found"),
                fs_err_body_name("notfound"),
                false,
            );
        };
        if code == 0 {
            return (fs_json_header("200 OK"), ok_json(), true);
        }
        return (
            fs_json_header("200 OK"),
            fs_err_body_name(fs_error_name(code)),
            fs_releasable(code),
        );
    }
    (
        fs_json_header("404 Not Found"),
        fs_err_body_name("notfound"),
        false,
    )
}

fn request_complete(request: &[u8]) -> bool {
    let Some(header_end) = find_bytes(request, b"\r\n\r\n") else {
        return false;
    };
    let content_length = header_value_number(&request[..header_end], b"Content-Length:");
    request.len() >= header_end + 4 + content_length
}

/// POST /config handler: parse the form, stash credentials in the
/// mailbox synchronously, then raise `CRED_PENDING` (the controller
/// persists them to SD and connects). POST /config/forget raises
/// `FORGET_PENDING` instead. Returns 1 = saved, 2 = forgotten,
/// 0 = not a config request.
fn process_request(request: &[u8]) -> u8 {
    let Some(header_end) = find_bytes(request, b"\r\n\r\n") else {
        return 0;
    };
    if request.starts_with(b"POST /config/forget ") {
        FORGET_PENDING.store(1, Ordering::Relaxed);
        crate::dlog!("[WIFI] HTTP forget requested");
        return 2;
    }
    if !request.starts_with(b"POST /config ") {
        return 0;
    }
    let body = &request[header_end + 4..];
    let mut cred = Credentials {
        ssid: [0; 32],
        ssid_len: 0,
        password: [0; 64],
        password_len: 0,
    };
    let Some(ssid_len) = form_value(body, b"wifi_ssid", &mut cred.ssid) else {
        return 0;
    };
    cred.ssid_len = ssid_len as u8;
    if ssid_len == 0 {
        return 0;
    }
    let Some(pwd_len) = form_value(body, b"wifi_password", &mut cred.password) else {
        return 0;
    };
    cred.password_len = pwd_len as u8;
    // SAFETY: synchronous mailbox write before the flag raise.
    unsafe { MAILBOX_CRED = cred };
    CRED_PENDING.store(1, Ordering::Relaxed);
    crate::dlog!("[WIFI] HTTP config saved, ssid_len={}, password_len={}", cred.ssid_len, cred.password_len);
    1
}

fn form_value(body: &[u8], key: &[u8], output: &mut [u8]) -> Option<usize> {
    let mut needle = [0u8; 33];
    if key.len() + 1 > needle.len() {
        return None;
    }
    needle[..key.len()].copy_from_slice(key);
    needle[key.len()] = b'=';
    let needle = &needle[..key.len() + 1];
    let start = find_bytes(body, needle)? + needle.len();
    let end = body[start..]
        .iter()
        .position(|byte| *byte == b'&' || *byte == b' ' || *byte == b'\r' || *byte == b'\n')
        .map_or(body.len(), |offset| start + offset);
    let mut output_length = 0;
    let mut index = start;
    while index < end && output_length < output.len() {
        let byte = body[index];
        if byte == b'+' {
            output[output_length] = b' ';
            output_length += 1;
            index += 1;
        } else if byte == b'%' && index + 2 < end {
            let high = hex(body[index + 1])?;
            let low = hex(body[index + 2])?;
            output[output_length] = (high << 4) | low;
            output_length += 1;
            index += 3;
        } else {
            output[output_length] = byte;
            output_length += 1;
            index += 1;
        }
    }
    Some(output_length)
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn header_value_number(headers: &[u8], key: &[u8]) -> usize {
    let Some(start) = find_bytes(headers, key) else {
        return 0;
    };
    let mut value = 0usize;
    let mut seen_digit = false;
    for byte in headers[start + key.len()..].iter().copied() {
        match byte {
            b' ' | b'\t' if !seen_digit => {}
            b'0'..=b'9' => {
                seen_digit = true;
                value = value.saturating_mul(10).saturating_add((byte - b'0') as usize);
            }
            _ => break,
        }
    }
    value
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn write_json_string(output: &mut String, bytes: &[u8]) {
    output.push('"');
    if let Ok(value) = core::str::from_utf8(bytes) {
        for character in value.chars() {
            match character {
                '"' => output.push_str("\\\""),
                '\\' => output.push_str("\\\\"),
                '\n' => output.push_str("\\n"),
                '\r' => output.push_str("\\r"),
                '\t' => output.push_str("\\t"),
                '\u{0000}'..='\u{001f}' => {
                    let _ = write!(output, "\\u{:04x}", character as u32);
                }
                _ => output.push(character),
            }
        }
    } else {
        for byte in bytes {
            let _ = write!(output, "\\u00{:02x}", byte);
        }
    }
    output.push('"');
}

fn wifi_results_json() -> String {
    let state = SCAN_STATE.load(Ordering::Relaxed);
    let count = SCAN_COUNT.load(Ordering::Relaxed) as usize;
    let mut output = String::new();
    let _ = write!(output, "{{\"state\":{},\"count\":{},\"items\":[", state, count);
    let entries = scan_entries_mut();
    for index in 0..count.min(MAX_SCAN) {
        let entry = &entries[index];
        if index != 0 {
            output.push(',');
        }
        output.push_str("{\"ssid\":");
        write_json_string(
            &mut output,
            &entry.ssid[..entry.ssid_len.min(33) as usize],
        );
        let _ = write!(
            output,
            ",\"rssi\":{},\"secured\":{}}}",
            entry.rssi, entry.secured
        );
    }
    output.push_str("]}");
    output
}

fn status_json() -> String {
    let mut ssid = [0u8; 32];
    let len = copy_sta_ssid(&mut ssid);
    let mut output = String::new();
    let _ = write!(output, "{{\"state\":{},\"ssid\":", state());
    write_json_string(&mut output, &ssid[..len]);
    // Own station WiFi address (DHCP lease), "" while unconnected.
    let ip = sta_ipv4_packed();
    if ip != 0 {
        let _ = write!(
            output,
            ",\"ip\":\"{}.{}.{}.{}\"",
            (ip >> 24) as u8,
            (ip >> 16) as u8,
            (ip >> 8) as u8,
            ip as u8
        );
    } else {
        output.push_str(",\"ip\":\"\"");
    }
    output.push('}');
    output
}

// --- /api/debug/* endpoints (token-gated, MCP consumers) ---

fn debug_err(status: &str, name: &str) -> (String, HttpBody) {
    (fs_json_header(status), fs_err_body_name(name))
}

fn debug_status_json() -> String {
    use crate::logic::debug_ops::{mirror, MirrorField as M};
    let mut ssid = [0u8; 32];
    let len = copy_sta_ssid(&mut ssid);
    let mut output = String::from("{\"state\":");
    let _ = write!(output, "{},\"ssid\":", state());
    write_json_string(&mut output, &ssid[..len]);
    let ip = sta_ipv4_packed();
    if ip != 0 {
        let _ = write!(
            output,
            ",\"ip\":\"{}.{}.{}.{}\"",
            (ip >> 24) as u8,
            (ip >> 16) as u8,
            (ip >> 8) as u8,
            ip as u8
        );
    } else {
        output.push_str(",\"ip\":\"\"");
    }
    let (flushed_seq, sd_log_ok) = crate::logic::debug_log::status();
    let (heap_used_bytes, heap_free_bytes, heap_capacity_bytes) =
        crate::esp::board::heap_counts(esp_alloc::MemoryCapability::Internal);
    let stack0_used_bytes = crate::esp::board::stack_cpu0_used_bytes();
    let stack0_capacity_bytes = crate::esp::board::stack_cpu0_capacity_bytes();
    let stack1_used_bytes = crate::drivers::display::flush_stack_used_bytes();
    let stack1_capacity_bytes = crate::drivers::display::FLUSH_CORE_STACK_BYTES as u32;
    let _ = write!(
        output,
        ",\"page\":{},\"heap_kib\":{},\"psram_kib\":{},\"psram_total_kib\":{},\"cpu0\":{},\"cpu1\":{},\"sd_present\":{},\"sd_free_mib\":{},\"sd_total_mib\":{},\"batt_mv\":{},\"batt_pct\":{},\"uptime_s\":{},\"flash_used_kib\":{},\"flash_total_kib\":{},\"sd_fail\":{},\"disc_reason\":{},\"mp3_state\":{},\"mp3_pos_s\":{},\"mp3_total_s\":{},\"log_head_seq\":{},\"log_oldest_seq\":{},\"log_flushed_seq\":{},\"sd_log_ok\":{},\"ring_on\":{},\"heap_used_bytes\":{},\"heap_free_bytes\":{},\"heap_capacity_bytes\":{},\"stack0_used_bytes\":{},\"stack0_capacity_bytes\":{},\"stack1_used_bytes\":{},\"stack1_capacity_bytes\":{},\"ntp_state\":{},\"doro_ready\":{},\"theme_loaded\":{}}}",
        mirror(M::Page),
        mirror(M::HeapUsed),
        mirror(M::PsramUsed),
        mirror(M::PsramTotal),
        mirror(M::Cpu0),
        mirror(M::Cpu1),
        mirror(M::SdPresent),
        mirror(M::SdFreeMib),
        mirror(M::SdTotalMib),
        mirror(M::BattMv),
        mirror(M::BattPct),
        mirror(M::UptimeS),
        mirror(M::FlashUsed),
        mirror(M::FlashTotal),
        mirror(M::SdFail),
        mirror(M::DiscReason),
        mirror(M::Mp3State),
        mirror(M::Mp3PosS),
        mirror(M::Mp3TotalS),
        crate::esp::dbglog::head_seq(),
        crate::esp::dbglog::oldest_seq(),
        flushed_seq,
        sd_log_ok as u8,
        crate::esp::dbglog::ring_on() as u8,
        heap_used_bytes,
        heap_free_bytes,
        heap_capacity_bytes,
        stack0_used_bytes,
        stack0_capacity_bytes,
        stack1_used_bytes,
        stack1_capacity_bytes,
        crate::logic::time_sync::state(),
        crate::logic::doro::ready() as u8,
        crate::logic::theme_cfg::loaded() as u8,
    );
    output
}

fn handle_debug_status(request: &[u8]) -> (String, HttpBody) {
    if !token_ok(request) {
        return debug_err("401 Unauthorized", "unauthorized");
    }
    (
        fs_json_header("200 OK"),
        HttpBody::Dynamic(debug_status_json()),
    )
}

fn handle_debug_log(request: &[u8]) -> (String, HttpBody) {
    if !token_ok(request) {
        return debug_err("401 Unauthorized", "unauthorized");
    }
    let since = query_number(request, b"since", 0);
    let max = query_number(request, b"max", 200).min(1000) as usize;
    // Collect lines first (8 KiB cap), then prepend the header row
    // with the actually-written cursor.
    let mut lines = String::new();
    let mut last_seq: u32 = since;
    let mut stopped = false;
    let (next, gap) = crate::esp::dbglog::for_each_since(since, max, |seq, ts_ms, text| {
        if stopped {
            return;
        }
        let mut line = alloc::format!("{} {} {}\n", seq, ts_ms, text);
        if lines.len() + line.len() > 8000 && !lines.is_empty() {
            stopped = true;
            return;
        }
        if lines.len() + line.len() > 8000 {
            line.truncate(8000 - lines.len());
        }
        lines.push_str(&line);
        last_seq = seq;
    });
    let final_next = if stopped { last_seq + 1 } else { next };
    let mut body = alloc::format!(
        "#next={} gap={} head={}\n",
        final_next,
        gap as u8,
        crate::esp::dbglog::head_seq()
    );
    body.push_str(&lines);
    (
        String::from(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\n",
        ),
        HttpBody::Dynamic(body),
    )
}

fn form_u32(body: &[u8], key: &[u8]) -> u32 {
    let mut buf = [0u8; 16];
    let Some(n) = form_value(body, key, &mut buf) else {
        return 0;
    };
    let mut v: u32 = 0;
    for &b in &buf[..n] {
        if b.is_ascii_digit() {
            v = v.saturating_mul(10).saturating_add((b - b'0') as u32);
        } else {
            break;
        }
    }
    v
}

/// Like [`form_u32`] but `None` when the field is absent (touch
/// needs to distinguish absent x2/y2 from an explicit 0).
fn form_u32_opt(body: &[u8], key: &[u8]) -> Option<u32> {
    let mut buf = [0u8; 16];
    let n = form_value(body, key, &mut buf)?;
    let mut v: u32 = 0;
    for &b in &buf[..n] {
        if b.is_ascii_digit() {
            v = v.saturating_mul(10).saturating_add((b - b'0') as u32);
        } else {
            break;
        }
    }
    Some(v)
}

/// Signed form field (optional leading '-'), clamped to i16.
fn form_i16(body: &[u8], key: &[u8]) -> i16 {
    let mut buf = [0u8; 16];
    let Some(n) = form_value(body, key, &mut buf) else {
        return 0;
    };
    let bytes = &buf[..n];
    let (neg, digits) = match bytes.first() {
        Some(b'-') => (true, &bytes[1..]),
        _ => (false, bytes),
    };
    let mut v: i32 = 0;
    for &b in digits {
        if b.is_ascii_digit() {
            v = v.saturating_mul(10).saturating_add((b - b'0') as i32);
        } else {
            break;
        }
    }
    if neg { (-v).clamp(i16::MIN as i32, i16::MAX as i32) as i16 }
    else { v.clamp(i16::MIN as i32, i16::MAX as i32) as i16 }
}

/// GET /api/debug/shot: binary chunk of the PSRAM snapshot staging
/// buffer (esp::surface), token-gated like the other debug routes.
async fn handle_debug_shot(request: &[u8]) -> (String, HttpBody) {
    use crate::esp::surface;
    if !token_ok(request) {
        return debug_err("401 Unauthorized", "unauthorized");
    }
    let off = query_number(request, b"off", 0) as usize;
    let len = query_number(request, b"len", 8192).min(8192) as usize;
    let mut fresh_buf = [0u8; 8];
    let fresh = match query_value(request, b"fresh", &mut fresh_buf) {
        Some(n) => &fresh_buf[..n] == b"1" || &fresh_buf[..n] == b"true",
        None => false,
    };
    if fresh {
        let gen_before = surface::snapshot_gen();
        surface::request_snapshot();
        // ~5 ms poll up to 2 s (await_result pattern above).
        let mut waited = false;
        for _ in 0..400 {
            if surface::snapshot_gen() != gen_before {
                waited = true;
                break;
            }
            Timer::after_millis(5).await;
        }
        if !waited && surface::snapshot_gen() == gen_before {
            return debug_err("503 Service Unavailable", "snapshot timeout");
        }
    }
    let gen = surface::snapshot_gen();
    if gen == 0 {
        return debug_err("503 Service Unavailable", "no snapshot");
    }
    let slice: &'static [u8] = if off >= surface::SNAPSHOT_LEN {
        &[]
    } else {
        match surface::snapshot_slice(off, len) {
            Some(s) => s,
            None => return debug_err("503 Service Unavailable", "no snapshot"),
        }
    };
    let mut h = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: ",
    );
    let _ = core::fmt::Write::write_fmt(
        &mut h,
        format_args!(
            "{}\r\nX-Shot-Gen: {}\r\nX-Shot-Total: {}\r\nX-Shot-W: 360\r\nX-Shot-H: 360\r\nConnection: close\r\n\r\n",
            slice.len(),
            gen,
            surface::SNAPSHOT_LEN
        ),
    );
    (h, HttpBody::Static(slice))
}

fn handle_debug_mic(request: &[u8]) -> (String, HttpBody) {
    use crate::drivers::mic;
    if !token_ok(request) {
        return debug_err("401 Unauthorized", "unauthorized");
    }
    let off = query_number(request, b"off", 0) as usize;
    let len = query_number(request, b"len", 8192).min(8192) as usize;
    let Some((total, chunk)) = mic::capture_download_chunk(off, len) else {
        return debug_err("409 Conflict", "not_ready");
    };
    let mut h = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: ",
    );
    let _ = core::fmt::Write::write_fmt(
        &mut h,
        format_args!(
            "{}\r\nX-Mic-Total: {}\r\nConnection: close\r\n\r\n",
            chunk.len(),
            total
        ),
    );
    (h, HttpBody::Static(chunk))
}

async fn handle_debug_cmd(request: &[u8]) -> (String, HttpBody) {
    use crate::logic::debug_ops as ops;
    if !token_ok(request) {
        return debug_err("401 Unauthorized", "unauthorized");
    }
    let Some(header_end) = find_bytes(request, b"\r\n\r\n") else {
        return debug_err("400 Bad Request", "badrequest");
    };
    let body = &request[header_end + 4..];
    let mut name = [0u8; 16];
    let nlen = form_value(body, b"cmd", &mut name).unwrap_or(0);
    let cmd_name = &name[..nlen];
    if cmd_name == b"touch" {
        let (Some(x), Some(y)) = (form_u32_opt(body, b"x"), form_u32_opt(body, b"y")) else {
            return debug_err("400 Bad Request", "badrequest");
        };
        let x2o = form_u32_opt(body, b"x2");
        let y2o = form_u32_opt(body, b"y2");
        let is_drag = x2o.is_some() || y2o.is_some();
        let packed = |v: Option<u32>| v.map(|n| n & 0xFFFF).unwrap_or(0xFFFF);
        let arg = ((y & 0xFFFF) << 16) | (x & 0xFFFF);
        let arg2 = (packed(y2o) << 16) | packed(x2o);
        let fling = form_i16(body, b"fling");
        let arg3 = ((is_drag as u32) << 16) | (fling as u16 as u32);
        if !ops::submit3(ops::CMD_TOUCH, arg, arg2, arg3) {
            return debug_err("409 Conflict", "busy");
        }
        let kind = if is_drag { "drag" } else { "tap" };
        return match ops::await_result(2000).await {
            Some(0) => {
                let mut s = String::from("{\"ok\":true,\"code\":0,\"touch\":\"");
                s.push_str(kind);
                s.push_str("\"}");
                (fs_json_header("200 OK"), HttpBody::Dynamic(s))
            }
            Some(code) if code == ops::RESP_BUSY => debug_err("409 Conflict", "busy"),
            Some(code) => {
                let mut s = String::from("{\"ok\":false,\"code\":");
                let _ = write!(s, "{}", code);
                s.push('}');
                (fs_json_header("400 Bad Request"), HttpBody::Dynamic(s))
            }
            None => debug_err("504 Gateway Timeout", "timeout"),
        };
    }
    if cmd_name == b"mic" {
        let arg = form_u32(body, b"arg");
        if !ops::submit(ops::CMD_MIC, arg) {
            return debug_err("409 Conflict", "busy");
        }
        return match ops::await_result(2000).await {
            Some(0) => (
                fs_json_header("200 OK"),
                HttpBody::Static(br#"{"ok":true,"mic":"queued"}"#),
            ),
            Some(code) if code == ops::RESP_BUSY => debug_err("409 Conflict", "busy"),
            Some(code) => {
                let mut s = String::from("{\"ok\":false,\"code\":");
                let _ = write!(s, "{}", code);
                s.push('}');
                (fs_json_header("400 Bad Request"), HttpBody::Dynamic(s))
            }
            None => debug_err("504 Gateway Timeout", "timeout"),
        };
    }
    if cmd_name == b"memdump" {
        // Long-running dump: queue_memdump only queues it (false =
        // a dump is active or the mailbox busy -> 409); the await
        // below collects just the queued ack (execute() creating
        // the session), not dump completion.
        if !ops::queue_memdump() {
            return debug_err("409 Conflict", "busy");
        }
        return match ops::await_result(2000).await {
            Some(0) => (
                fs_json_header("200 OK"),
                HttpBody::Static(br#"{"ok":true,"memdump":"queued"}"#),
            ),
            Some(code) if code == ops::RESP_BUSY => debug_err("409 Conflict", "busy"),
            Some(code) => {
                let mut s = String::from("{\"ok\":false,\"code\":");
                let _ = write!(s, "{}", code);
                s.push('}');
                (fs_json_header("400 Bad Request"), HttpBody::Dynamic(s))
            }
            None => debug_err("504 Gateway Timeout", "timeout"),
        };
    }
    let cmd = if cmd_name == b"page" {
        ops::CMD_PAGE
    } else if cmd_name == b"mp3" {
        ops::CMD_MP3
    } else if cmd_name == b"ap" {
        ops::CMD_AP
    } else if cmd_name == b"loglevel" {
        ops::CMD_LOGLEVEL
    } else if cmd_name == b"clearlog" {
        ops::CMD_CLEARLOG
    } else if cmd_name == b"diag" {
        ops::CMD_DIAG
    } else if cmd_name == b"mp3stat" {
        ops::CMD_MP3STAT
    } else if cmd_name == b"doro_reload" {
        ops::CMD_DORO_RELOAD
    } else if cmd_name == b"theme_reload" {
        ops::CMD_THEME_RELOAD
    } else {
        return debug_err("400 Bad Request", "unknown_cmd");
    };
    let arg = form_u32(body, b"arg");
    if !ops::submit(cmd, arg) {
        return debug_err("409 Conflict", "busy");
    }
    match ops::await_result(2000).await {
        Some(0) => (
            fs_json_header("200 OK"),
            HttpBody::Static(br#"{"ok":true,"code":0}"#),
        ),
        Some(code) => {
            let mut s = String::from("{\"ok\":false,\"code\":");
            let _ = write!(s, "{}", code);
            s.push('}');
            (fs_json_header("400 Bad Request"), HttpBody::Dynamic(s))
        }
        None => debug_err("504 Gateway Timeout", "timeout"),
    }
}

fn handle_debug_reboot(request: &[u8]) -> (String, HttpBody) {
    use crate::logic::debug_ops as ops;
    if !token_ok(request) {
        return debug_err("401 Unauthorized", "unauthorized");
    }
    let Some(header_end) = find_bytes(request, b"\r\n\r\n") else {
        return debug_err("400 Bad Request", "badrequest");
    };
    let body = &request[header_end + 4..];
    let mut buf = [0u8; 8];
    let confirm = form_value(body, b"confirm", &mut buf).map(|n| &buf[..n]) == Some(b"1".as_slice());
    if !confirm {
        return debug_err("400 Bad Request", "confirm_required");
    }
    let force = form_u32(body, b"force") == 1;
    // MP3 stopped = model Idle (0) per `logic::mp3` ST_IDLE; any
    // other state (playing/paused) blocks an unforced reboot.
    if !force && ops::mp3_state() != ops::MP3_IDLE {
        return debug_err("409 Conflict", "busy_mp3");
    }
    ops::request_reboot(force);
    (
        fs_json_header("200 OK"),
        HttpBody::Static(br#"{"ok":true,"reset_in_ms":500}"#),
    )
}

const PORTAL_HTML: &[u8] = r##"<!doctype html>
<html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>MIRUI WiFi 配置</title>
<style>
body{font-family:system-ui,sans-serif;max-width:680px;margin:0 auto;padding:24px;background:#f4f7fb;color:#14253a}
.card{background:white;border:1px solid #d8e1eb;border-radius:18px;padding:20px;margin:14px 0;box-shadow:0 4px 16px #14253a12}
h1{font-size:24px;margin:0 0 8px}.muted{color:#71839a;font-size:14px}
label{display:block;margin:12px 0 5px;font-weight:600}
input{box-sizing:border-box;width:100%;padding:11px;border:1px solid #b9cadb;border-radius:10px;font-size:16px}
button{margin-top:12px;background:#25415f;color:white;border:0;border-radius:12px;padding:12px 22px;font-size:16px}
button:active{background:#4d7c9f}button.secondary{background:#4d7c9f}
.status{margin-left:10px;color:#71839a;font-size:14px}
.scan-list{max-height:230px;overflow-y:auto;margin-top:12px;padding:4px;border:1px solid #d8e1eb;border-radius:12px;background:#f8fafc}
.scan-row{display:block;width:100%;margin:4px 0;padding:11px 12px;text-align:left;background:#eef4fa;color:#25415f}
.scan-row:hover,.scan-row:active{background:#dbe8f5}
</style>
<h1>MIRUI WiFi 配置</h1><p class="muted">热点 MIRUI-WIFI · AP 192.168.4.1 · 连上目标 WiFi 后，设备页与下方状态会显示自己的 WiFi 地址（路由器分配的 IP），用该地址即可打开本页</p>
<div class="card"><b>连接状态</b><p id="conn-status">正在查询…</p></div>
<div class="card"><h2>附近 WiFi</h2><button type="button" class="secondary" onclick="scanWifi()">扫描 WiFi</button><span id="wifi-status" class="status">点击开始扫描</span><div id="wifi-list" class="scan-list"></div></div>
<form class="card" method="post" action="/config"><h2>WiFi 配置</h2>
<label>目标 WiFi 名称</label><input name="wifi_ssid" maxlength="32" placeholder="例如：家庭 WiFi" autocomplete="off">
<label>WiFi 密码（开放网络可留空）</label><input name="wifi_password" type="password" maxlength="64" autocomplete="off">
<button type="submit">保存并连接</button></form>
<form method="post" action="/config/forget"><p class="muted">保存新网络会覆盖已保存的旧网络；清除会删除保存的网络并断开当前连接。</p><button type="submit">清除已保存 WiFi（忘记网络）</button></form>
<div class="card"><b>使用说明</b><p>点击扫描列表中的网络可自动填入名称。提交后设备会尝试连接该网络，状态见上方。</p></div>
<div class="card"><h2>存储文件管理</h2><p>远程浏览、上传、编辑 SD 卡或内部 Flash 里的文件（需要设备 WiFi 页上的令牌）。</p><p><a href="/files">打开文件管理页</a></p></div>
<script>
const statusEl=document.getElementById('wifi-status');
const listEl=document.getElementById('wifi-list');
async function pollConn(){
  try{
    const r=await fetch('/api/status',{cache:'no-store'});
    const d=await r.json();
    const names={0:'热点关闭',1:'热点已开，尚未连接目标 WiFi',2:'正在连接 '+(d.ssid||'')+' …',3:'已连接 '+(d.ssid||''),4:'连接失败（ssid='+(d.ssid||'')+'），请核对密码后重试'};
    document.getElementById('conn-status').textContent=(names[d.state]||('状态 '+d.state))+(d.ip?'，本机 WiFi 地址 '+d.ip:'');
  }catch(_){}
}
let scanAttempts=0;
async function scanWifi(){
  scanAttempts=0;
  statusEl.textContent='正在请求扫描…';listEl.replaceChildren();
  try{await fetch('/api/wifi/scan',{cache:'no-store'});pollScan();}
  catch(_){statusEl.textContent='请求失败，请重试';}
}
async function pollScan(){
  try{
    const r=await fetch('/api/wifi/results',{cache:'no-store'});
    const data=await r.json();
    scanAttempts=0;
    renderResults(data);
    if(data.state===0||data.state===1){statusEl.textContent='正在扫描…';setTimeout(pollScan,500);}
    else if(data.state===2){statusEl.textContent='扫描完成：'+data.count+' 个结果';}
    else if(data.state===3){statusEl.textContent='扫描失败，请重试';}
    else{statusEl.textContent='点击开始扫描';}
  }catch(_){
    // APSTA scanning takes the radio off-channel: the phone may
    // drop off the hotspot mid-scan and rejoin seconds later.
    if(++scanAttempts<=20){statusEl.textContent='正在扫描…';setTimeout(pollScan,700);}
    else{statusEl.textContent='读取结果失败';}
  }
}
function renderResults(data){
  listEl.replaceChildren();
  data.items.forEach(item=>{
    const row=document.createElement('button');row.type='button';row.className='scan-row';
    row.textContent=(item.ssid||'(隐藏网络)')+'  '+item.rssi+' dBm'+(item.secured?' · 加密':' · 开放');
    row.onclick=()=>{document.forms[0].elements.wifi_ssid.value=item.ssid;};
    listEl.append(row);
  });
}
pollConn();setInterval(pollConn,2000);
</script>
</html>
"##.as_bytes();

const FILES_HTML: &[u8] = r##"<!doctype html>
<html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>MIRUI 存储文件管理</title>
<style>body{font-family:system-ui,sans-serif;max-width:600px;margin:24px auto;padding:16px;background:#f4f7fb;color:#14253a}.card{background:white;border-radius:18px;padding:20px;margin:16px 0}button{background:#25415f;color:white;border:0;border-radius:10px;padding:8px 14px}button.secondary{background:#dbe8f5;color:#14253a}input,select{padding:8px;border-radius:8px;border:1px solid #b6c4d6}.status{color:#58708d}a{color:#25415f}</style>
<h1>存储文件管理</h1><p><a href="/">返回 WiFi 配置页</a></p>
<div class="card"><h2>存储文件管理</h2>
<p>令牌 <input id="fmToken" size="8" inputmode="numeric" placeholder="看设备WiFi页"> <button type="button" class="secondary" onclick="fmList('')">刷新</button> <button type="button" class="secondary" onclick="fmMkdir()">新建文件夹</button></p>
<p>存储位置 <select id="fmSrc" onchange="fmSwitch()"><option value="auto">自动（优先 SD 卡）</option><option value="sd">SD 卡</option><option value="flash">内部 Flash</option></select> <span id="fmBackend" class="status"></span></p>
<p>当前目录 <b id="fmPath">/</b></p>
<div id="fmList"></div>
<p><input type="file" id="fmFile"> <button type="button" onclick="fmUpload()">上传到当前目录</button></p>
<textarea id="fmText" rows="12" style="width:100%" hidden></textarea>
<p id="fmTextBtns" hidden><button type="button" onclick="fmSaveText()">保存文本</button> <button type="button" class="secondary" onclick="fmCloseText()">关闭编辑</button></p>
<p id="fmMsg" class="status"></p></div>
<script>
let fmCur='',fmEditPath='';
const fmMsgEl=document.getElementById('fmMsg');
function fmShow(m){fmMsgEl.textContent=m||'';}
window.addEventListener('unhandledrejection',e=>{fmShow('错误: '+(e.reason&&e.reason.message?e.reason.message:e.reason));});
async function fmApi(url,opts){opts=opts||{};const src=document.getElementById('fmSrc').value;url+=(url.indexOf('?')>=0?'&':'?')+'src='+encodeURIComponent(src);opts.headers=Object.assign({'X-Token':document.getElementById('fmToken').value},opts.headers||{});const r=await fetch(url,opts);if(!r.ok)throw new Error('HTTP '+r.status);return r;}
async function fmJson(url,opts){return (await fmApi(url,opts)).json();}
function fmErr(d){if(d.ok===false)throw new Error(d.error||'error');return d;}
async function fmList(path){fmCur=path;document.getElementById('fmPath').textContent='/'+path;const d=fmErr(await fmJson('/api/fs/list?path='+encodeURIComponent(path)));const be=document.getElementById('fmBackend');if(be)be.textContent='实际后端: '+(d.backend==='internal'?'内部 Flash':(d.backend==='sd'?'SD 卡':'无存储'));const el=document.getElementById('fmList');el.replaceChildren();if(path){el.appendChild(fmRow('..',true,0,path.split('/').slice(0,-1).join('/')));}for(const it of d.items){el.appendChild(fmRow(it.name,!!it.dir,it.size,path?path+'/'+it.name:it.name));}}
function fmRow(name,dir,size,path){const row=document.createElement('div');const sp=document.createElement('span');sp.textContent=(dir?'[目录] ':'')+name+' ('+size+') ';row.appendChild(sp);const mk=(label,fn)=>{const b=document.createElement('button');b.type='button';b.className='secondary';b.textContent=label;b.onclick=fn;row.appendChild(b);row.appendChild(document.createTextNode(' '));};if(dir){mk('打开',()=>fmList(path));}else{mk('下载',()=>fmDownload(path));mk('编辑',()=>fmEdit(path));}mk('重命名',async()=>{const n=prompt('新名称',name);if(!n)return;fmErr(await fmJson('/api/fs/rename',{method:'POST',body:new URLSearchParams({from:path,to:n})}));fmList(fmCur);});mk('删除',async()=>{if(!confirm('删除 '+name+' ?'))return;fmErr(await fmJson('/api/fs/delete',{method:'POST',body:new URLSearchParams({path:path})}));fmList(fmCur);});return row;}
async function fmReadAll(path){let off=0;const parts=[];for(;;){const r=await fmApi('/api/fs/read?path='+encodeURIComponent(path)+'&off='+off+'&len=8192');const buf=await r.arrayBuffer();if(buf.byteLength===0)break;parts.push(buf);off+=buf.byteLength;if(buf.byteLength<8192)break;}return new Blob(parts);}
async function fmDownload(path){const blob=await fmReadAll(path);const a=document.createElement('a');a.href=URL.createObjectURL(blob);a.download=path.split('/').pop();a.click();}
async function fmEdit(path){const blob=await fmReadAll(path);fmEditPath=path;const t=document.getElementById('fmText');t.value=await blob.text();t.hidden=false;document.getElementById('fmTextBtns').hidden=false;}
async function fmWriteAll(path,data){fmErr(await fmJson('/api/fs/write/begin',{method:'POST',body:new URLSearchParams({path:path})}));try{const CH=3000;for(let i=0;i<data.size;i+=CH){fmErr(await fmJson('/api/fs/write/chunk',{method:'POST',body:data.slice(i,i+CH)}));}fmErr(await fmJson('/api/fs/write/finish',{method:'POST'}));}catch(e){await fmJson('/api/fs/write/abort',{method:'POST'}).catch(()=>{});throw e;}}
async function fmUpload(){const f=document.getElementById('fmFile').files[0];if(!f)return;fmShow('上传中 '+f.name+' ...');try{await fmWriteAll(fmCur?fmCur+'/'+f.name:f.name,f);fmShow('上传完成');fmList(fmCur);}catch(e){fmShow('上传失败: '+e.message);}}
async function fmSaveText(){try{await fmWriteAll(fmEditPath,new Blob([document.getElementById('fmText').value]));fmCloseText();fmShow('已保存');fmList(fmCur);}catch(e){fmShow('保存失败: '+e.message);}}
function fmSwitch(){fmCloseText();fmShow('');fmList('');}
function fmCloseText(){document.getElementById('fmText').hidden=true;document.getElementById('fmTextBtns').hidden=true;}
async function fmMkdir(){const n=prompt('文件夹名称');if(!n)return;try{fmErr(await fmJson('/api/fs/mkdir',{method:'POST',body:new URLSearchParams({path:fmCur?fmCur+'/'+n:n})}));fmList(fmCur);}catch(e){fmShow('建目录失败: '+e.message);}}
</script>
</html>
"##.as_bytes();

const CONFIG_SAVED_HTML: &[u8] = r##"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>配置已保存</title><style>body{font-family:system-ui,sans-serif;max-width:600px;margin:60px auto;padding:24px;background:#f4f7fb;color:#14253a}.card{background:white;border-radius:18px;padding:28px;text-align:center}a{color:#25415f}</style><div class="card"><h1>配置已保存</h1><p>已存入设备，重启后自动连接该网络。正在尝试连接目标 WiFi。</p><p><a href="/">返回配置页面</a></p></div></html>"##.as_bytes();
const FORGOT_HTML: &[u8] = r##"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>已清除</title><style>body{font-family:system-ui,sans-serif;max-width:600px;margin:60px auto;padding:24px;background:#f4f7fb;color:#14253a}.card{background:white;border-radius:18px;padding:28px;text-align:center}a{color:#25415f}</style><div class="card"><h1>已清除</h1><p>保存的 WiFi 已删除，设备已断开该网络。</p><p><a href="/">返回配置页面</a></p></div></html>"##.as_bytes();
