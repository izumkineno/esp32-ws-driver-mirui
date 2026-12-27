//! Clock time source: the PCF85063A RTC is the steady-state
//! ticking clock (polled at 10 Hz on CPU0), with NTP
//! synchronization over the STA embassy-net stack as the
//! calibration source and a 1 Hz civil-time publish into the
//! model clock pack.
//!
//! `init` (boot, before the NTP task) initializes the RTC and,
//! when the reading is valid and recent enough, publishes the
//! boot anchor in state `NTP_RTC` so the clock shows valid time
//! immediately. `service` polls the RTC every 100 ms while the
//! time state is valid and displays the RTC UTC directly. The
//! anchor (seqlock atomics with a monotonic-millis base) is only
//! a fallback if RTC polling fails or the RTC is unavailable.
//! The `run` task (spawned by the WiFi driver next to the HTTP
//! server) polls NTP servers in order until one answers, anchors
//! the sample, and writes UTC back to the RTC on every success
//! (state `NTP_SYNCED`). All display time is UTC+8; `service`
//! converts to civil date/time when the displayed second changes
//! (and immediately on state change) and publishes only changed
//! packs.
//!
//! Adapted from esp_slint's `bsp/src/features/time_sync.rs`
//! (same embassy-net 0.8 UDP/DNS flow), trimmed to the five
//! spec servers and this repo's `dlog!` logging.

use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU8, Ordering};

use embassy_futures::select::{select, Either};
use embassy_net::{
    dns::DnsQueryType,
    udp::{PacketMetadata, UdpMetadata, UdpSocket},
    IpAddress, IpEndpoint, IpListenEndpoint, Stack,
};
use embassy_time::{Duration, Instant, Timer};

use crate::drivers::rtc;
use crate::logic::model::{
    clock_ui_pack, MonitorHandle, NTP_OFFLINE, NTP_RTC, NTP_SYNCED, NTP_SYNCING,
};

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
/// Earliest accepted RTC time: 2025-01-01T00:00:00Z.
const RTC_MIN_UNIX: u64 = 1_735_689_600;
/// RTC polling cadence while the RTC is the clock source.
const RTC_POLL_MS: u32 = 100;
/// Minimum spacing between RTC poll failure warnings.
const RTC_WARN_INTERVAL_MS: u32 = 60_000;

// --- shared state: latest time-source state + seqlock anchor ---
// Seq discipline: 0 = no anchor yet, odd = writer in flight,
// even (nonzero) = stable sample. `init` publishes the first
// anchor at boot (before the NTP task exists); after that the
// single writer is the `run` task. Readers (`service`, CPU0
// main loop) spin-retry until the sequence is stable across
// their reads. The anchor backs NTP link-state checks and is the
// fallback time source if RTC polling/write fails; normal time
// comes from polling the RTC.
static STATE: AtomicU8 = AtomicU8::new(NTP_OFFLINE);
static ANCHOR_SEQ: AtomicU32 = AtomicU32::new(0);
static ANCHOR_UNIX: AtomicU32 = AtomicU32::new(0);
static ANCHOR_BASE_MS: AtomicU32 = AtomicU32::new(0);
/// True when the RTC is a trusted time source: set after a valid
/// boot read or a successful NTP write; cleared when an NTP write
/// fails so the monotonic anchor takes over until a later sync.
static RTC_USABLE: AtomicBool = AtomicBool::new(false);

fn set_state(state: u8) {
    STATE.store(state, Ordering::Release);
}

/// Current time-source state (`NTP_OFFLINE` / `NTP_SYNCING` /
/// `NTP_SYNCED` / `NTP_RTC`).
pub fn state() -> u8 {
    STATE.load(Ordering::Acquire)
}

