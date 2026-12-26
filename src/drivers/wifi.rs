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
use static_cell::StaticCell;
use esp_println::println;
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

impl ScanEntry {
    const EMPTY: Self = Self {
        ssid: [0; 33],
        ssid_len: 0,
        rssi: 0,
        secured: false,
    };
}

// --- Mailboxes and shared state (see module docs) ---
static AP_CMD: AtomicU32 = AtomicU32::new(AP_CMD_NONE);
static CRED_PENDING: AtomicU32 = AtomicU32::new(0);
static SCAN_REQ: AtomicU32 = AtomicU32::new(0);
static CONN_STATE: AtomicU32 = AtomicU32::new(WIFI_ST_OFF);
static SCAN_STATE: AtomicU32 = AtomicU32::new(SCAN_IDLE);
static SCAN_COUNT: AtomicU32 = AtomicU32::new(0);

static mut MAILBOX_CRED: Credentials = Credentials {
    ssid: [0; 32],
    ssid_len: 0,
    password: [0; 64],
    password_len: 0,
};
static mut STA_SSID: [u8; 32] = [0; 32];
static mut STA_SSID_LEN: u8 = 0;
static mut SCAN_ENTRIES: [ScanEntry; MAX_SCAN] = [ScanEntry::EMPTY; MAX_SCAN];

/// Queue an AP on/off change for the controller task.
pub fn set_ap(on: bool) {
    AP_CMD.store(if on { AP_CMD_ON } else { AP_CMD_OFF }, Ordering::Relaxed);
}

/// Current connection state (`WIFI_ST_*`).
pub fn state() -> u32 {
    CONN_STATE.load(Ordering::Relaxed)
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
            println!("[WIFI] mode applied, ap={}", ap_enabled);
            true
        }
        Err(error) => {
            println!("[WIFI] mode change failed: {:?}", error);
            set_state(WIFI_ST_FAILED);
            false
        }
    }
}

