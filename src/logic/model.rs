//! Lean scalar model for the two-page home UI: a function list
//! (page 0) and the resource monitor page (page 1), both painted by
//! one paint-only component from scalar props. The firmware main
//! loop publishes a fresh [`MonitorSnapshot`] about once per second
//! through [`MonitorHandle::update`]; taps move between pages.

/// One sampled instant of board metrics, published by the firmware
/// main loop once per second (no sampler task).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MonitorSnapshot {
    pub cpu0_pct: u8,
    pub cpu1_pct: u8,
    pub heap_used_kib: u32,
    pub heap_total_kib: u32,
    /// Managed internal SRAM in tenths of KiB, summed from direct
    /// measurements only: linked non-heap footprint (linker-symbol
    /// span minus the BSS heap arena inside it) plus internal-heap
    /// used. No fixed physical total is involved.
    pub sram_used_kib10: u32,
    /// Peak managed SRAM since boot (same composition as
    /// `sram_used_kib10`), in tenths of KiB. Its heap part is the
    /// highest internal-heap used sample at main-loop points.
    pub sram_max_kib10: u32,
    /// Managed capacity in tenths of KiB: non-heap linked span
    /// plus internal-heap capacity from allocator region stats.
    pub sram_total_kib10: u32,
    /// Linked non-heap footprint above, in tenths of KiB: the
    /// static/stack part of managed SRAM and the main candidate
    /// for moving to PSRAM or shrinking.
    pub sram_nonheap_kib10: u32,
    /// Internal-heap free bytes right now, summed from allocator
    /// region-stats free counters, in tenths of KiB.
    pub sram_free_kib10: u32,
    /// CPU0 stack bytes ever touched (boot watermark scan),
    /// in tenths of KiB.
    pub stack0_used_kib10: u32,
    /// Painted CPU0 stack span from linker symbols, tenths KiB.
    pub stack0_cap_kib10: u32,
    /// CPU1 flush-worker stack bytes ever touched (watermark
    /// scan), in tenths of KiB.
    pub stack1_used_kib10: u32,
    /// CPU1 flush-worker stack capacity, tenths of KiB.
    pub stack1_cap_kib10: u32,
    pub psram_used_kib: u32,
    pub psram_total_kib: u32,
    pub flash_used_kib: u32,
    pub flash_total_kib: u32,
    pub sd_present: bool,
    pub sd_total_mib: u32,
    pub sd_free_mib: u32,
    pub sd_free_known: bool,
    pub battery_mv: u16,
    pub battery_pct: u8,
    /// 0 = none/unknown, 1 = discharging, 2 = charging, 3 = full.
    pub battery_state: u8,
    pub uptime_s: u32,
}

/// Page route indices. The function list is the boot page; every
/// page's tap/back path returns to it.
pub const PAGE_LIST: u8 = 0;
pub const PAGE_MONITOR: u8 = 1;
pub const PAGE_SD: u8 = 2;
pub const PAGE_TEXT: u8 = 3;
pub const PAGE_MP3: u8 = 4;
pub const PAGE_AUDIO: u8 = 5;
pub const PAGE_FX: u8 = 6;
pub const PAGE_WIFI: u8 = 7;
pub const PAGE_PERF: u8 = 8;
pub const PAGE_SCREEN_TEST: u8 = 9;
pub const PAGE_BATTERY: u8 = 10;
pub const PAGE_SYSTEM: u8 = 11;
/// Doro desk-clock home page (boot page; 0..=11 unchanged).
pub const PAGE_CLOCK: u8 = 12;
/// Bluetooth LE scan/connect page (list row 9 tap).
pub const PAGE_BLE: u8 = 13;
/// Microphone record/save/play test page (list row 10 tap).
pub const PAGE_MIC: u8 = 14;

/// Clock time-source states packed into `clock_ui` bits 29..31:
/// 0 = offline (no valid time), 1 = syncing, 2 = NTP synced,
/// 3 = RTC seeded (valid RTC time, NTP sync pending).
pub const NTP_OFFLINE: u8 = 0;
pub const NTP_SYNCING: u8 = 1;
pub const NTP_SYNCED: u8 = 2;
pub const NTP_RTC: u8 = 3;

/// Doro actions queued by the UI (`queue_doro_action`) and
/// consumed by the Doro runtime (`take_doro_action`).
pub const DORO_ACT_NONE: u32 = 0;
pub const DORO_ACT_TAP: u32 = 1;

/// Packed `clock_ui` layout: bits 0..5 hour, 5..11 minute,
/// 11..17 second, 17..21 month (1..12), 21..26 day (1..31),
/// 26..29 weekday (0=SUN..6=SAT), 29..31 NTP state.
pub fn clock_ui_pack(hour: u8, minute: u8, second: u8, month: u8, day: u8, weekday: u8, ntp: u8) -> u32 {
    (u32::from(hour & 0x1f))
        | (u32::from(minute & 0x3f) << 5)
        | (u32::from(second & 0x3f) << 11)
        | (u32::from(month & 0x0f) << 17)
        | (u32::from(day & 0x1f) << 21)
        | (u32::from(weekday & 0x07) << 26)
        | (u32::from(ntp & 0x03) << 29)
}

pub fn clock_ui_hour(v: u32) -> u8 { (v & 0x1f) as u8 }
pub fn clock_ui_minute(v: u32) -> u8 { ((v >> 5) & 0x3f) as u8 }
pub fn clock_ui_second(v: u32) -> u8 { ((v >> 11) & 0x3f) as u8 }
pub fn clock_ui_month(v: u32) -> u8 { ((v >> 17) & 0x0f) as u8 }
pub fn clock_ui_day(v: u32) -> u8 { ((v >> 21) & 0x1f) as u8 }
pub fn clock_ui_weekday(v: u32) -> u8 { ((v >> 26) & 0x07) as u8 }
pub fn clock_ui_ntp(v: u32) -> u8 { ((v >> 29) & 0x03) as u8 }

/// Packed `doro_ui` layout: bit 0 focus, bit 1 poke (poke clip
/// active), bits 2..5 bubble index (0..4), bits 5..9 frame index
/// (0..7), bits 9..15 signed y offset encoded `(y+32)&0x3f`
/// (y clamped to -32..=31).
pub fn doro_ui_pack(focus: bool, poke: bool, bubble: u8, frame: u8, y_off: i32) -> u32 {
    let y = y_off.clamp(-32, 31);
    u32::from(focus)
        | (u32::from(poke) << 1)
        | (u32::from(bubble & 0x07) << 2)
        | (u32::from(frame & 0x0f) << 5)
        | (((y + 32) as u32 & 0x3f) << 9)
}

pub fn doro_ui_focus(v: u32) -> bool { v & 0x01 != 0 }
pub fn doro_ui_poke(v: u32) -> bool { v & 0x02 != 0 }
pub fn doro_ui_bubble(v: u32) -> u8 { ((v >> 2) & 0x07) as u8 }
pub fn doro_ui_frame(v: u32) -> u8 { ((v >> 5) & 0x0f) as u8 }
pub fn doro_ui_yoff(v: u32) -> i32 { ((v >> 9) & 0x3f) as i32 - 32 }

/// Screen-test sub-page modes (`MonitorModel::screen_mode`).
pub const SCREEN_MODE_MENU: u8 = 0;
pub const SCREEN_MODE_DEAD_PIXEL: u8 = 1;
pub const SCREEN_MODE_TOUCH: u8 = 2;
pub const SCREEN_MODE_BACKLIGHT: u8 = 3;

/// Dead-pixel colour cycle length (index wraps in model/UI palette).
pub const DEAD_PIXEL_COLOR_COUNT: u8 = 8;

