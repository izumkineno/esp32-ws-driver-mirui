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

/// Page indices for the two-page state machine: the function list
/// is the boot page; tapping its RESOURCE MONITOR row opens the
/// monitor page, any tap there returns to the list.
pub const PAGE_LIST: u8 = 0;
pub const PAGE_MONITOR: u8 = 1;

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
pub const LIST_ITEM_COUNT: u32 = 8;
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
}

impl MonitorModel {
    /// Build the initial model value from a snapshot (plain
    /// constructor, not a model proxy). Boots into the function
    /// list so the RESOURCE MONITOR row is the first thing on
    /// screen; its tap opens the monitor page.
    pub fn from_snapshot(s: &MonitorSnapshot) -> Self {
        Self {
            page: PAGE_LIST,
            cpu0_pct: s.cpu0_pct,
            cpu1_pct: s.cpu1_pct,
            heap_used_kib: s.heap_used_kib,
            heap_total_kib: s.heap_total_kib,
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
        self.list_scroll = dragged_position(self.list_scroll, dy);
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
fn dragged_position(scroll: i32, dy: i32) -> i32 {
    let max = LIST_MAX_SCROLL as i32;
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

    /// Current page (`PAGE_LIST` or `PAGE_MONITOR`).
    pub fn page(&self) -> u8 {
        self.model.page()
    }

    /// Advance list fling/spring physics by `dt_ms` (main loop).
    pub fn tick_scroll(&self, dt_ms: u32) {
        self.model.tick_scroll(dt_ms);
    }
}
