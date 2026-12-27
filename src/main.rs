//! ESP32-S3 driver-mirui firmware: function-list first page plus a
//! resource monitor page (`ui`/`model`) over the copied board
//! drivers (display/touch/backlight/surface verbatim from
//! targets/esp32s3-mirui-core). The main loop publishes a 1 Hz
//! [`MonitorSnapshot`]: CPU0 busy fraction measured around
//! `try_step`, internal heap and PSRAM usage, flash partition size
//! (read once at boot), SD card capacity (1-bit bitbang probe,
//! cached on success, retried every 5 s while absent), battery
//! ADC (1 Hz), and uptime. CPU1 runs the display flush worker; its
//! busy fraction comes from the flush queue's cumulative `busy_us`
//! delta over the same 1 s window.

#![no_std]
#![no_main]
#![cfg_attr(target_arch = "xtensa", feature(asm_experimental_arch))]

extern crate alloc;

mod drivers;
mod esp;
mod logic;
mod ui;

use embassy_executor::Spawner;
use embassy_time::Timer;
use esp_hal::clock::CpuClock;
use mirui::app::StepOutcome;
use mirui::prelude::*;

use crate::logic::model::MonitorSnapshot;

/// 30 Hz presented-frame budget (1000/30 ms). Without pacing a page
/// that presents on every `try_step` spins at full speed and burns
/// CPU: measured scroll load (full-frame flush ~11 ms + render per
/// presented frame) sat at 60-98% cpu0 even with a 60 Hz cap, since
/// one step nearly fills the 16.7 ms budget. Halving the present
/// rate halves that duty; fling physics measures real dt, so feel
/// stays timed correctly. Frames that overrun the budget sleep 0 —
/// no pacing debt is carried into the next frame.
/// Frame pacing budget (30 Hz). 25 ms was measured saturating
/// scroll cpu0 at 98% (busy + flush-wait feedback eats the slack:
/// flush stretches 8->11 ms), while 33 ms leaves headroom (~66%).
const FRAME_BUDGET_US: u64 = 33_333;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    esp_println::println!("[ERROR][{}] PANIC: {}", module_path!(), info);
    loop {}
}
// This creates the application descriptor required by the esp-idf bootloader.
esp_bootloader_esp_idf::esp_app_desc!();