/// Backlight slider geometry and range (surface px; 5 % steps,
/// 5 % minimum keeps the panel visible at the lowest setting).
pub const BACKLIGHT_TRACK_X0: i32 = 48;
pub const BACKLIGHT_TRACK_X1: i32 = 312;
pub const BACKLIGHT_MIN_PCT: u8 = 5;
pub const BACKLIGHT_MAX_PCT: u8 = 100;
pub const BACKLIGHT_STEP_PCT: u8 = 5;

/// Packed `MonitorModel::screen_ui` layout: bits 0..4 mode, 4..8
/// dead-pixel palette index, 8..16 backlight duty %, 16..32 touch
/// repaint revision (16-bit wrap, never 0 after a touch sample).
pub const SCREEN_UI_DEAD_SHIFT: u32 = 4;
pub const SCREEN_UI_LIGHT_SHIFT: u32 = 8;
pub const SCREEN_UI_REV_SHIFT: u32 = 16;

pub fn screen_ui_pack(mode: u8, dead_pixel: u8, backlight_pct: u8, touch_rev: u32) -> u32 {
    u32::from(mode & 0x0f)
        | (u32::from(dead_pixel & 0x0f) << SCREEN_UI_DEAD_SHIFT)
        | (u32::from(backlight_pct) << SCREEN_UI_LIGHT_SHIFT)
        | ((touch_rev & 0xffff) << SCREEN_UI_REV_SHIFT)
}

pub fn screen_ui_mode(v: u32) -> u8 {
    (v & 0x0f) as u8
}

pub fn screen_ui_dead_pixel(v: u32) -> u8 {
    ((v >> SCREEN_UI_DEAD_SHIFT) & 0x0f) as u8
}

pub fn screen_ui_backlight(v: u32) -> u8 {
    ((v >> SCREEN_UI_LIGHT_SHIFT) & 0xff) as u8
}

pub fn screen_ui_touch_rev(v: u32) -> u32 {
    (v >> SCREEN_UI_REV_SHIFT) & 0xffff
}

/// FX slider track span (surface px; narrower than the gain
/// slider so rows stay inside the top-row chord).
pub const FX_TRACK_X0: i32 = 56;
pub const FX_TRACK_X1: i32 = 304;

/// Shelf add-factors x32768 for -12.0..+12.0 dB in 0.5 dB steps:
/// `(10^(db/20) - 1) * 32768` (bass and treble share the table).
pub const SHELF_ADD_Q15: [i32; 49] = [
    -24537, -24049, -23533, -22985, -22406, -21792,
    -21141, -20453, -19723, -18950, -18131, -17264,
    -16345, -15372, -14341, -13249, -12093, -10868,
    -9570, -8195, -6739, -5197, -3563, -1833,
    0, 1942, 3998, 6177, 8484, 10929,
    13518, 16261, 19166, 22243, 25503, 28955,
    32613, 36487, 40590, 44937, 49541, 54419,
    59585, 65057, 70854, 76993, 83497, 90386,
    97684,
];

/// Shelf add-factor (Q15) for a `*_db_x10` value (index clamped).
pub fn shelf_add_q15_of(db_x10: i32) -> i32 {
    let idx = ((db_x10 + 120) / 5).clamp(0, 48) as usize;
    SHELF_ADD_Q15[idx]
}

/// FX slider index 0..=48 from a surface-absolute x.
fn fx_idx_from_x(x: i32) -> i32 {
    let span = FX_TRACK_X1 - FX_TRACK_X0;
    let rel = (x - FX_TRACK_X0).clamp(0, span);
    (rel * 48 + span / 2) / span
}

/// Digital output gain range in 0.1 dB units (slider, 0.5 dB steps).
pub const GAIN_DB_X10_MIN: i32 = -300;
pub const GAIN_DB_X10_MAX: i32 = 0;
/// Slider track x span (surface px; widget left inset is 0, so
/// surface x == paint-local x). Paint and `set_gain_from_x` share it.
pub const AUDIO_TRACK_X0: i32 = 40;
pub const AUDIO_TRACK_X1: i32 = 320;

/// Gain factors x32768 for -30.0..0.0 dB in 0.5 dB steps.
pub const GAIN_Q15: [i32; 61] = [
    1036, 1098, 1163, 1232, 1305, 1382, 1464, 1550, 1642, 1740, 1843, 1952,
    2068, 2190, 2320, 2457, 2603, 2757, 2920, 3093, 3277, 3471, 3677, 3894,
    4125, 4370, 4629, 4903, 5193, 5501, 5827, 6172, 6538, 6925, 7336, 7771,
    8231, 8719, 9235, 9783, 10362, 10976, 11627, 12315, 13045, 13818, 14637, 15504,
    16423, 17396, 18427, 19519, 20675, 21900, 23198, 24573, 26029, 27571, 29205, 30935,
    32768,
];

/// Q15 gain factor for a `gain_db_x10` value (index clamped).
pub fn gain_q15_of(gain_db_x10: i32) -> i32 {
    let idx = ((gain_db_x10 - GAIN_DB_X10_MIN) / 5).clamp(0, 60) as usize;
    GAIN_Q15[idx]
}

/// SD browser action codes queued by the UI (`queue_sd_action`)
/// and consumed by the main loop (`take_sd_action` -> `SdBrowser`).
pub const SD_ACT_NONE: u32 = 0;
pub const SD_ACT_MOUNT: u32 = 1;
pub const SD_ACT_ACTIVATE: u32 = 2;
pub const SD_ACT_BACK: u32 = 3;
pub const SD_ACT_TEXT_NEXT: u32 = 4;
pub const SD_ACT_TEXT_PREV: u32 = 5;
pub const SD_ACT_MP3_TOGGLE: u32 = 6;
pub const SD_ACT_MP3_STOP: u32 = 7;
pub const SD_ACT_LEAVE: u32 = 8;
pub const SD_ACT_AUDIO: u32 = 9;

/// WiFi debug actions queued by the UI (`queue_wifi_action`) and
/// consumed by the main loop (`take_wifi_action`).
pub const WIFI_ACT_NONE: u32 = 0;
pub const WIFI_ACT_START: u32 = 1;
pub const WIFI_ACT_STOP: u32 = 2;

/// BLE actions queued by the UI (`queue_ble_action`) and consumed
/// by the main loop (`take_ble_action`).
pub const BLE_ACT_NONE: u32 = 0;
pub const BLE_ACT_START: u32 = 1;
pub const BLE_ACT_STOP: u32 = 2;
pub const BLE_ACT_SCAN_ON: u32 = 3;
pub const BLE_ACT_SCAN_OFF: u32 = 4;
pub const BLE_ACT_CONNECT: u32 = 5;
pub const BLE_ACT_FORGET: u32 = 6;

/// Microphone test actions queued by the UI (`queue_mic_action`)
/// and consumed by `logic::mic::service` on the main loop.
pub const MIC_ACT_NONE: u32 = 0;
pub const MIC_ACT_RECORD: u32 = 1;
pub const MIC_ACT_PLAY: u32 = 2;
pub const MIC_ACT_STOP: u32 = 3;

/// Microphone test page states packed into `MonitorModel::mic_ui`.
pub const MIC_ST_IDLE: u8 = 0;
pub const MIC_ST_RECORDING: u8 = 1;
pub const MIC_ST_SAVING: u8 = 2;
pub const MIC_ST_SAVED: u8 = 3;
pub const MIC_ST_PLAYING: u8 = 4;
pub const MIC_ST_DONE: u8 = 5;
pub const MIC_ST_ERROR: u8 = 6;

