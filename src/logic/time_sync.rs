//! NTP time synchronization over the STA embassy-net stack plus
//! a 1 Hz civil-time publish into the model clock pack.
//!
//! The `run` task (spawned by the WiFi driver next to the HTTP
//! server) polls NTP servers in order until one answers, then
//! anchors the sample with a monotonic-millis base (seqlock
//! atomics) so `service` can extrapolate UTC seconds between
//! hourly refreshes — and across later refresh failures. All
//! display time is UTC+8; `service` converts to civil date/time
//! at most once per second (and immediately on state change)
//! and publishes only changed packs.
//!
//! Adapted from esp_slint's `bsp/src/features/time_sync.rs`
//! (same embassy-net 0.8 UDP/DNS flow), trimmed to the five
//! spec servers and this repo's `dlog!` logging.

use core::sync::atomic::{fence, AtomicU32, AtomicU8, Ordering};

use embassy_futures::select::{select, Either};
use embassy_net::{
    dns::DnsQueryType,
    udp::{PacketMetadata, UdpMetadata, UdpSocket},
    IpAddress, IpEndpoint, IpListenEndpoint, Stack,
};
use embassy_time::{Duration, Instant, Timer};

use crate::logic::model::{clock_ui_pack, MonitorHandle, NTP_OFFLINE, NTP_SYNCED, NTP_SYNCING};

const NTP_SERVERS: &[&str] = &[
    "ntp.aliyun.com",
    "ntp1.aliyun.com",
    "pool.ntp.org",
    "time.cloudflare.com",
    "ntp.ntsc.ac.cn",
];

const NTP_PORT: u16 = 123;
const NTP_PACKET_LEN: usize = 48;
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;
const DNS_TIMEOUT: Duration = Duration::from_secs(4);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
const SYNC_INTERVAL: Duration = Duration::from_secs(3_600);
const RETRY_INTERVAL: Duration = Duration::from_secs(30);
const LINK_DOWN_INTERVAL: Duration = Duration::from_secs(2);
/// Display timezone: UTC+8.
const UTC_PLUS_8_SECS: u64 = 8 * 3_600;

// --- shared state: latest NTP state + seqlock time anchor ---
// Seq discipline: 0 = no anchor yet, odd = writer in flight,
// even (nonzero) = stable sample. The single writer is the
// `run` task; readers (`service`, CPU0 main loop) spin-retry
// until the sequence is stable across their reads.
static STATE: AtomicU8 = AtomicU8::new(NTP_OFFLINE);
static ANCHOR_SEQ: AtomicU32 = AtomicU32::new(0);
static ANCHOR_UNIX: AtomicU32 = AtomicU32::new(0);
static ANCHOR_BASE_MS: AtomicU32 = AtomicU32::new(0);

fn set_state(state: u8) {
    STATE.store(state, Ordering::Release);
}

/// Current NTP state (`NTP_OFFLINE` / `NTP_SYNCING` / `NTP_SYNCED`).
pub fn state() -> u8 {
    STATE.load(Ordering::Acquire)
}

fn publish_anchor(unix: u32) {
    ANCHOR_SEQ.fetch_add(1, Ordering::AcqRel); // -> odd: writing
    ANCHOR_UNIX.store(unix, Ordering::Relaxed);
    ANCHOR_BASE_MS.store(Instant::now().as_millis() as u32, Ordering::Relaxed);
    fence(Ordering::Release);
    ANCHOR_SEQ.fetch_add(1, Ordering::AcqRel); // -> even: stable
}

fn read_anchor() -> Option<(u32, u32)> {
    loop {
        let seq = ANCHOR_SEQ.load(Ordering::Acquire);
        if seq == 0 {
            return None;
        }
        if seq & 1 != 0 {
            core::hint::spin_loop();
            continue;
        }
        let unix = ANCHOR_UNIX.load(Ordering::Relaxed);
        let base_ms = ANCHOR_BASE_MS.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        if ANCHOR_SEQ.load(Ordering::Acquire) == seq {
            return Some((unix, base_ms));
        }
    }
}