/// Bytes to tenths of KiB, rounded to nearest (0.1 KiB steps keep
/// the monitor from jumping in whole-KiB truncation steps).
fn kib10(bytes: u32) -> u32 {
    ((bytes as u64 * 10 + 512) / 1024) as u32
}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp::board::paint_cpu0_stack();
    esp_println::logger::init_logger_from_env();
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    let board_parts = esp::board::init(peripherals);
    // PSRAM heap is ready now (registered inside board::init):
    // bring the log ring up at the earliest safe point so boot
    // logs from here on are captured for the Wave 2 HTTP pull.
    esp::dbglog::init();
    logic::time_sync::init();
    let flush = board_parts.flush;
    crate::dlog!(
        "[INFO][{}] BOOT heap_total={} psram_total={} bytes",
        module_path!(),
        esp::board::heap_counts(esp_alloc::MemoryCapability::Internal).2,
        esp::board::heap_counts(esp_alloc::MemoryCapability::External).2
    );

    // Data sources (peripherals extracted by board::init): battery
    // ADC, SD probe pins, flash partition size (boot-time flash IO,
    // cached for the firmware lifetime), and the boot SD probe.
    let mut battery = esp::power::BatteryReader::new(board_parts.adc1, board_parts.gpio8);
    let mut gauge = logic::monitor::BatteryGauge::new();
    let internal_fs = drivers::internal_flash::new_firmware_fs(board_parts.flash);
    let mut storage = crate::logic::storage::Storage::new(
        drivers::sd_card::SdProbe::new(board_parts.sd_spi),
        internal_fs,
    );
    let mut browser = crate::logic::sd_browser::SdBrowser::new();
    let mut sd_remote = crate::logic::sd_ops::SdRemote::new();
    // Dedicated audio output task (xiaozhi `audio_output`
    // equivalent): owns the I2S/DMA ring, fed by the decode
    // tick through the PSRAM frame queue.
    if let Ok(token) = crate::drivers::audio_out::audio_out_task(
        board_parts.i2s0,
        board_parts.i2s_dma,
        board_parts.i2s_din,
        board_parts.i2s_bclk,
        board_parts.i2s_ws,
    ) {
        let _ = spawner.spawn(token);
    }
    if let Ok(token) = crate::drivers::mic::mic_task(
        board_parts.mic_i2s,
        board_parts.mic_dma,
        board_parts.mic_bclk,
        board_parts.mic_ws,
        board_parts.mic_din,
    ) {
        let _ = spawner.spawn(token);
    }
    let flash_used_kib = esp::power::flash_used_kib();
    let flash_total_kib = {
        let part_bytes = esp::power::flash_partition().1;
        if part_bytes > 0 {
            part_bytes / 1024
        } else {
            esp::board::FLASH_TOTAL_BYTES / 1024
        }
    };
    let mut sd_fail: Option<drivers::sd_card::SdFail> = None;
    let mut sd_free_mib: Option<u32> = None;
    // No boot-time probe: a card that PORed with the board is
    // still settling when this firmware finishes bring-up
    // (~200 ms; the official demo mounts at ~800 ms), and
    // clocking/framing a card inside its POR window latches
    // it inactive until the next power cycle. The main loop's
    // retry fires the first probe at uptime >= 5 s instead;
    // sd_present stays false until then.
    let mut sd_mib: Option<u32> = None;

    let mut app = match App::builder(board_parts.surface)
        .config(AppConfig::mcu_standard().motion_policy(MotionPolicy::Reduced))
        .theme(crate::ui::app_theme())
        .fonts(crate::ui::font_manager())
        .try_build()
    {
        Ok(app) => app,
        Err(e) => {
            crate::dlog!("[ERROR][{}] APP_BUILD_ERR {:?}", module_path!(), e);
            loop {
                Timer::after_secs(1).await;
            }
        }
    };
    {
        let (used, free, cap) =
            esp::board::heap_counts(esp_alloc::MemoryCapability::Internal);
        crate::dlog!("[HEAP] after_app_build used={} free={} cap={}", used, free, cap);
    }
    app.add_plugin(esp::board::BoardClockPlugin);

    let b_mv = battery.read_mv();
    let (b_pct, b_state) = gauge.update(b_mv);
    let sram_nonheap_bytes = esp::board::sram_nonheap_bytes();
    let (heap_used_bytes, heap_free_bytes, heap_cap_bytes) =
        esp::board::heap_counts(esp_alloc::MemoryCapability::Internal);
    let (psram_used_bytes, _, psram_cap_bytes) =
        esp::board::heap_counts(esp_alloc::MemoryCapability::External);
    let mut heap_used_bytes = heap_used_bytes;
    let mut heap_peak_used_bytes = heap_used_bytes;
    let heap_used_kib = heap_used_bytes / 1024;
    let mut stack0_used_bytes: u32 = 0;
    let mut stack1_used_bytes: u32 = 0;
    let initial = MonitorSnapshot {
        cpu0_pct: 0,
        cpu1_pct: 0,
        heap_used_kib,
        heap_total_kib: heap_cap_bytes / 1024,
        sram_used_kib10: kib10(sram_nonheap_bytes + heap_used_bytes),
        sram_max_kib10: kib10(sram_nonheap_bytes + heap_peak_used_bytes),
        sram_total_kib10: kib10(sram_nonheap_bytes + heap_cap_bytes),
        sram_nonheap_kib10: kib10(sram_nonheap_bytes),
        sram_free_kib10: kib10(heap_free_bytes),
        stack0_used_kib10: 0,
        stack0_cap_kib10: kib10(esp::board::stack_cpu0_capacity_bytes()),
        stack1_used_kib10: 0,
        stack1_cap_kib10: kib10(drivers::display::FLUSH_CORE_STACK_BYTES as u32),
        psram_used_kib: psram_used_bytes / 1024,
        psram_total_kib: psram_cap_bytes / 1024,
        flash_used_kib,
        flash_total_kib,
        sd_present: sd_mib.is_some(),
        sd_total_mib: sd_mib.unwrap_or(0),
        sd_free_mib: sd_free_mib.unwrap_or(0),
        sd_free_known: sd_free_mib.is_some(),
        battery_mv: b_mv,
        battery_pct: b_pct,
        battery_state: b_state,
        uptime_s: 0,
    };
    let handle = crate::ui::install(&mut app, initial);
    handle.queue_wifi_action(crate::logic::model::WIFI_ACT_START);
    // WiFi peripheral is parked here and consumed by the
    // auto-start queued above on the first loop iteration
    // (boot bring-up for NTP; see `drivers::wifi` docs).
    let mut wifi_periph = Some(board_parts.wifi);
    // BT peripheral is parked likewise and consumed on the first
    // entry to the BLE page (lazy controller bring-up, see
    // `drivers::ble` module docs).
    let mut ble_periph = Some(board_parts.bt);

    let mut window_busy_us: u64 = 0;
    let boot_us = esp::board::board_uptime_ns() / 1000;
    let mut last_snap_us = boot_us;
    let mut last_cpu1_busy_us: u64 = flush.busy_us();
    let mut last_sd_us: u64 = 0;
    let mut wifi_started = false;
    let mut last_wifi_state: u32 = 0;
    let mut last_wifi_ip: u32 = 0;
    let mut last_wifi_token: u32 = 0;
    let mut last_ble_state: u8 = 0;
    let mut last_ble_count: u32 = 0;
    let mut last_ble_sel: u32 = 0xFF;
    let mut last_ble_saved: u8 = 0;
    let mut last_log_us = boot_us;
    let mut last_tick_us = boot_us;
    let mut shrink_done = false;
    let mut perf_frames: u32 = 0;
    let mut perf_window_start_us: u64 = boot_us;
    let mut perf_prev_page: u8 = crate::logic::model::PAGE_CLOCK;
    let mut last_backlight_pct: u8 = crate::logic::model::BACKLIGHT_MAX_PCT;
    let mut last_dead_bg: Option<u8> = None;
    let mut last_storage_route = storage.active_route();
    loop {
        // NTP clock publish (rate-limited to 1 Hz inside).
        logic::time_sync::service(&handle);
        // PERF TEST drive (wsesp32-rs forced-refresh口径): on
        // the perf page, advance the wall-clock looping anim
        // (2000 ms period, 0->full wrap) every iteration —
        // the change dirties the bar/ring so the next step presents — and
        // roll a 1 s window-normalized FPS/delay publish.
        if handle.page() == crate::logic::model::PAGE_PERF {
            let now_us = esp::board::board_uptime_ns() / 1000;
            if perf_prev_page != crate::logic::model::PAGE_PERF {
                perf_frames = 0;
                perf_window_start_us = now_us;
            }
            // Looping sweep (not ping-pong): permille ramps
            // 0..1000 over the 2000 ms period, then wraps —
            // bar fills 0->full cyclically, ring arc grows
            // 0->360deg cyclically (pct stays 0..=99).
            let phase_ms = (now_us / 1000) % 2000;
            let permille = (phase_ms * 1000 / 2000) as u32;
            if handle.perf_ring() {
                handle.set_perf_anim(permille);
            } else if let Some(ent) = crate::ui::perf_bar_entity(&app.world) {
                crate::ui::poke_perf_bar(&mut app.world, ent, (permille * 10) as i32);
            }
            let elapsed_us = now_us.saturating_sub(perf_window_start_us);
            if elapsed_us >= 1_000_000 {
                if perf_frames > 0 {
                    let fps = perf_frames as u64 * 1_000_000 / elapsed_us;
                    let ms10 = elapsed_us / (perf_frames as u64 * 100);
                    handle.set_perf_stats(
                        fps.min(u32::MAX as u64) as u32,
                        ms10.min(u32::MAX as u64) as u32,
                    );
                }
                perf_frames = 0;
                perf_window_start_us = now_us;
            }
        }
        perf_prev_page = handle.page();
        let step_start_us = esp::board::board_uptime_ns() / 1000;
        let result = app.try_step();
        let step_us = (esp::board::board_uptime_ns() / 1000).saturating_sub(step_start_us);
        window_busy_us += step_us;
        // Apply screen-test side effects after the UI step:
        // - backlight slider -> LEDC PWM duty (only on change);
        // - dead-pixel mode -> root backdrop color so the safe-area
        //   top/bottom bands match the solid colour across the full panel.
        let want_backlight = handle.backlight_pct();
        if want_backlight != last_backlight_pct {
            last_backlight_pct = want_backlight;
            app.backend.set_backlight(want_backlight);
        }
        let dead_bg = if handle.page() == crate::logic::model::PAGE_SCREEN_TEST
            && handle.screen_mode() == crate::logic::model::SCREEN_MODE_DEAD_PIXEL
        {
            Some(handle.dead_pixel_idx())
        } else {
            None
        };
        if dead_bg != last_dead_bg {
            last_dead_bg = dead_bg;
            if let Some(root) = app.root() {
                let bg = match dead_bg {
                    Some(idx) => {
                        mirui::ui::ThemedColor::Raw(crate::ui::dead_pixel_color(idx))
                    }
                    None => mirui::ui::ThemedColor::Token(mirui::ui::ColorToken::Surface),
                };
                if let Some(style) = app.world.get_mut::<mirui::ui::Style>(root) {
                    style.bg_color = Some(bg);
                }
                app.world.invalidate_visual(root);
            }
        }
        match result {
            Ok(StepOutcome::Presented) => {
                if !shrink_done {
                    shrink_done = true;
                    app.shrink_storages();
                    let (used, free, cap) =
                        esp::board::heap_counts(esp_alloc::MemoryCapability::Internal);
                    crate::dlog!("[HEAP] after_shrink used={} free={} cap={}", used, free, cap);
                }
                if handle.page() == crate::logic::model::PAGE_PERF {
                    // Perf test: forced refresh — count the frame
                    // and yield 1 ms (starvation guard so the
                    // sampler/other services still run) instead
                    // of the 30 Hz budget sleep below.
                    perf_frames = perf_frames.saturating_add(1);
                    Timer::after_millis(1).await;
                } else {
                    // Frame pacing: sleep out the remainder of the 30 Hz
                    // budget so back-to-back presented frames don't spin.
                    // `step_us` is the elapsed time since `step_start_us`
                    // and was already added to `window_busy_us` above, so
                    // this sleep stays outside the busy accounting.
                    // `tick_scroll` below measures dt after this sleep, so
                    // physics sees the real elapsed time. Overruns sleep 0.
                    let remaining_us = FRAME_BUDGET_US.saturating_sub(step_us);
                    if remaining_us > 0 {
                        Timer::after_micros(remaining_us).await;
                    }
                }
            }
            Ok(StepOutcome::Idle) => {
                if handle.page() == crate::logic::model::PAGE_PERF {
                    // Perf test (wsesp32 recipe): 1 ms yield so the
                    // ring pct poke (drive block above try_step)
                    // lands within a frame; the 8 ms touch-poll
                    // sleep below would gate the poke cadence and
                    // halve the ring update rate.
                    Timer::after_millis(1).await;
                } else {
                    // CPU1 samples touch into a queue; wake the step
                    // as soon as an edge lands (1 ms slices, ~8 ms cap
                    // so clock/snapshot publishing stay fed). With no
                    // touch this steps at ~125 Hz worst case.
                    for _ in 0..8 {
                        if crate::drivers::touch::touch_queue().is_pending() {
                            break;
                        }
                        Timer::after_millis(1).await;
                    }
                }
            }
            Ok(StepOutcome::Quit) => break,
            Err(e) => {
                crate::dlog!("[WARN][{}] STEP_ERR {:?}", module_path!(), e);
                Timer::after_millis(50).await;
            }
        }
        // Fling/spring physics step (dt clamped against stalls).
        let tick_now_us = esp::board::board_uptime_ns() / 1000;
        let dt_ms = (tick_now_us.saturating_sub(last_tick_us).min(50_000) / 1000) as u32;
        last_tick_us = tick_now_us;
        handle.tick_scroll(dt_ms);
        handle.tick_sd_scroll(dt_ms);
        handle.tick_sd_press(dt_ms);
        // PERF TEST page: skip SD/mp3/remote/log services so
        // the iteration is step+yield only (wsesp32 core loop
        // shape); snapshot publish + WiFi mirroring below stay
        // live so [MON] keeps its 1 s beat, and debug_ops runs
        // (MCP touch injection lives there). Queued SD actions
        // and remote ops drain on leaving the perf page.
        if handle.page() != crate::logic::model::PAGE_PERF {
        // SD browser action queued by the UI, then the mp3 tick.
        let (act, idx) = handle.take_sd_action();
        if act != crate::logic::model::SD_ACT_NONE {
            if act == crate::logic::model::SD_ACT_AUDIO {
                handle.goto_audio();
            } else {
                browser.do_action(act, idx, &mut storage, &handle);
            }
        }
        crate::logic::mp3::tick(&mut browser, &mut storage, &handle).await;
        // Remote (WiFi portal) storage ops queued by HTTP tasks.
        // The unified Storage facade routes each op to the SD card or
        // internal-flash fallback and refreshes its own read state.
        if sd_remote.service(&mut storage, &handle) {
            if let Some(info) = storage.sd_info() {
                sd_mib = Some(info.total_mib);
                sd_free_mib = info.free_mib;
            } else {
                sd_mib = None;
                sd_free_mib = None;
            }
            handle.set_mp3_state(0);
            browser.refresh_after_mutation(&mut storage, &handle);
        }
        browser.tick(&mut storage, &handle);
        // SD log sink + debug command mailbox: both submit into
        // the same slot sd_remote.service() drains above (their
        // ops execute on the next tick's service call).
        logic::debug_log::service(&mut sd_remote);
        // Storage route transition (SD insert/removal) swaps the
        // preferred backend between SD and internal flash: force
        // THEME.CFG / DORO reloads so consumers do not stay pinned
        // to the previous backend's content.
        let route_now = storage.active_route();
        if route_now != last_storage_route {
            last_storage_route = route_now;
            crate::dlog!("[STORAGE] route={:?}", route_now);
            logic::doro::request_reload();
            logic::theme_cfg::request_reload();
        }
        let mounted = storage.storage_ready();
        let epoch = storage.mount_epoch();
        logic::doro::service(&mut sd_remote, &handle, mounted, epoch);
        if let Some(pal) = logic::theme_cfg::service(&mut sd_remote, mounted, epoch) {
            let _ = app.set_theme(crate::ui::theme::theme_from_palette(&pal));
        }
        }
        logic::debug_ops::service(
            &handle,
            &mut sd_remote,
            &|| {
                let mut s = alloc::string::String::new();
                let _ = app.diagnostics_snapshot().format(&mut s);
                s
            },
            &|| crate::logic::mp3::stats_line(),
        );
        logic::mic::service(&mut sd_remote, &mut storage, &handle);
        esp::surface::service_snapshot();
        // WiFi debug actions queued by the UI, then mirror the
        // driver connection state into the model on change.
        if logic::debug_log::take_radio_start() {
            handle.queue_wifi_action(crate::logic::model::WIFI_ACT_START);
        }
        let wact = handle.take_wifi_action();
        if wact == crate::logic::model::WIFI_ACT_START {
            if !wifi_started {
                wifi_started = true;
                if let Some(w) = wifi_periph.take() {
                    {
                        let (used, free, cap) = esp::board::heap_counts(
                            esp_alloc::MemoryCapability::Internal,
                        );
                        crate::dlog!(
                            "[HEAP] before_wifi_start used={} free={} cap={}",
                            used,
                            free,
                            cap
                        );
                    }
                    drivers::wifi::start(spawner, w);
                    {
                        let (used, free, cap) = esp::board::heap_counts(
                            esp_alloc::MemoryCapability::Internal,
                        );
                        crate::dlog!(
                            "[HEAP] after_wifi_start used={} free={} cap={}",
                            used,
                            free,
                            cap
                        );
                    }
                }
            }
            drivers::wifi::set_ap(true);
        } else if wact == crate::logic::model::WIFI_ACT_STOP && wifi_started {
            drivers::wifi::set_ap(false);
        }
        if wifi_started {
            let st = drivers::wifi::state();
            if st != last_wifi_state {
                last_wifi_state = st;
                handle.set_wifi_state(st as u8);
            }
            let ip = drivers::wifi::primary_ipv4_packed();
            if ip != last_wifi_ip {
                last_wifi_ip = ip;
                handle.set_wifi_ip(ip);
            }
            let tok = drivers::wifi::access_token();
            if tok != last_wifi_token {
                last_wifi_token = tok;
                handle.set_wifi_token(tok);
            }
        }
        // BLE actions queued by the UI, then mirror the driver
        // state/count/active peer into the model on change. Kept
        // outside the PAGE_PERF skip alongside WiFi mirroring so
        // debug/MCP page switches and scans stay responsive.
        let (bact, bidx) = handle.take_ble_action();
        if bact == crate::logic::model::BLE_ACT_START {
            if let Some(bt) = ble_periph.take() {
                {
                    let (used, free, cap) = esp::board::heap_counts(
                        esp_alloc::MemoryCapability::Internal,
                    );
                    crate::dlog!(
                        "[HEAP] before_ble_start used={} free={} cap={}",
                        used,
                        free,
                        cap
                    );
                }
                drivers::ble::start(spawner, bt);
                {
                    let (used, free, cap) = esp::board::heap_counts(
                        esp_alloc::MemoryCapability::Internal,
                    );
                    crate::dlog!(
                        "[HEAP] after_ble_start used={} free={} cap={}",
                        used,
                        free,
                        cap
                    );
                }
            }
            drivers::ble::set_scan(true);
        } else if bact == crate::logic::model::BLE_ACT_SCAN_ON {
            drivers::ble::set_scan(true);
        } else if bact == crate::logic::model::BLE_ACT_SCAN_OFF {
            drivers::ble::set_scan(false);
        } else if bact == crate::logic::model::BLE_ACT_CONNECT {
            drivers::ble::request_connect(bidx as u8);
        } else if bact == crate::logic::model::BLE_ACT_FORGET {
            drivers::ble::set_forget();
        } else if bact == crate::logic::model::BLE_ACT_STOP {
            drivers::ble::set_scan(false);
            drivers::ble::disconnect();
        }
        let bst = drivers::ble::state();
        if bst != last_ble_state {
            last_ble_state = bst;
            handle.set_ble_state(bst);
        }
        let bcnt = drivers::ble::peer_count() as u32;
        if bcnt != last_ble_count {
            last_ble_count = bcnt;
            handle.set_ble_count(bcnt);
        }
        let bsel = drivers::ble::active_peer() as u32;
        if bsel != last_ble_sel {
            last_ble_sel = bsel;
            handle.set_ble_sel(bsel);
        }
        let bsv = u8::from(drivers::ble::saved_present());
        if bsv != last_ble_saved {
            last_ble_saved = bsv;
            handle.set_ble_saved(bsv);
        }
        // Sample internal-heap used every iteration, not only at the
        // 1 s publish, so the peak is the highest value observed at
        // main-loop sampling points since boot. Persistent stage
        // peaks (WiFi bring-up, MP3 decode) last many iterations and
        // are captured; an allocation that exists only inside one
        // iteration can still be missed.
        heap_used_bytes = esp::board::heap_counts(esp_alloc::MemoryCapability::Internal).0;
        if heap_used_bytes > heap_peak_used_bytes {
            heap_peak_used_bytes = heap_used_bytes;
        }
        // 1 s snapshot publish.
        let now_us = esp::board::board_uptime_ns() / 1000;
        let elapsed_us = now_us.saturating_sub(last_snap_us);
        if elapsed_us >= 1_000_000 {
            let cpu0 = logic::monitor::cpu_pct(window_busy_us, elapsed_us);
            // CPU1 busy over this window: delta of the flush
            // worker's cumulative busy counter (its own Instant
            // accounting inside the job loop).
            let cpu1_busy_now = flush.busy_us();
            // busy_us counter is u32-backed (no AtomicU64 on Xtensa):
            // delta in wrapping u32 space, then widen.
            let cpu1_busy_delta =
                (cpu1_busy_now as u32).wrapping_sub(last_cpu1_busy_us as u32) as u64;
            let cpu1 = logic::monitor::cpu_pct(cpu1_busy_delta, elapsed_us);
            last_cpu1_busy_us = cpu1_busy_now;
            // SD retry every 5 s while absent; cached forever once found.
            // Liveness: a card pulled while mounted is only
            // noticed on the next SD operation; probe one root
            // sector per 30 s so idle pages refresh to NO CARD
            // (infrequent: every read is a reset-mid-block wedge
            // window for the card).
            if storage.sd_mounted() && now_us.saturating_sub(last_sd_us) >= 30_000_000 {
                if !storage.verify_sd_alive() {
                    sd_mib = None;
                    sd_free_mib = None;
                    sd_fail = Some(crate::drivers::sd_card::SdFail::BlockRead);
                    crate::dlog!("[SD] card lost (liveness check failed)");
                }
                last_sd_us = esp::board::board_uptime_ns() / 1000;
            }
            if !storage.sd_mounted() && now_us.saturating_sub(last_sd_us) >= 5_000_000 {
                match storage.ensure_sd_present() {
                    Ok(info) => {
                        sd_mib = Some(info.total_mib);
                        sd_free_mib = info.free_mib;
                        sd_fail = None;
                        crate::dlog!(
                            "[SD] card detected: {} MiB free {:?}",
                            info.total_mib,
                            info.free_mib
                        );
                    }
                    Err(e) => {
                        if sd_fail != Some(e) {
                            sd_fail = Some(e);
                            crate::dlog!("[SD] probe failed: {:?}", e);
                        }
                    }
                }
                last_sd_us = esp::board::board_uptime_ns() / 1000;
            }
            let mv = battery.read_mv();
            let (pct, state) = gauge.update(mv);
            let (heap_used_now, heap_free_now, heap_cap_now) =
                esp::board::heap_counts(esp_alloc::MemoryCapability::Internal);
            let (psram_used_now, _, psram_cap_now) =
                esp::board::heap_counts(esp_alloc::MemoryCapability::External);
            if handle.page() == crate::logic::model::PAGE_MONITOR {
                stack0_used_bytes =
                    stack0_used_bytes.max(esp::board::stack_cpu0_used_bytes());
                stack1_used_bytes =
                    stack1_used_bytes.max(drivers::display::flush_stack_used_bytes());
            }
            let heap_used_kib = heap_used_now / 1024;
            let snap = MonitorSnapshot {
                cpu0_pct: cpu0,
                cpu1_pct: cpu1,
                heap_used_kib,
                heap_total_kib: heap_cap_now / 1024,
                sram_used_kib10: kib10(sram_nonheap_bytes + heap_used_now),
                sram_max_kib10: kib10(sram_nonheap_bytes + heap_peak_used_bytes),
                sram_total_kib10: kib10(sram_nonheap_bytes + heap_cap_now),
                sram_nonheap_kib10: kib10(sram_nonheap_bytes),
                sram_free_kib10: kib10(heap_free_now),
                stack0_used_kib10: kib10(stack0_used_bytes),
                stack0_cap_kib10: kib10(esp::board::stack_cpu0_capacity_bytes()),
                stack1_used_kib10: kib10(stack1_used_bytes),
                stack1_cap_kib10: kib10(drivers::display::FLUSH_CORE_STACK_BYTES as u32),
                psram_used_kib: psram_used_now / 1024,
                psram_total_kib: psram_cap_now / 1024,
                flash_used_kib,
                flash_total_kib,
                sd_present: sd_mib.is_some(),
                sd_total_mib: sd_mib.unwrap_or(0),
                sd_free_mib: sd_free_mib.unwrap_or(0),
                sd_free_known: sd_free_mib.is_some(),
                battery_mv: mv,
                battery_pct: pct,
                battery_state: state,
                uptime_s: (now_us / 1_000_000) as u32,
            };
            handle.update(&snap);
            // Debug HTTP mirror: sd_fail code follows the SdFail
            // declaration order in drivers::sd_card (0 = none, then
            // Cmd0Timeout, Cmd8Timeout, Cmd8Bad, Cmd55Timeout,
            // Acmd41Illegal, Acmd41Timeout, Acmd41NeverReady,
            // Cmd2Timeout, Cmd3Timeout, BadRca, Cmd9Timeout,
            // CsdEmpty, BlockRead, BlockWrite, NotReady).
            let sd_fail_code: u32 = match sd_fail {
                None => 0,
                Some(crate::drivers::sd_card::SdFail::Cmd0Timeout) => 1,
                Some(crate::drivers::sd_card::SdFail::Cmd8Timeout) => 2,
                Some(crate::drivers::sd_card::SdFail::Cmd8Bad(_)) => 3,
                Some(crate::drivers::sd_card::SdFail::Cmd55Timeout) => 4,
                Some(crate::drivers::sd_card::SdFail::Acmd41Illegal) => 5,
                Some(crate::drivers::sd_card::SdFail::Acmd41Timeout) => 6,
                Some(crate::drivers::sd_card::SdFail::Acmd41NeverReady) => 7,
                Some(crate::drivers::sd_card::SdFail::Cmd2Timeout) => 8,
                Some(crate::drivers::sd_card::SdFail::Cmd3Timeout) => 9,
                Some(crate::drivers::sd_card::SdFail::BadRca) => 10,
                Some(crate::drivers::sd_card::SdFail::Cmd9Timeout) => 11,
                Some(crate::drivers::sd_card::SdFail::CsdEmpty) => 12,
                Some(crate::drivers::sd_card::SdFail::BlockRead) => 13,
                Some(crate::drivers::sd_card::SdFail::BlockWrite) => 14,
                Some(crate::drivers::sd_card::SdFail::NotReady) => 15,
            };
            logic::debug_ops::publish_snapshot(
                &snap,
                handle.page(),
                sd_fail_code,
                drivers::wifi::disconnect_reason_code(),
                u16::from(handle.mp3_state()),
                handle.mp3_pos_s(),
                handle.mp3_total_s(),
            );
            if now_us.saturating_sub(last_log_us) >= 5_000_000 {
                last_log_us = now_us;
                let sd_text = if snap.sd_present {
                    match sd_free_mib {
                        Some(f) => alloc::format!("{}MiB free{}MiB", snap.sd_total_mib, f),
                        None => alloc::format!("{}MiB", snap.sd_total_mib),
                    }
                } else {
                    match sd_fail {
                        Some(f) => alloc::format!("none:{:?}", f),
                        None => alloc::format!("none"),
                    }
                };
                crate::dlog!(
                    "[MON] cpu0={} cpu1={} heap={}/{} KiB psram={}/{} KiB flash={}/{} KiB sd={} batt={}mV {}% chg={} up={}s",
                    snap.cpu0_pct,
                    snap.cpu1_pct,
                    snap.heap_used_kib,
                    snap.heap_total_kib,
                    snap.psram_used_kib,
                    snap.psram_total_kib,
                    snap.flash_used_kib,
                    snap.flash_total_kib,
                    sd_text,
                    snap.battery_mv,
                    snap.battery_pct,
                    snap.battery_state,
                    snap.uptime_s,
                );
            }
            last_snap_us = now_us;
            window_busy_us = 0;
        }
    }

    loop {
        Timer::after_secs(3600).await;
    }
}