/// Packed `mic_ui`: state bits 0..3, position ms bits 3..16
/// (0..=8191), total duration ms bits 16..29 (0..=8191).
pub fn mic_ui_pack(state: u8, pos_ms: u32, total_ms: u32) -> u32 {
    u32::from(state & 0x07)
        | ((pos_ms & 0x1fff) << 3)
        | ((total_ms & 0x1fff) << 16)
}

pub fn mic_ui_state(v: u32) -> u8 {
    (v & 0x07) as u8
}

pub fn mic_ui_pos_ms(v: u32) -> u32 {
    (v >> 3) & 0x1fff
}

pub fn mic_ui_total_ms(v: u32) -> u32 {
    (v >> 16) & 0x1fff
}

/// SD list geometry: row pitch and viewport height (px).
pub const SD_ROW_H: i32 = 44;
pub const SD_VIEW_H: i32 = 264;
/// Tap-feedback hold time (ms) before a pressed SD row activates.
pub const SD_PRESS_MS: i32 = 180;

/// Battery charge states carried by `MonitorSnapshot::battery_state`.
pub const BATTERY_STATE_NONE: u8 = 0;
pub const BATTERY_STATE_DISCHARGING: u8 = 1;
pub const BATTERY_STATE_CHARGING: u8 = 2;
pub const BATTERY_STATE_FULL: u8 = 3;

/// Function-list geometry shared by paint and gesture handling:
/// row pitch, viewport height, and item count. Max scroll keeps
/// the last row bottom flush with the viewport bottom.
pub const LIST_ROW_H: u32 = 60;
pub const LIST_VIEWPORT_H: u32 = 240;
pub const LIST_ITEM_COUNT: u32 = 11;
pub const LIST_MAX_SCROLL: u32 = LIST_ITEM_COUNT * LIST_ROW_H - LIST_VIEWPORT_H;

/// Rubber-band overscroll cap (px) past either bound while
/// dragging; resistance grows with overscroll and release springs
/// back (phone-style). The observed `list_scroll` may go negative
/// or past [`LIST_MAX_SCROLL`] by up to this much.
pub const LIST_OVERSCROLL_MAX: i32 = 84;
/// Fling tuning (px/s): release velocity clamp, minimum velocity
/// that counts as a fling, and the velocity below which decaying
/// momentum stops.
const FLING_MAX_VELOCITY: i32 = 2600;
const FLING_MIN_VELOCITY: i32 = 45;
const FLING_STOP_VELOCITY: i32 = 14;
/// Sentinel for "no drag in progress" in `drag_last_y`.
const DRAG_NO_Y: i32 = i32::MIN;

#[mirui::prelude::model]
pub struct MonitorModel {
    #[observe]
    pub page: u8,
    #[observe]
    pub cpu0_pct: u8,
    #[observe]
    pub cpu1_pct: u8,
    #[observe]
    pub heap_used_kib: u32,
    #[observe]
    pub heap_total_kib: u32,
    #[observe]
    pub sram_total_kib10: u32,
    #[observe]
    pub sram_used_kib10: u32,
    #[observe]
    pub sram_max_kib10: u32,
    #[observe]
    pub sram_nonheap_kib10: u32,
    #[observe]
    pub sram_free_kib10: u32,
    #[observe]
    pub stack0_used_kib10: u32,
    #[observe]
    pub stack0_cap_kib10: u32,
    #[observe]
    pub stack1_used_kib10: u32,
    #[observe]
    pub stack1_cap_kib10: u32,
    #[observe]
    pub psram_used_kib: u32,
    #[observe]
    pub psram_total_kib: u32,
    #[observe]
    pub flash_used_kib: u32,
    #[observe]
    pub flash_total_kib: u32,
    #[observe]
    pub sd_present: bool,
    #[observe]
    pub sd_total_mib: u32,
    #[observe]
    pub sd_free_mib: u32,
    #[observe]
    pub sd_free_known: bool,
    #[observe]
    pub battery_mv: u16,
    #[observe]
    pub battery_pct: u8,
    #[observe]
    pub battery_state: u8,
    #[observe]
    pub uptime_s: u32,
    #[observe]
    pub list_scroll: i32,
    /// Fling momentum (px/s, signed like `list_scroll`): set by
    /// `end_drag`, decayed by `tick_scroll`. Inert for paint.
    #[observe]
    pub scroll_velocity: i32,
    /// Sub-pixel remainder (milli-px) of the fling/spring integrator.
    #[observe]
    pub scroll_frac_milli: i32,
    /// Last absolute finger y of the active drag (surface px), or
    /// [`DRAG_NO_Y`] when idle. `DragMove` payloads carry cumulative
    /// displacement from the drag start, so deltas are computed
    /// against this stored baseline.
    #[observe]
    pub drag_last_y: i32,
    #[observe]
    pub sd_scroll: i32,
    #[observe]
    pub sd_action: u32,
    #[observe]
    pub sd_action_idx: u32,
    #[observe]
    pub sd_count: u32,
    #[observe]
    pub text_offset: u32,
    #[observe]
    pub text_size: u32,
    #[observe]
    pub mp3_state: u8,
    #[observe]
    pub mp3_pos_s: u32,
    #[observe]
    pub mp3_rate: u32,
    #[observe]
    pub mp3_frames: u32,
    #[observe]
    pub mp3_total_s: u32,
    #[observe]
    pub gain_db_x10: i32,
    #[observe]
    pub bass_db_x10: i32,
    #[observe]
    pub treble_db_x10: i32,
    #[observe]
    pub limit_db_x10: i32,
    /// Channel select: 0 = L, 1 = MIX (L+R)/2, 2 = R.
    #[observe]
    pub chan_mode: u8,
    #[observe]
    pub muted: bool,
    /// WiFi connection state (`drivers::wifi::WIFI_ST_*`), mirrored
    /// from the driver by the main loop; inert while off-page.
    #[observe]
    pub wifi_state: u8,
    /// Primary portal IPv4 packed (a<<24|b<<16|c<<8|d), 0 = none.
    #[observe]
    pub wifi_ip: u32,
    /// File-manager access token (6 digits), 0 = WiFi not started.
    #[observe]
    pub wifi_token: u32,
    #[observe]
    pub wifi_action: u32,
    /// BLE state (`drivers::ble::BLE_ST_*`), mirrored by main loop.
    #[observe]
    pub ble_state: u8,
    /// Queued BLE action (`BLE_ACT_*`) and target peer index.
    #[observe]
    pub ble_action: u32,
    #[observe]
    pub ble_action_idx: u32,
    /// Discovered peer count mirrored by main loop.
    #[observe]
    pub ble_count: u32,
    /// Active peer: 0xFF = none, 0xFE = saved device, else peer idx.
    #[observe]
    pub ble_sel: u32,
    /// Saved-device presence mirrored by main loop (repaint trigger;
    /// the name/MAC are copied from the driver mirror in paint).
    #[observe]
    pub ble_saved: u8,
    /// Last absolute finger y of the SD-list drag (surface px);
    /// set by `begin_sd_drag`, consumed by `sd_drag_to`. Also
    /// reused as the text-page swipe baseline (DragStart/DragEnd).
    #[observe]
    pub sd_drag_last_y: i32,
    /// SD-list fling momentum (px/s) and sub-pixel remainder;
    /// mirror of the function-list physics fields.
    #[observe]
    pub sd_scroll_velocity: i32,
    #[observe]
    pub sd_scroll_frac_milli: i32,
    /// SD row showing touch feedback (-1 = none); painted inverted
    /// by HomeSd, cleared on expiry in `tick_sd_press`.
    #[observe]
    pub sd_pressed: i32,
    #[observe]
    pub sd_press_target: u8,
    #[observe]
    pub sd_press_ms_left: i32,
    /// PERF TEST page: looping sweep permille (0..=999,
    /// main-loop driven), window-normalized FPS / frame delay
    /// (0.1 ms), and form select (false = bar, true = ring).
    /// All UI-owned: `update` never overwrites them.
    #[observe]
    pub perf_anim: u32,
    #[observe]
    pub perf_fps: u32,
    #[observe]
    pub perf_ms10: u32,
    #[observe]
    pub perf_ring: bool,
    /// SCREEN TEST page packed state (see `screen_ui_pack`): mode,
    /// dead-pixel palette index, backlight PWM duty and touch repaint
    /// revision. One observed field keeps reactive bindings minimal.
    #[observe]
    pub screen_ui: u32,
    /// CLOCK page packed state/time (see `clock_ui_pack`):
    /// local HH:MM:SS, date and NTP state, published by the time
    /// service; `update` never overwrites it.
    #[observe]
    pub clock_ui: u32,
    /// Doro animation state (see `doro_ui_pack`): focus/poke,
    /// bubble and frame indices, y offset. Published by the Doro
    /// runtime; `update` never overwrites it.
    #[observe]
    pub doro_ui: u32,
    /// Queued Doro action (`DORO_ACT_*`); consumed and cleared by
    /// `MonitorHandle::take_doro_action`.
    #[observe]
    pub doro_action: u32,
    /// MIC TEST page packed state (see `mic_ui_pack`): state,
    /// position ms and total ms. Published by `logic::mic`.
    #[observe]
    pub mic_ui: u32,
    /// Queued mic action (`MIC_ACT_*`); consumed and cleared by
    /// `MonitorHandle::take_mic_action`.
    #[observe]
    pub mic_action: u32,
}