/// Extrapolated UTC unix seconds from the anchor, if synced once.
fn now_unix() -> Option<u64> {
    let (unix, base_ms) = read_anchor()?;
    let elapsed_ms = (Instant::now().as_millis() as u32).wrapping_sub(base_ms);
    Some(unix as u64 + (elapsed_ms / 1_000) as u64)
}

// --- civil date conversion (UTC+8 applied by the caller) ---

struct Civil {
    hour: u8,
    minute: u8,
    second: u8,
    month: u8,
    day: u8,
    weekday: u8,
}

/// Unix seconds -> civil fields. Weekday 0=SUN..6=SAT with
/// 1970-01-01 (day 0) = THU = 4. Date via Howard Hinnant's
/// `civil_from_days` (era-based, 400-year cycles).
fn civil_from_unix(unix: u64) -> Civil {
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let _ = era * 400 + yoe; // year not needed for the clock pack
    Civil {
        hour: (secs / 3_600) as u8,
        minute: ((secs % 3_600) / 60) as u8,
        second: (secs % 60) as u8,
        month: month as u8,
        day: day as u8,
        weekday: (days + 4).rem_euclid(7) as u8,
    }
}

// --- main-loop publish (cached at 1 Hz) ---

static LAST_PACK: AtomicU32 = AtomicU32::new(0);
static LAST_MS: AtomicU32 = AtomicU32::new(0);
static LAST_STATE: AtomicU8 = AtomicU8::new(NTP_OFFLINE);

/// Publish the current clock pack (main loop, every iteration;
/// recomputes at most once per second or on NTP state change,
/// and only writes the model when the pack changed).
pub fn service(handle: &MonitorHandle) {
    let st = state();
    let now_ms = Instant::now().as_millis() as u32;
    if now_ms.wrapping_sub(LAST_MS.load(Ordering::Relaxed)) < 1_000
        && st == LAST_STATE.load(Ordering::Relaxed)
    {
        return;
    }
    LAST_MS.store(now_ms, Ordering::Relaxed);
    LAST_STATE.store(st, Ordering::Relaxed);
    let pack = if st == NTP_SYNCED {
        match now_unix() {
            Some(unix) => {
                let c = civil_from_unix(unix + UTC_PLUS_8_SECS);
                clock_ui_pack(c.hour, c.minute, c.second, c.month, c.day, c.weekday, st)
            }
            None => clock_ui_pack(0, 0, 0, 0, 0, 0, st),
        }
    } else {
        clock_ui_pack(0, 0, 0, 0, 0, 0, st)
    };
    if pack != LAST_PACK.load(Ordering::Relaxed) {
        LAST_PACK.store(pack, Ordering::Relaxed);
        handle.set_clock_ui(pack);
    }
}

// --- NTP task ---

/// PSRAM socket buffers owned by `run` (allocated once, reused
/// every attempt; keeps them out of the task future/stack).
struct SocketBuffers {
    rx_metadata: &'static mut [PacketMetadata],
    rx_buffer: &'static mut [u8],
    tx_metadata: &'static mut [PacketMetadata],
    tx_buffer: &'static mut [u8],
    response: &'static mut [u8],
}

fn socket_buffers() -> SocketBuffers {
    let rx_metadata = crate::esp::board::alloc_psram_slice::<PacketMetadata>(1);
    rx_metadata.fill(PacketMetadata::EMPTY);
    let tx_metadata = crate::esp::board::alloc_psram_slice::<PacketMetadata>(1);
    tx_metadata.fill(PacketMetadata::EMPTY);
    SocketBuffers {
        rx_metadata,
        rx_buffer: crate::esp::board::alloc_psram_slice::<u8>(128),
        tx_metadata,
        tx_buffer: crate::esp::board::alloc_psram_slice::<u8>(NTP_PACKET_LEN),
        response: crate::esp::board::alloc_psram_slice::<u8>(128),
    }
}