macro_rules! mk_static {
    ($t:ty, $value:expr) => {{
        static CELL: StaticCell<$t> = StaticCell::new();
        CELL.uninit().write($value)
    }};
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
    println!("[WIFI] starting: AP {} @ {}", AP_SSID_STR, AP_IP_STR);
    let ap_interface = Interface::access_point();
    let sta_interface = Interface::station();
    let initial = Config::AccessPointStation(StationConfig::default(), ap_config());
    let mut controller = match WifiController::new(
        wifi,
        ControllerConfig::default().with_initial_config(initial),
    ) {
        Ok(c) => c,
        Err(error) => {
            println!("[WIFI] controller init failed: {:?}", error);
            set_state(WIFI_ST_FAILED);
            return;
        }
    };
    if let Err(error) = controller.set_power_saving(PowerSaveMode::None) {
        println!("[WIFI] power saving config failed: {:?}", error);
    }

    let rng = Rng::new();
    let seed = ((rng.random() as u64) << 32) | (rng.random() as u64);
    let ap_net = embassy_net::Config::ipv4_static(StaticConfigV4 {
        address: Ipv4Cidr::new(AP_ADDRESS, 24),
        gateway: None,
        dns_servers: Default::default(),
    });
    let sta_net = embassy_net::Config::dhcpv4(Default::default());
    let (ap_stack, ap_runner) = embassy_net::new(
        ap_interface,
        ap_net,
        mk_static!(StackResources<4>, StackResources::<4>::new()),
        seed,
    );
    let (sta_stack, sta_runner) = embassy_net::new(
        sta_interface,
        sta_net,
        mk_static!(StackResources<4>, StackResources::<4>::new()),
        seed,
    );
    let _ = sta_stack;
    set_state(WIFI_ST_AP_ON);
    macro_rules! spawn {
        ($t:expr) => {
            match $t {
                Ok(token) => {
                    let _ = spawner.spawn(token);
                }
                Err(_) => println!("[WIFI] spawn failed"),
            }
        };
    }
    spawn!(wifi_controller(controller));
    spawn!(net_task(ap_runner));
    spawn!(net_task(sta_runner));
    spawn!(run_dhcp(ap_stack));
    spawn!(http_server(ap_stack));
    println!("[WIFI] controller + network tasks spawned");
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

#[embassy_executor::task]
async fn wifi_controller(mut controller: WifiController<'static>) {
    // `start` applied AP+STA already; mirror that here.
    let mut ap_enabled = true;
    let mut last_cred: Option<Credentials> = None;
    let mut connected = false;
    let mut failed = false;
    let mut need_connect = false;
    let mut retry_ticks: u32 = 0;
    set_state(WIFI_ST_AP_ON);
    println!("[WIFI] controller task started (AP on)");

    loop {
        match AP_CMD.swap(AP_CMD_NONE, Ordering::Relaxed) {
            AP_CMD_ON if !ap_enabled => {
                ap_enabled = true;
                apply_config(&mut controller, true, last_cred);
            }
            AP_CMD_OFF if ap_enabled => {
                ap_enabled = false;
                apply_config(&mut controller, false, last_cred);
            }
            _ => {}
        }

        if CRED_PENDING.swap(0, Ordering::Relaxed) != 0 {
            // SAFETY: http task wrote the mailbox synchronously
            // before raising the flag (module docs).
            let cred = unsafe { MAILBOX_CRED };
            println!(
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
                    println!("[WIFI] scan finished: {} result(s)", results.len());
                    let mut count = 0usize;
                    for ap in &results {
                        if count >= MAX_SCAN {
                            break;
                        }
                        let bytes = ap.ssid.as_str().as_bytes();
                        let len = bytes.len().min(32);
                        let entry = unsafe {
                            &mut *core::ptr::addr_of_mut!(SCAN_ENTRIES)
                                .cast::<ScanEntry>()
                                .add(count)
                        };
                        entry.ssid = [0; 33];
                        entry.ssid[..len].copy_from_slice(&bytes[..len]);
                        entry.ssid_len = len as u8;
                        entry.rssi = ap.signal_strength;
                        entry.secured = !matches!(
                            ap.auth_method,
                            Some(esp_radio::wifi::AuthenticationMethod::None)
                        );
                        count += 1;
                        println!(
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
                    println!("[WIFI] scan failed: {:?}", error);
                    SCAN_COUNT.store(0, Ordering::Relaxed);
                    SCAN_STATE.store(SCAN_FAILED, Ordering::Relaxed);
                }
                Either::Second(_) => {
                    println!("[WIFI] scan timed out");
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
                println!("[WIFI] connecting...");
                match controller.connect_async().await {
                    Ok(info) => {
                        println!("[WIFI] connected to {}", info.ssid.as_str());
                        set_connected_ssid(info.ssid.as_str());
                        connected = true;
                        failed = false;
                    }
                    Err(ConnectionError::Failed(info)) => {
                        println!(
                            "[WIFI] connect failed: reason={:?} rssi={} -> {}",
                            info.reason,
                            info.rssi,
                            describe_disconnect_reason(info.reason)
                        );
                        connected = false;
                        failed = true;
                    }
                    Err(ConnectionError::WifiError(error)) => {
                        println!("[WIFI] connect failed: {:?}", error);
                        connected = false;
                        failed = true;
                    }
                    Err(_) => {
                        println!("[WIFI] connect failed (other)");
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
    println!("[WIFI] network runner started");
    runner.run().await;
}

#[embassy_executor::task]
async fn run_dhcp(stack: Stack<'static>) {
    use edge_dhcp::{
        server::{Server as DhcpServer, ServerOptions},
        Packet,
    };

    let mut rx_metadata = [PacketMetadata::EMPTY; 8];
    let mut tx_metadata = [PacketMetadata::EMPTY; 8];
    let rx_buffer = alloc_psram_slice(1024);
    let tx_buffer = alloc_psram_slice(1024);
    let mut socket = UdpSocket::new(
        stack,
        &mut rx_metadata,
        rx_buffer,
        &mut tx_metadata,
        tx_buffer,
    );
    let dhcp_endpoint = IpEndpoint::new(IpAddress::v4(0, 0, 0, 0), 67);

    println!("[WIFI] DHCP binding UDP port 67");
    loop {
        match socket.bind(dhcp_endpoint) {
            Ok(()) => {
                println!("[WIFI] DHCP UDP port 67 ready");
                break;
            }
            Err(error) => {
                println!("[WIFI] DHCP bind failed: {:?}", error);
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
        println!("[WIFI] DHCP received {} bytes from {:?}", length, metadata);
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
            println!("[WIFI] DHCP response send failed: {:?}", error);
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
async fn http_server(stack: Stack<'static>) {
    let rx_buffer = alloc_psram_slice(4096);
    let tx_buffer = alloc_psram_slice(2048);
    let mut socket = TcpSocket::new(stack, rx_buffer, tx_buffer);
    socket.set_timeout(Some(Duration::from_secs(10)));
    println!("[WIFI] HTTP portal on port 80");
    let request = alloc_psram_slice(4096);

    loop {
        if socket
            .accept(IpListenEndpoint { addr: None, port: 80 })
            .await
            .is_err()
        {
            socket.abort();
            continue;
        }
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
        println!("[WIFI] HTTP request, {} bytes", length);
        let (header, body): (&[u8], HttpBody) = if request.starts_with(b"GET /api/wifi/scan ") {
            println!("[WIFI] HTTP scan requested");
            request_scan();
            (
                b"HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                HttpBody::Static(br#"{"ok":true}"#),
            )
        } else if request.starts_with(b"GET /api/wifi/results ") {
            (
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                HttpBody::Dynamic(wifi_results_json()),
            )
        } else if request.starts_with(b"GET /api/status ") {
            (
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                HttpBody::Dynamic(status_json()),
            )
        } else {
            let stored = process_request(&request[..length]);
            (
                b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n",
                HttpBody::Static(if stored { CONFIG_SAVED_HTML } else { PORTAL_HTML }),
            )
        };
        let _ = socket.write_all(header).await;
        let _ = socket.write_all(body.as_bytes()).await;
        let _ = socket.flush().await;
        socket.close();
        Timer::after_millis(20).await;
        socket.abort();
    }
}

fn request_complete(request: &[u8]) -> bool {
    let Some(header_end) = find_bytes(request, b"\r\n\r\n") else {
        return false;
    };
    let content_length = header_value_number(&request[..header_end], b"Content-Length:");
    request.len() >= header_end + 4 + content_length
}

/// POST /config handler: parse the form, stash credentials in the
/// mailbox synchronously, then raise `CRED_PENDING`.
fn process_request(request: &[u8]) -> bool {
    let Some(header_end) = find_bytes(request, b"\r\n\r\n") else {
        return false;
    };
    if !request.starts_with(b"POST /config ") {
        return false;
    }
    let body = &request[header_end + 4..];
    let mut cred = Credentials {
        ssid: [0; 32],
        ssid_len: 0,
        password: [0; 64],
        password_len: 0,
    };
    let Some(ssid_len) = form_value(body, b"wifi_ssid", &mut cred.ssid) else {
        return false;
    };
    cred.ssid_len = ssid_len as u8;
    if ssid_len == 0 {
        return false;
    }
    let Some(pwd_len) = form_value(body, b"wifi_password", &mut cred.password) else {
        return false;
    };
    cred.password_len = pwd_len as u8;
    // SAFETY: synchronous mailbox write before the flag raise.
    unsafe { MAILBOX_CRED = cred };
    CRED_PENDING.store(1, Ordering::Relaxed);
    println!(
        "[WIFI] HTTP config saved, ssid_len={}, password_len={}",
        cred.ssid_len, cred.password_len
    );
    true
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
    for byte in headers[start + key.len()..].iter().copied() {
        if byte.is_ascii_digit() {
            value = value.saturating_mul(10).saturating_add((byte - b'0') as usize);
        } else if value != 0 {
            break;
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
    let base = core::ptr::addr_of!(SCAN_ENTRIES).cast::<ScanEntry>();
    for index in 0..count.min(MAX_SCAN) {
        let entry = unsafe { &*base.add(index) };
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
    output.push('}');
    output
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
<h1>MIRUI WiFi 配置</h1><p class="muted">热点 MIRUI-WIFI · 设备地址 192.168.4.1</p>
<div class="card"><b>连接状态</b><p id="conn-status">正在查询…</p></div>
<div class="card"><h2>附近 WiFi</h2><button type="button" class="secondary" onclick="scanWifi()">扫描 WiFi</button><span id="wifi-status" class="status">点击开始扫描</span><div id="wifi-list" class="scan-list"></div></div>
<form class="card" method="post" action="/config"><h2>WiFi 配置</h2>
<label>目标 WiFi 名称</label><input name="wifi_ssid" maxlength="32" placeholder="例如：家庭 WiFi" autocomplete="off">
<label>WiFi 密码（开放网络可留空）</label><input name="wifi_password" type="password" maxlength="64" autocomplete="off">
<button type="submit">保存并连接</button></form>
<div class="card"><b>使用说明</b><p>点击扫描列表中的网络可自动填入名称。提交后设备会尝试连接该网络，状态见上方。</p></div>
<script>
const statusEl=document.getElementById('wifi-status');
const listEl=document.getElementById('wifi-list');
async function pollConn(){
  try{
    const r=await fetch('/api/status',{cache:'no-store'});
    const d=await r.json();
    const names={0:'热点关闭',1:'热点已开，尚未连接目标 WiFi',2:'正在连接 '+(d.ssid||'')+' …',3:'已连接 '+(d.ssid||''),4:'连接失败（ssid='+(d.ssid||'')+'），请核对密码后重试'};
    document.getElementById('conn-status').textContent=names[d.state]||('状态 '+d.state);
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

const CONFIG_SAVED_HTML: &[u8] = r##"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>配置已保存</title><style>body{font-family:system-ui,sans-serif;max-width:600px;margin:60px auto;padding:24px;background:#f4f7fb;color:#14253a}.card{background:white;border-radius:18px;padding:28px;text-align:center}a{color:#25415f}</style><div class="card"><h1>配置已保存</h1><p>设备已经接受配置，正在尝试连接目标 WiFi。</p><p><a href="/">返回配置页面</a></p></div></html>"##.as_bytes();