impl MonitorModel {
    /// Build the initial model value from a snapshot (plain
    /// constructor, not a model proxy). Boots into the Doro desk
    /// clock; swipe right (or the list header pill) navigates
    /// between the clock and the function list.
    pub fn from_snapshot(s: &MonitorSnapshot) -> Self {
        Self {
            page: PAGE_CLOCK,
            cpu0_pct: s.cpu0_pct,
            cpu1_pct: s.cpu1_pct,
            heap_used_kib: s.heap_used_kib,
            heap_total_kib: s.heap_total_kib,
            sram_used_kib10: s.sram_used_kib10,
            sram_max_kib10: s.sram_max_kib10,
            sram_total_kib10: s.sram_total_kib10,
            sram_nonheap_kib10: s.sram_nonheap_kib10,
            sram_free_kib10: s.sram_free_kib10,
            stack0_used_kib10: s.stack0_used_kib10,
            stack0_cap_kib10: s.stack0_cap_kib10,
            stack1_used_kib10: s.stack1_used_kib10,
            stack1_cap_kib10: s.stack1_cap_kib10,
            psram_used_kib: s.psram_used_kib,
            psram_total_kib: s.psram_total_kib,
            flash_used_kib: s.flash_used_kib,
            flash_total_kib: s.flash_total_kib,
            sd_present: s.sd_present,
            sd_total_mib: s.sd_total_mib,
            sd_free_mib: s.sd_free_mib,
            sd_free_known: s.sd_free_known,
            battery_mv: s.battery_mv,
            battery_pct: s.battery_pct,
            battery_state: s.battery_state,
            uptime_s: s.uptime_s,
            list_scroll: 0,
            scroll_velocity: 0,
            scroll_frac_milli: 0,
            drag_last_y: DRAG_NO_Y,
            sd_scroll: 0,
            sd_action: 0,
            sd_action_idx: 0,
            sd_count: 0,
            text_offset: 0,
            text_size: 0,
            mp3_state: 0,
            mp3_pos_s: 0,
            mp3_rate: 0,
            mp3_frames: 0,
            mp3_total_s: 0,
            gain_db_x10: 0,
            bass_db_x10: 0,
            treble_db_x10: 0,
            limit_db_x10: -60,
            chan_mode: 1,
            muted: false,
            sd_drag_last_y: 0,
            sd_scroll_velocity: 0,
            sd_scroll_frac_milli: 0,
            sd_pressed: -1,
            sd_press_target: PAGE_SD,
            sd_press_ms_left: 0,
            wifi_state: 0,
            wifi_ip: 0,
            wifi_token: 0,
            wifi_action: 0,
            ble_state: 0,
            ble_action: 0,
            ble_action_idx: 0,
            ble_count: 0,
            ble_sel: 0xFF,
            ble_saved: 0,
            perf_anim: 0,
            perf_fps: 0,
            perf_ms10: 0,
            perf_ring: false,
            screen_ui: screen_ui_pack(SCREEN_MODE_MENU, 0, BACKLIGHT_MAX_PCT, 0),
            clock_ui: clock_ui_pack(0, 0, 0, 0, 0, 0, NTP_OFFLINE),
            doro_ui: doro_ui_pack(false, false, 0, 0, 0),
            doro_action: DORO_ACT_NONE,
            mic_ui: mic_ui_pack(MIC_ST_IDLE, 0, 0),
            mic_action: MIC_ACT_NONE,
        }
    }
}

#[mirui::prelude::model]
impl MonitorModel {
    /// Publish a fresh snapshot (metric fields only; page is driven
    /// by taps).
    pub fn update(&mut self, s: &MonitorSnapshot) {
        self.cpu0_pct = s.cpu0_pct;
        self.cpu1_pct = s.cpu1_pct;
        self.heap_used_kib = s.heap_used_kib;
        self.heap_total_kib = s.heap_total_kib;
        self.sram_used_kib10 = s.sram_used_kib10;
        self.sram_max_kib10 = s.sram_max_kib10;
        self.sram_total_kib10 = s.sram_total_kib10;
        self.sram_nonheap_kib10 = s.sram_nonheap_kib10;
        self.sram_free_kib10 = s.sram_free_kib10;
        self.stack0_used_kib10 = s.stack0_used_kib10;
        self.stack0_cap_kib10 = s.stack0_cap_kib10;
        self.stack1_used_kib10 = s.stack1_used_kib10;
        self.stack1_cap_kib10 = s.stack1_cap_kib10;
        self.psram_used_kib = s.psram_used_kib;
        self.psram_total_kib = s.psram_total_kib;
        self.flash_used_kib = s.flash_used_kib;
        self.flash_total_kib = s.flash_total_kib;
        self.sd_present = s.sd_present;
        self.sd_total_mib = s.sd_total_mib;
        self.sd_free_mib = s.sd_free_mib;
        self.sd_free_known = s.sd_free_known;
        self.battery_mv = s.battery_mv;
        self.battery_pct = s.battery_pct;
        self.battery_state = s.battery_state;
        self.uptime_s = s.uptime_s;
    }

    /// Open the resource monitor page (list row 0 tap).
    pub fn goto_monitor(&mut self) {
        self.page = PAGE_MONITOR;
    }

    /// Return to the function list (any tap on the monitor page).
    pub fn goto_list(&mut self) {
        self.page = PAGE_LIST;
    }

    /// Open the Doro desk clock (boot page; list header tap /
    /// swipe-left from the function list).
    pub fn goto_clock(&mut self) {
        self.page = PAGE_CLOCK;
    }

    /// Publish packed clock state (`clock_ui_pack`; time service).
    pub fn set_clock_ui(&mut self, v: u32) {
        self.clock_ui = v;
    }

    /// Publish packed Doro animation state (`doro_ui_pack`).
    pub fn set_doro_ui(&mut self, v: u32) {
        self.doro_ui = v;
    }

    /// Queue one Doro action (`DORO_ACT_*`) for the Doro runtime.
    pub fn queue_doro_action(&mut self, act: u32) {
        self.doro_action = act;
    }