/// Seed the clock from the RTC (boot, CPU0, before the NTP
/// task/service). A valid, recent-enough reading marks the RTC
/// as the trusted source and publishes the anchor in state
/// `NTP_RTC`; any failure leaves the RTC unusable and
/// `NTP_OFFLINE` so the NTP task owns sync from there.
pub fn init() {
    RTC_USABLE.store(false, Ordering::Release);
    if let Err(e) = rtc::init() {
        crate::dlog!("[RTC] init failed: {:?}", e);
        set_state(NTP_OFFLINE);
        crate::dlog!("[RTC] no valid time; waiting for NTP");
        return;
    }
    let reading = match rtc::read_time() {
        Ok(reading) => reading,
        Err(e) => {
            crate::dlog!("[RTC] boot read failed: {:?}", e);
            set_state(NTP_OFFLINE);
            crate::dlog!("[RTC] no valid time; waiting for NTP");
            return;
        }
    };
    if !reading.is_valid() {
        crate::dlog!(
            "[RTC] boot time invalid (os={} valid={})",
            reading.oscillator_stopped,
            reading.datetime.is_valid()
        );
        set_state(NTP_OFFLINE);
        crate::dlog!("[RTC] no valid time; waiting for NTP");
        return;
    }
    match reading.datetime.to_unix_seconds() {
        Some(unix) if (RTC_MIN_UNIX..=u64::from(u32::MAX)).contains(&unix) => {
            let dt = reading.datetime;
            publish_anchor(unix as u32);
            RTC_USABLE.store(true, Ordering::Release);
            set_state(NTP_RTC);
            crate::dlog!(
                "[RTC] boot {:04}-{:02}-{:02} {:02}:{:02}:{:02}Z unix={}",
                dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second, unix
            );
        }
        Some(unix) => {
            crate::dlog!("[RTC] boot time out of range unix={}", unix);
            set_state(NTP_OFFLINE);
            crate::dlog!("[RTC] no valid time; waiting for NTP");
        }
        None => {
            crate::dlog!(
                "[RTC] boot time invalid (os={} valid={})",
                reading.oscillator_stopped,
                reading.datetime.is_valid()
            );
            set_state(NTP_OFFLINE);
            crate::dlog!("[RTC] no valid time; waiting for NTP");
        }
    }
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

/// One validated RTC poll: UTC unix seconds when the oscillator is
/// running and the calendar/range checks pass.
fn read_rtc_unix() -> Option<u32> {
    let reading = rtc::read_time().ok()?;
    if !reading.is_valid() {
        return None;
    }
    let unix = reading.datetime.to_unix_seconds()?;
    if (RTC_MIN_UNIX..=u64::from(u32::MAX)).contains(&unix) {
        Some(unix as u32)
    } else {
        None
    }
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

// --- main-loop publish (RTC polled at 10 Hz, pack cached) ---

static LAST_PACK: AtomicU32 = AtomicU32::new(0);
static LAST_POLL_MS: AtomicU32 = AtomicU32::new(0);
static LAST_STATE: AtomicU8 = AtomicU8::new(NTP_OFFLINE);
static LAST_RTC_WARN_MS: AtomicU32 = AtomicU32::new(0);

/// Publish the current clock pack (main loop, every iteration).
/// While the time state is valid, polls the RTC at `RTC_POLL_MS`
/// and displays its UTC; RTC failures fall back to the monotonic
/// anchor. Recomputes immediately on state change and only writes
/// the model when the pack changed.
pub fn service(handle: &MonitorHandle) {
    let st = state();
    let now_ms = Instant::now().as_millis() as u32;
    let state_changed = st != LAST_STATE.load(Ordering::Relaxed);
    if !state_changed
        && now_ms.wrapping_sub(LAST_POLL_MS.load(Ordering::Relaxed)) < RTC_POLL_MS
    {
        return;
    }
    LAST_POLL_MS.store(now_ms, Ordering::Relaxed);
    LAST_STATE.store(st, Ordering::Relaxed);
    let pack = if st == NTP_SYNCED || st == NTP_RTC {
        let rtc_unix = if RTC_USABLE.load(Ordering::Acquire) {
            match read_rtc_unix() {
                Some(unix) => Some(u64::from(unix)),
                None => {
                    let last = LAST_RTC_WARN_MS.load(Ordering::Relaxed);
                    if last == 0 || now_ms.wrapping_sub(last) >= RTC_WARN_INTERVAL_MS {
                        LAST_RTC_WARN_MS.store(
                            if now_ms == 0 { 1 } else { now_ms },
                            Ordering::Relaxed,
                        );
                        crate::dlog!(
                            "[WARN][{}] RTC read failed; using anchor time",
                            module_path!()
                        );
                    }
                    None
                }
            }
        } else {
            None
        };
        match rtc_unix.or_else(now_unix) {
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
            // Keep showing valid time across link loss
            // (RTC-seeded `NTP_RTC` included); only a clock
            // with no valid time yet reports OFFLINE here.
            if read_anchor().is_none() {
                set_state(NTP_OFFLINE);
            }
            Timer::after(LINK_DOWN_INTERVAL).await;
            continue;
        }
        if read_anchor().is_none() {
            set_state(NTP_SYNCING);
        }
        match sync_once(stack, &mut buffers).await {
            Some(unix) => {
                publish_anchor(unix);
                crate::dlog!("[NTP] synced unix={}", unix);
                // Write UTC back to the RTC; it becomes the
                // steady-state clock source, so a write failure
                // marks the RTC unusable and lets service fall
                // back to the NTP anchor until a later sync.
                match rtc::DateTime::from_unix_seconds(u64::from(unix)) {
                    Some(dt) => match rtc::write_time(dt) {
                        Ok(()) => {
                            RTC_USABLE.store(true, Ordering::Release);
                            crate::dlog!(
                                "[RTC] set {:04}-{:02}-{:02} {:02}:{:02}:{:02}Z unix={}",
                                dt.year, dt.month, dt.day, dt.hour, dt.minute, dt.second, unix
                            );
                        }
                        Err(e) => {
                            RTC_USABLE.store(false, Ordering::Release);
                            crate::dlog!(
                                "[WARN][{}] RTC write failed: {:?}",
                                module_path!(),
                                e
                            );
                        }
                    },
                    None => {
                        RTC_USABLE.store(false, Ordering::Release);
                        crate::dlog!(
                            "[WARN][{}] RTC write failed: {:?}",
                            module_path!(),
                            rtc::RtcError::InvalidDateTime
                        );
                    }
                }
                set_state(NTP_SYNCED);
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