#[embassy_executor::task]
pub async fn run(stack: Stack<'static>) {
    crate::dlog!("[NTP] task started");
    let mut buffers = socket_buffers();
    loop {
        if !stack.is_link_up() || !stack.is_config_up() {
            // Keep showing anchored time across link loss; only a
            // never-synced clock reports OFFLINE here.
            set_state(if read_anchor().is_some() {
                NTP_SYNCED
            } else {
                NTP_OFFLINE
            });
            Timer::after(LINK_DOWN_INTERVAL).await;
            continue;
        }
        if read_anchor().is_none() {
            set_state(NTP_SYNCING);
        }
        match sync_once(stack, &mut buffers).await {
            Some(unix) => {
                publish_anchor(unix);
                set_state(NTP_SYNCED);
                crate::dlog!("[NTP] synced unix={}", unix);
                Timer::after(SYNC_INTERVAL).await;
            }
            None => {
                crate::dlog!("[NTP] sync failed");
                if read_anchor().is_none() {
                    set_state(NTP_OFFLINE);
                }
                Timer::after(RETRY_INTERVAL).await;
            }
        }
    }
}

async fn sync_once(stack: Stack<'static>, buffers: &mut SocketBuffers) -> Option<u32> {
    for server in NTP_SERVERS {
        if let Some(unix) = sync_server(stack, server, buffers).await {
            return Some(unix);
        }
    }
    None
}

async fn sync_server(
    stack: Stack<'static>,
    server: &str,
    buffers: &mut SocketBuffers,
) -> Option<u32> {
    let server_ip = resolve_ipv4(stack, server).await?;

    let mut socket = UdpSocket::new(
        stack,
        &mut buffers.rx_metadata,
        &mut buffers.rx_buffer,
        &mut buffers.tx_metadata,
        &mut buffers.tx_buffer,
    );
    // Wildcard listener: binding a concrete local address rejects replies.
    socket
        .bind(IpListenEndpoint {
            addr: None,
            port: 0,
        })
        .ok()?;
    let local_address = stack
        .config_v4()
        .map(|config| IpAddress::Ipv4(config.address.address()))?;
    let remote_endpoint = UdpMetadata {
        endpoint: IpEndpoint::new(server_ip, NTP_PORT),
        local_address: Some(local_address),
        meta: Default::default(),
    };

    let mut request = [0u8; NTP_PACKET_LEN];
    request[0] = 0x23; // LI=0, VN=4, Mode=3 (client)
    socket.send_to(&request, remote_endpoint).await.ok()?;
    match select(socket.flush(), Timer::after(RESPONSE_TIMEOUT)).await {
        Either::First(()) => {}
        Either::Second(_) => return None,
    }

    match select(
        socket.recv_from(&mut buffers.response),
        Timer::after(RESPONSE_TIMEOUT),
    )
    .await
    {
        Either::First(Ok((length, _metadata))) => {
            let len = length.min(buffers.response.len());
            parse_response(&buffers.response[..len])
        }
        _ => None,
    }
}

async fn resolve_ipv4(stack: Stack<'static>, name: &str) -> Option<IpAddress> {
    match select(
        stack.dns_query(name, DnsQueryType::A),
        Timer::after(DNS_TIMEOUT),
    )
    .await
    {
        Either::First(Ok(addresses)) => addresses.into_iter().next(),
        _ => None,
    }
}

fn parse_response(response: &[u8]) -> Option<u32> {
    if response.len() < NTP_PACKET_LEN {
        return None;
    }
    let mode = response[0] & 0x07;
    if mode != 4 && mode != 5 {
        return None;
    }
    if response[1] == 0 {
        return None; // stratum 0 = kiss-of-death / unspecified
    }
    let ntp_seconds =
        u32::from_be_bytes([response[40], response[41], response[42], response[43]]) as u64;
    u32::try_from(ntp_seconds.checked_sub(NTP_UNIX_OFFSET)?).ok()
}