    /// Open the SD file-list page.
    pub fn goto_sd(&mut self) {
        self.page = PAGE_SD;
    }

    /// Open the text viewer page.
    pub fn goto_text(&mut self) {
        self.page = PAGE_TEXT;
    }

    /// Open the MP3 page.
    pub fn goto_mp3(&mut self) {
        self.page = PAGE_MP3;
    }

    /// Open the sound (gain) page.
    pub fn goto_audio(&mut self) {
        self.page = PAGE_AUDIO;
    }

    /// Set digital gain from a surface-absolute slider x
    /// (0.5 dB steps, clamped to the track span).
    pub fn set_gain_from_x(&mut self, x: i32) {
        let span = AUDIO_TRACK_X1 - AUDIO_TRACK_X0;
        let rel = (x - AUDIO_TRACK_X0).clamp(0, span);
        let idx = (rel * 60 + span / 2) / span;
        self.gain_db_x10 = GAIN_DB_X10_MIN + idx * 5;
    }

    /// Step digital gain by `delta_x10` (0.1 dB units), clamped.
    pub fn adjust_gain(&mut self, delta_x10: i32) {
        self.gain_db_x10 =
            (self.gain_db_x10 + delta_x10).clamp(GAIN_DB_X10_MIN, GAIN_DB_X10_MAX);
    }

    /// Open the AUDIO FX page.
    pub fn goto_fx(&mut self) {
        self.page = PAGE_FX;
    }

    /// Open the WiFi debug page (list row 6 tap).
    pub fn goto_wifi(&mut self) {
        self.page = PAGE_WIFI;
    }

    /// Open the BLE page (list row 9 tap).
    pub fn goto_ble(&mut self) {
        self.page = PAGE_BLE;
    }

    /// Open the MIC TEST page (list row 10 tap).
    pub fn goto_mic(&mut self) {
        self.page = PAGE_MIC;
    }

    /// Queue one mic test action (`MIC_ACT_*`) for `logic::mic`.
    pub fn queue_mic_action(&mut self, act: u32) {
        self.mic_action = act;
    }

    /// Publish packed mic test state (`mic_ui_pack`) from main loop.
    pub fn set_mic_ui(&mut self, v: u32) {
        self.mic_ui = v;
    }

    /// Open the PERF TEST page (list row 8 tap).
    pub fn goto_perf(&mut self) {
        self.page = PAGE_PERF;
    }

    /// Open the BATTERY INFO page (list row 1 tap).
    pub fn goto_battery(&mut self) {
        self.page = PAGE_BATTERY;
    }

    /// Open the SYSTEM INFO page (list row 4 tap).
    pub fn goto_system(&mut self) {
        self.page = PAGE_SYSTEM;
    }

    /// Toggle bar/ring form on the PERF TEST page.
    pub fn toggle_perf_mode(&mut self) {
        self.perf_ring = !self.perf_ring;
    }

    /// Looping-sweep animation permille (0..=999), poked by the
    /// main loop every iteration while the perf page shows.
    pub fn set_perf_anim(&mut self, permille: u32) {
        self.perf_anim = permille.min(1000);
    }


    /// Window-normalized stats from the main loop (1 s window):
    /// frames per second and mean frame delay in 0.1 ms units.
    pub fn set_perf_stats(&mut self, fps: u32, ms10: u32) {
        self.perf_fps = fps;
        self.perf_ms10 = ms10;
    }

    /// Open the SCREEN TEST page (list row 3 tap), landing on its menu.
    pub fn goto_screen_test(&mut self) {
        self.page = PAGE_SCREEN_TEST;
        self.screen_ui = screen_ui_pack(
            SCREEN_MODE_MENU,
            screen_ui_dead_pixel(self.screen_ui),
            screen_ui_backlight(self.screen_ui),
            screen_ui_touch_rev(self.screen_ui),
        );
    }

    /// Return from a screen-test sub-page to its menu.
    pub fn goto_screen_menu(&mut self) {
        self.screen_ui = screen_ui_pack(
            SCREEN_MODE_MENU,
            screen_ui_dead_pixel(self.screen_ui),
            screen_ui_backlight(self.screen_ui),
            screen_ui_touch_rev(self.screen_ui),
        );
    }

    /// Enter one screen-test sub-page; dead-pixel starts at color 0,
    /// touch-test clears the touch revision.
    pub fn enter_screen_mode(&mut self, mode: u8) {
        let mode = mode.min(SCREEN_MODE_BACKLIGHT);
        let dead = if mode == SCREEN_MODE_DEAD_PIXEL {
            0
        } else {
            screen_ui_dead_pixel(self.screen_ui)
        };
        let rev = if mode == SCREEN_MODE_TOUCH {
            0
        } else {
            screen_ui_touch_rev(self.screen_ui)
        };
        self.screen_ui = screen_ui_pack(mode, dead, screen_ui_backlight(self.screen_ui), rev);
    }

    /// Advance the dead-pixel solid colour cycle.
    pub fn next_dead_pixel_color(&mut self) {
        let dead = (screen_ui_dead_pixel(self.screen_ui) + 1) % DEAD_PIXEL_COLOR_COUNT;
        self.screen_ui = screen_ui_pack(
            screen_ui_mode(self.screen_ui),
            dead,
            screen_ui_backlight(self.screen_ui),
            screen_ui_touch_rev(self.screen_ui),
        );
    }

    /// Set backlight duty from a surface-absolute slider x (5..100 %,
    /// 5 % steps, clamped; matches `BACKLIGHT_TRACK_*` in paint).
    pub fn set_backlight_from_x(&mut self, x: i32) {
        let span = BACKLIGHT_TRACK_X1 - BACKLIGHT_TRACK_X0;
        let rel = (x - BACKLIGHT_TRACK_X0).clamp(0, span);
        let steps = i32::from((BACKLIGHT_MAX_PCT - BACKLIGHT_MIN_PCT) / BACKLIGHT_STEP_PCT);
        let idx = (rel * steps + span / 2) / span;
        let pct = BACKLIGHT_MIN_PCT + idx as u8 * BACKLIGHT_STEP_PCT;
        self.screen_ui = screen_ui_pack(
            screen_ui_mode(self.screen_ui),
            screen_ui_dead_pixel(self.screen_ui),
            pct,
            screen_ui_touch_rev(self.screen_ui),
        );
    }

    /// Set backlight duty directly, quantized/clamped to 5..100 % (5 % steps).
    pub fn set_backlight_pct(&mut self, pct: u8) {
        let clamped = pct.clamp(BACKLIGHT_MIN_PCT, BACKLIGHT_MAX_PCT);
        let max_steps = (BACKLIGHT_MAX_PCT - BACKLIGHT_MIN_PCT) / BACKLIGHT_STEP_PCT;
        let steps = ((clamped - BACKLIGHT_MIN_PCT + BACKLIGHT_STEP_PCT / 2) / BACKLIGHT_STEP_PCT)
            .min(max_steps);
        let pct = BACKLIGHT_MIN_PCT + steps * BACKLIGHT_STEP_PCT;
        self.screen_ui = screen_ui_pack(
            screen_ui_mode(self.screen_ui),
            screen_ui_dead_pixel(self.screen_ui),
            pct,
            screen_ui_touch_rev(self.screen_ui),
        );
    }

    /// Bump the touch-test revision so the screen-test view repaints
    /// (touch coordinates live in the UI module's CPU0-only state).
    pub fn screen_touch_tick(&mut self) {
        let rev = (screen_ui_touch_rev(self.screen_ui) + 1) & 0xffff;
        let rev = if rev == 0 { 1 } else { rev };
        self.screen_ui = screen_ui_pack(
            screen_ui_mode(self.screen_ui),
            screen_ui_dead_pixel(self.screen_ui),
            screen_ui_backlight(self.screen_ui),
            rev,
        );
    }

    /// Queue one WiFi debug action (`WIFI_ACT_*`) for the main loop.
    pub fn queue_wifi_action(&mut self, act: u32) {
        self.wifi_action = act;
    }

    /// Mirror the driver connection state (main loop, on change).
    pub fn set_wifi_state(&mut self, state: u8) {
        self.wifi_state = state;
    }

    /// Mirror the portal address/token (main loop, on change).
    pub fn set_wifi_ip(&mut self, ip: u32) {
        self.wifi_ip = ip;
    }

    pub fn set_wifi_token(&mut self, token: u32) {
        self.wifi_token = token;
    }

    /// Queue one BLE action (`BLE_ACT_*`) for the main loop.
    pub fn queue_ble_action(&mut self, act: u32, idx: u32) {
        self.ble_action = act;
        self.ble_action_idx = idx;
    }

    /// Mirror the driver BLE state (main loop, on change).
    pub fn set_ble_state(&mut self, state: u8) {
        self.ble_state = state;
    }

    /// Mirror the discovered peer count (main loop, on change).
    pub fn set_ble_count(&mut self, count: u32) {
        self.ble_count = count;
    }

    /// Mirror the active peer selection (main loop, on change):
    /// 0xFF = none, 0xFE = saved device, else peer idx.
    pub fn set_ble_sel(&mut self, sel: u32) {
        self.ble_sel = sel;
    }

    /// Mirror the saved-device presence (main loop, on change).
    pub fn set_ble_saved(&mut self, present: u8) {
        self.ble_saved = present;
    }

    /// Set bass shelf from a slider x (-12..+12 dB, 0.5 steps).
    pub fn set_bass_from_x(&mut self, x: i32) {
        self.bass_db_x10 = -120 + fx_idx_from_x(x) * 5;
    }

    /// Set treble shelf from a slider x (-12..+12 dB, 0.5 steps).
    pub fn set_treble_from_x(&mut self, x: i32) {
        self.treble_db_x10 = -120 + fx_idx_from_x(x) * 5;
    }

    /// Set limiter ceiling from a slider x (-24..0 dB, 0.5 steps).
    pub fn set_limit_from_x(&mut self, x: i32) {
        self.limit_db_x10 = -240 + fx_idx_from_x(x) * 5;
    }

    /// Channel select: 0 = L, 1 = MIX, 2 = R.
    pub fn set_chan_mode(&mut self, mode: u8) {
        self.chan_mode = mode.min(2);
    }

    /// Toggle mute.
    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
    }

    /// Queue one SD-browser action (`SD_ACT_*`) for the main loop.
    pub fn queue_sd_action(&mut self, act: u32, idx: u32) {
        self.sd_action = act;
        self.sd_action_idx = idx;
    }
    // NOTE: no `take_sd_action` model method — the #[model] macro
    // only supports unit-returning methods. `MonitorHandle::`
    // `take_sd_action` reads the two observed fields and clears
    // them via `queue_sd_action(SD_ACT_NONE, 0)`.

    /// Scroll the SD list by `dy` px, hard-clamped to
    /// `[0, sd_max_scroll()]`.
    pub fn sd_scroll_by(&mut self, dy: i32) {
        let max = self.sd_max_scroll();
        self.sd_scroll = self.sd_scroll.saturating_add(dy).clamp(0, max);
    }

    /// Max SD-list scroll (px): one trailing row of padding past
    /// the last row so it can always scroll clear of the viewport
    /// bottom edge (flush-bottom rows are untappable: finger slips
    /// past the 320 divider bound). Short lists that fit with a
    /// row to spare cannot scroll.
    fn sd_max_scroll(&self) -> i32 {
        let content = (self.sd_count as i32).saturating_mul(SD_ROW_H);
        if content <= SD_VIEW_H - SD_ROW_H {
            0
        } else {
            content - SD_VIEW_H + SD_ROW_H
        }
    }

    /// SD-list finger landed: cancel any running fling and store
    /// the absolute-y baseline. (Also the text-page swipe baseline.)
    pub fn begin_sd_drag(&mut self, y: i32) {
        self.sd_drag_last_y = y;
        self.sd_scroll_velocity = 0;
        self.sd_scroll_frac_milli = 0;
    }

    /// SD-list finger moved to absolute surface y: apply the
    /// per-event delta (baseline - y; finger up = positive scroll)
    /// through the same rubber-band damping as the function list.
    pub fn sd_drag_to(&mut self, y: i32) {
        if self.sd_drag_last_y == DRAG_NO_Y {
            self.sd_drag_last_y = y;
            return;
        }
        let delta = self.sd_drag_last_y - y;
        self.sd_drag_last_y = y;
        self.sd_scroll_velocity = 0;
        self.sd_scroll_frac_milli = 0;
        let max = self.sd_max_scroll();
        self.sd_scroll = dragged_position(self.sd_scroll, delta, max);
    }

    /// SD-list finger lifted with recognizer velocity `vy` (px/s,
    /// finger direction): start a fling, or stop dead when slow.
    pub fn end_sd_drag(&mut self, vy: i32) {
        self.sd_drag_last_y = DRAG_NO_Y;
        let v = (-vy).clamp(-FLING_MAX_VELOCITY, FLING_MAX_VELOCITY);
        self.sd_scroll_velocity = if v.abs() < FLING_MIN_VELOCITY { 0 } else { v };
    }

    /// SD-list gesture cancelled: drop momentum; overscroll
    /// springs back via `tick_sd_scroll`.
    pub fn cancel_sd_drag(&mut self) {
        self.sd_drag_last_y = DRAG_NO_Y;
        self.sd_scroll_velocity = 0;
    }

    /// Advance SD-list fling/spring physics by `dt_ms` (main loop,
    /// beside `tick_scroll`). Mirrors the function-list integrator.
    pub fn tick_sd_scroll(&mut self, dt_ms: u32) {
        if self.sd_drag_last_y != DRAG_NO_Y || dt_ms == 0 {
            return;
        }
        let dt = dt_ms as i32;
        let max = self.sd_max_scroll();
        let pos = self.sd_scroll;
        if pos < 0 || pos > max {
            let target = pos.clamp(0, max);
            let mut v = self.sd_scroll_velocity;
            v += (-256 * (pos - target) - 34 * v) * dt / 1000;
            self.sd_scroll_velocity = v;
            advance_milli(&mut self.sd_scroll, &mut self.sd_scroll_frac_milli, v * dt);
            if (self.sd_scroll - target).abs() <= 1 && v.abs() < 12 {
                self.sd_scroll = target;
                self.sd_scroll_velocity = 0;
                self.sd_scroll_frac_milli = 0;
            }
            return;
        }
        let mut v = self.sd_scroll_velocity;
        if v == 0 {
            return;
        }
        v -= v * 3 * dt / 1000;
        if v.abs() < FLING_STOP_VELOCITY {
            v = 0;
        }
        self.sd_scroll_velocity = v;
        advance_milli(&mut self.sd_scroll, &mut self.sd_scroll_frac_milli, v * dt);
        if self.sd_scroll < 0 {
            self.sd_scroll = 0;
            self.sd_scroll_frac_milli = 0;
            self.sd_scroll_velocity = 0;
        } else if self.sd_scroll > max {
            self.sd_scroll = max;
            self.sd_scroll_frac_milli = 0;
            self.sd_scroll_velocity = 0;
        }
    }

    /// SD row tapped: highlight it for `SD_PRESS_MS`, then
    /// activate from `tick_sd_press`.
    pub fn press_sd_row(&mut self, idx: i32, target_page: u8) {
        self.sd_pressed = idx;
        self.sd_press_target = target_page;
        self.sd_press_ms_left = SD_PRESS_MS;
    }

    /// Drop pending tap feedback (drag start).
    pub fn cancel_sd_press(&mut self) {
        self.sd_pressed = -1;
        self.sd_press_ms_left = 0;
    }

    /// Advance tap feedback; on expiry queue ACTIVATE and switch
    /// to the target page (DIR target PAGE_SD = stay). Dropped
    /// when the SD page was left meanwhile.
    pub fn tick_sd_press(&mut self, dt_ms: u32) {
        if self.sd_pressed < 0 || dt_ms == 0 {
            return;
        }
        self.sd_press_ms_left -= dt_ms as i32;
        if self.sd_press_ms_left > 0 {
            return;
        }
        let idx = self.sd_pressed as u32;
        let target = self.sd_press_target;
        self.sd_pressed = -1;
        self.sd_press_ms_left = 0;
        if self.page != PAGE_SD {
            return;
        }
        self.sd_action = SD_ACT_ACTIVATE;
        self.sd_action_idx = idx;
        if target != PAGE_SD {
            self.page = target;
        }
    }
    /// Set the SD list scroll position (hard-clamped as above).
    pub fn set_sd_scroll(&mut self, v: i32) {
        let max = self.sd_max_scroll();
        self.sd_scroll = v.clamp(0, max);
    }

    pub fn set_sd_count(&mut self, v: u32) {
        self.sd_count = v;
    }

    pub fn set_text_info(&mut self, offset: u32, size: u32) {
        self.text_offset = offset;
        self.text_size = size;
    }

    pub fn set_mp3_state(&mut self, v: u8) {
        self.mp3_state = v;
    }

    pub fn set_mp3_pos_s(&mut self, v: u32) {
        self.mp3_pos_s = v;
    }

    pub fn set_mp3_rate(&mut self, v: u32) {
        self.mp3_rate = v;
    }

    pub fn set_mp3_frames(&mut self, v: u32) {
        self.mp3_frames = v;
    }

    pub fn set_mp3_total_s(&mut self, v: u32) {
        self.mp3_total_s = v;
    }

    /// Finger landed: cancel any running fling and take the
    /// absolute-y baseline for delta computation.
    pub fn begin_drag(&mut self, y: i32) {
        self.drag_last_y = y;
        self.scroll_velocity = 0;
        self.scroll_frac_milli = 0;
    }

    /// Finger moved to absolute surface y: apply the per-event
    /// delta (DragMove dy is cumulative from drag start, so diff
    /// against the stored baseline). Inside the bounds this is
    /// 1:1 finger-following; past a bound the same delta is
    /// rubber-band damped (see `dragged_position`).
    pub fn drag_move(&mut self, y: i32) {
        if self.drag_last_y == DRAG_NO_Y {
            self.drag_last_y = y;
            return;
        }
        let dy = -(y - self.drag_last_y);
        self.drag_last_y = y;
        self.scroll_velocity = 0;
        self.scroll_frac_milli = 0;
        self.list_scroll = dragged_position(self.list_scroll, dy, LIST_MAX_SCROLL as i32);
    }

    /// Finger lifted with recognizer velocity `vy` (px/s, finger
    /// direction): start a fling, or stop dead when slow. The
    /// momentum itself is integrated by `tick_scroll`.
    pub fn end_drag(&mut self, vy: i32) {
        self.drag_last_y = DRAG_NO_Y;
        let v = (-vy).clamp(-FLING_MAX_VELOCITY, FLING_MAX_VELOCITY);
        self.scroll_velocity = if v.abs() < FLING_MIN_VELOCITY { 0 } else { v };
    }

    /// Gesture cancelled: drop momentum; an overscrolled list
    /// springs back via `tick_scroll`.
    pub fn cancel_drag(&mut self) {
        self.drag_last_y = DRAG_NO_Y;
        self.scroll_velocity = 0;
    }

    /// Advance fling/spring physics by `dt_ms` (called every main
    /// loop iteration). No-op while the finger is down or settled.
    /// Overscroll: critically-damped spring to the bound.
    /// In-bounds: exponential friction decay, hard stop at bounds.
    pub fn tick_scroll(&mut self, dt_ms: u32) {
        if self.drag_last_y != DRAG_NO_Y || dt_ms == 0 {
            return;
        }
        let dt = dt_ms as i32;
        let max = LIST_MAX_SCROLL as i32;
        let pos = self.list_scroll;
        if pos < 0 || pos > max {
            let target = pos.clamp(0, max);
            // omega = 16/s, zeta ~ 1.06: a = -omega^2 (x - target) - 2 zeta omega v
            let mut v = self.scroll_velocity;
            v += (-256 * (pos - target) - 34 * v) * dt / 1000;
            self.scroll_velocity = v;
            advance_milli(&mut self.list_scroll, &mut self.scroll_frac_milli, v * dt);
            if (self.list_scroll - target).abs() <= 1 && v.abs() < 12 {
                self.list_scroll = target;
                self.scroll_velocity = 0;
                self.scroll_frac_milli = 0;
            }
            return;
        }
        let mut v = self.scroll_velocity;
        if v == 0 {
            return;
        }
        // Exponential friction (~3/s): v *= exp(-3 dt).
        v -= v * 3 * dt / 1000;
        if v.abs() < FLING_STOP_VELOCITY {
            v = 0;
        }
        self.scroll_velocity = v;
        advance_milli(&mut self.list_scroll, &mut self.scroll_frac_milli, v * dt);
        if self.list_scroll < 0 {
            self.list_scroll = 0;
            self.scroll_frac_milli = 0;
            self.scroll_velocity = 0;
        } else if self.list_scroll > max {
            self.list_scroll = max;
            self.scroll_frac_milli = 0;
            self.scroll_velocity = 0;
        }
    }
}

/// New list position for a finger delta `dy` (positive = content
/// up). In-bounds movement is 1:1. Crossing a bound scales the
/// overshoot portion by 45%; pushing further out while already
/// overscrolled scales by 45% * 72/(72+overscroll), so resistance
/// stiffens toward the cap. Returning inward is undamped 1:1.
fn dragged_position(scroll: i32, dy: i32, max: i32) -> i32 {
    let raw = scroll + dy;
    if (0..=max).contains(&scroll) {
        if raw < 0 {
            return raw * 45 / 100;
        }
        if raw > max {
            return max + (raw - max) * 45 / 100;
        }
        return raw;
    }
    let outward = (scroll < 0 && dy < 0) || (scroll > max && dy > 0);
    if outward {
        let over = if scroll < 0 { -scroll } else { scroll - max };
        let mut scaled = dy * 45 * 72 / (100 * (72 + over));
        if scaled == 0 {
            scaled = dy.signum();
        }
        return (scroll + scaled).clamp(-LIST_OVERSCROLL_MAX, max + LIST_OVERSCROLL_MAX);
    }
    (scroll + dy).clamp(-LIST_OVERSCROLL_MAX, max + LIST_OVERSCROLL_MAX)
}

/// Accumulate `milli_px` (px/s * ms) into a pixel position with a
/// milli-px remainder, truncating toward zero.
fn advance_milli(pos: &mut i32, frac_milli: &mut i32, milli_px: i32) {
    let total = *frac_milli + milli_px;
    let px = total / 1000;
    *frac_milli = total - px * 1000;
    *pos += px;
}

/// Handle returned by `ui::install`: the main loop's write path for
/// snapshots and page changes. Wraps the macro-generated
/// `MonitorModelHandle` (the same shape `app-mirui-core` returns
/// directly as `CoreModelHandle`).
#[derive(Clone)]
pub struct MonitorHandle {
    pub(crate) model: MonitorModelHandle,
}

impl MonitorHandle {
    /// Publish a fresh snapshot (metric fields only).
    pub fn update(&self, s: &MonitorSnapshot) {
        self.model.update(s);
    }

    /// Open the resource monitor page.
    pub fn goto_monitor(&self) {
        self.model.goto_monitor();
    }

    /// Return to the function list.
    pub fn goto_list(&self) {
        self.model.goto_list();
    }

    /// Open the Doro desk clock.
    pub fn goto_clock(&self) {
        self.model.goto_clock();
    }

    pub fn clock_ui(&self) -> u32 { self.model.clock_ui() }
    pub fn doro_ui(&self) -> u32 { self.model.doro_ui() }
    pub fn set_clock_ui(&self, v: u32) { self.model.set_clock_ui(v); }
    pub fn set_doro_ui(&self, v: u32) { self.model.set_doro_ui(v); }
    pub fn queue_doro_action(&self, act: u32) { self.model.queue_doro_action(act); }
    pub fn take_doro_action(&self) -> u32 { let a = self.model.doro_action(); if a != DORO_ACT_NONE { self.model.queue_doro_action(DORO_ACT_NONE); } a }

    /// Current page route (`PAGE_*`).
    pub fn page(&self) -> u8 {
        self.model.page()
    }

    /// Advance list fling/spring physics by `dt_ms` (main loop).
    pub fn tick_scroll(&self, dt_ms: u32) {
        self.model.tick_scroll(dt_ms);
    }

    pub fn goto_sd(&self) { self.model.goto_sd(); }
    pub fn goto_text(&self) { self.model.goto_text(); }
    pub fn goto_mp3(&self) { self.model.goto_mp3(); }
    pub fn goto_audio(&self) { self.model.goto_audio(); }
    pub fn gain_db_x10(&self) -> i32 { self.model.gain_db_x10() }
    pub fn queue_sd_action(&self, act: u32, idx: u32) { self.model.queue_sd_action(act, idx); }
    pub fn goto_perf(&self) { self.model.goto_perf(); }
    pub fn goto_battery(&self) { self.model.goto_battery(); }
    pub fn goto_system(&self) { self.model.goto_system(); }
    pub fn perf_ring(&self) -> bool { self.model.perf_ring() }
    pub fn set_perf_anim(&self, permille: u32) { self.model.set_perf_anim(permille); }
    pub fn set_perf_stats(&self, fps: u32, ms10: u32) { self.model.set_perf_stats(fps, ms10); }
    pub fn goto_screen_test(&self) { self.model.goto_screen_test(); }
    pub fn screen_mode(&self) -> u8 { screen_ui_mode(self.model.screen_ui()) }
    pub fn dead_pixel_idx(&self) -> u8 { screen_ui_dead_pixel(self.model.screen_ui()) }
    pub fn backlight_pct(&self) -> u8 { screen_ui_backlight(self.model.screen_ui()) }
    pub fn take_sd_action(&self) -> (u32, u32) { let a = self.model.sd_action(); let i = self.model.sd_action_idx(); if a != SD_ACT_NONE { self.model.queue_sd_action(SD_ACT_NONE, 0); } (a, i) }
    pub fn queue_wifi_action(&self, act: u32) { self.model.queue_wifi_action(act); }
    pub fn take_wifi_action(&self) -> u32 { let a = self.model.wifi_action(); if a != WIFI_ACT_NONE { self.model.queue_wifi_action(WIFI_ACT_NONE); } a }
    pub fn set_wifi_state(&self, v: u8) { self.model.set_wifi_state(v); }
    pub fn wifi_state(&self) -> u8 { self.model.wifi_state() }
    pub fn set_wifi_ip(&self, v: u32) { self.model.set_wifi_ip(v); }
    pub fn set_wifi_token(&self, v: u32) { self.model.set_wifi_token(v); }
    pub fn goto_ble(&self) { self.model.goto_ble(); }
    pub fn goto_mic(&self) { self.model.goto_mic(); }
    pub fn mic_ui(&self) -> u32 { self.model.mic_ui() }
    pub fn set_mic_ui(&self, v: u32) { self.model.set_mic_ui(v); }
    pub fn queue_mic_action(&self, act: u32) { self.model.queue_mic_action(act); }
    pub fn take_mic_action(&self) -> u32 { let a = self.model.mic_action(); if a != MIC_ACT_NONE { self.model.queue_mic_action(MIC_ACT_NONE); } a }
    pub fn queue_ble_action(&self, act: u32, idx: u32) { self.model.queue_ble_action(act, idx); }
    pub fn take_ble_action(&self) -> (u32, u32) { let a = self.model.ble_action(); let i = self.model.ble_action_idx(); if a != BLE_ACT_NONE { self.model.queue_ble_action(BLE_ACT_NONE, 0); } (a, i) }
    pub fn set_ble_state(&self, v: u8) { self.model.set_ble_state(v); }
    pub fn set_ble_count(&self, v: u32) { self.model.set_ble_count(v); }
    pub fn set_ble_sel(&self, v: u32) { self.model.set_ble_sel(v); }
    pub fn set_ble_saved(&self, v: u8) { self.model.set_ble_saved(v); }
    pub fn sd_scroll_by(&self, dy: i32) { self.model.sd_scroll_by(dy); }
    pub fn set_sd_scroll(&self, v: i32) { self.model.set_sd_scroll(v); }
    pub fn set_sd_count(&self, v: u32) { self.model.set_sd_count(v); }
    pub fn set_text_info(&self, offset: u32, size: u32) { self.model.set_text_info(offset, size); }
    pub fn set_mp3_state(&self, v: u8) { self.model.set_mp3_state(v); }
    pub fn set_mp3_pos_s(&self, v: u32) { self.model.set_mp3_pos_s(v); }
    pub fn set_mp3_rate(&self, v: u32) { self.model.set_mp3_rate(v); }
    pub fn set_mp3_frames(&self, v: u32) { self.model.set_mp3_frames(v); }
    pub fn set_mp3_total_s(&self, v: u32) { self.model.set_mp3_total_s(v); }
    pub fn begin_sd_drag(&self, y: i32) { self.model.begin_sd_drag(y); }
    pub fn sd_drag_to(&self, y: i32) { self.model.sd_drag_to(y); }
    pub fn end_sd_drag(&self, vy: i32) { self.model.end_sd_drag(vy); }
    pub fn cancel_sd_drag(&self) { self.model.cancel_sd_drag(); }
    pub fn tick_sd_scroll(&self, dt_ms: u32) { self.model.tick_sd_scroll(dt_ms); }
    pub fn press_sd_row(&self, idx: i32, target: u8) { self.model.press_sd_row(idx, target); }
    pub fn cancel_sd_press(&self) { self.model.cancel_sd_press(); }
    pub fn tick_sd_press(&self, dt_ms: u32) { self.model.tick_sd_press(dt_ms); }
    pub fn sd_scroll(&self) -> i32 { self.model.sd_scroll() }
    pub fn sd_count(&self) -> u32 { self.model.sd_count() }
    pub fn text_offset(&self) -> u32 { self.model.text_offset() }
    pub fn text_size(&self) -> u32 { self.model.text_size() }
    pub fn mp3_state(&self) -> u8 { self.model.mp3_state() }
    pub fn mp3_pos_s(&self) -> u32 { self.model.mp3_pos_s() }
    pub fn mp3_rate(&self) -> u32 { self.model.mp3_rate() }
    pub fn mp3_frames(&self) -> u32 { self.model.mp3_frames() }
    pub fn mp3_total_s(&self) -> u32 { self.model.mp3_total_s() }
}
