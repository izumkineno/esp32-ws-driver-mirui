//! Slim build script (from targets/esp32s3-mirui-core/build.rs): keeps
//! `linker_be_nice()` and `-Tlinkall.x` last, and writes the rwtext
//! hook — empty by default, or IRAM placement groups with a
//! `mirui-iram*` feature (see `write_rwtext_hook`). esp-hal
//! (`ESP_HAL_CONFIG_USE_RWTEXT_LD_HOOK=true` in .cargo/config.toml)
//! includes `rwtext_hook.x` unconditionally.

fn main() {
    linker_be_nice();
    write_rwtext_hook();
    // Keep linkall.x as the last linker script, matching esp_learn.
    println!("cargo:rustc-link-arg=-Tlinkall.x");
}

/// esp-hal includes this fragment inside `.rwtext` even when it is empty.
/// Keeping the code there charges `.rwdata_dummy` for the shared SRAM.
///
/// With a `mirui-iram*` feature the hook places the frame-path symbol
/// groups (BASE/FRAME/FAST below, copied from wsesp32-rs
/// targets/esp32s3-mirui-core/build.rs; board patterns adapted to
/// `esp::surface::BoardSurface` + the CPU1 display flush worker) into
/// IRAM so the per-step collect/render/flush path runs from SRAM
/// instead of paying flash-fetch latency every frame. Budget asserts
/// (24/64/104 KiB) fail the link loudly on overflow or symbol drift.
/// NOTE: wsesp32 also asserts stack >= 96 KiB at frame tier; omitted
/// here — this firmware's measured CPU0 stack peak is 54140 B; at
/// the BASE tier the span is 80488 B (26 KiB margin, memdump-
/// verified), and arena trades against that span 1:1. FRAME tier
/// was tried (46 KiB actual): first MP3 decode hung the board at
/// the 96 KiB arena it requires — see board.rs arena comment.
fn write_rwtext_hook() {
    use std::fmt::Write;
    println!("cargo:rerun-if-env-changed=ESP_HAL_CONFIG_USE_RWTEXT_LD_HOOK");
    let out_dir = std::env::var("OUT_DIR").expect("mirui-iram: OUT_DIR not set by Cargo");
    let mut hook = String::new();
    if cfg!(feature = "mirui-iram") {
        match std::env::var("ESP_HAL_CONFIG_USE_RWTEXT_LD_HOOK") {
            Ok(v) if v == "true" => {}
            other => panic!(
                "mirui-iram: feature enabled but the esp-hal rwtext hook is off \
                 (ESP_HAL_CONFIG_USE_RWTEXT_LD_HOOK={other:?}); .cargo/config.toml \
                 sets it — check the build cwd/config discovery"
            ),
        }
        println!("cargo:rustc-link-arg=-Wl,--require-defined=__mirui_iram_start");
        hook.push_str("__mirui_iram_start = .;\n");
        place(&mut hook, "base", BASE);
        let mut budget_kib = 24;
        if cfg!(feature = "mirui-iram-frame") {
            place(&mut hook, "frame", FRAME);
            budget_kib = 64;
        }
        if cfg!(feature = "mirui-iram-fast") {
            place(&mut hook, "fast", FAST);
            budget_kib = 104;
        }
        hook.push_str("__mirui_iram_end = .;\n");
        writeln!(
            hook,
            "ASSERT(__mirui_iram_end - __mirui_iram_start <= {budget_kib}K, \
             \"mirui-iram: exceeded {budget_kib} KiB budget\");"
        )
        .unwrap();
    }
    let hook_path = std::path::Path::new(&out_dir).join("rwtext_hook.x");
    std::fs::write(&hook_path, hook).unwrap_or_else(|e| {
        panic!("mirui-iram: cannot write {}: {e}", hook_path.display())
    });
    println!("cargo:rustc-link-search={out_dir}");
}

/// Keep Xtensa literal pools with their code. Match ordinary `.text._ZN…`
/// inputs only: `.text.unlikely.*` stays in Flash even for a whole module.
fn place(hook: &mut String, group: &str, patterns: &[&str]) {
    use std::fmt::Write;
    writeln!(hook, "__mirui_{group}_start = .;").unwrap();
    for pattern in patterns {
        writeln!(hook, "*(.literal.{pattern} .text.{pattern})").unwrap();
    }
    writeln!(hook, "__mirui_{group}_end = .;").unwrap();
    writeln!(
        hook,
        "ASSERT(__mirui_{group}_end > __mirui_{group}_start, \
         \"mirui-iram: no matches for {group}; check symbol names\");"
    )
    .unwrap();
}

// Symbol groups adapted from wsesp32's legacy-mangled `_ZN…17h*`
// patterns to this build's v0 mangling (`_RNv…`): leading `*` +
// length-prefixed path components, trailing `*` for hash/closure
// suffixes. Group asserts catch drift; per-pattern misses inside a
// group are silent, so keep patterns as tight as the v0 form allows.
const BASE: &[&str] = &[
    "*5mirui2ui13render_system5paint17draw_tree_content*",
    "*5mirui2ui13render_system5paint24draw_visible_tree_offset*",
    "*5mirui2ui13render_system5paint16draw_tree_offset*",
    "*5mirui2ui13render_system5paint12render_views*",
    "*5mirui2ui13render_system5paint18render_region_with*",
    "*5mirui2ui13render_system5paint20draw_prepared_region*",
    "*5mirui2ui13render_system5paint35first_visible_child_opaquely_covers*",
    "*5mirui2ui13render_system5paint20entity_opaque_covers*",
    "*5mirui2ui13render_system5paint12DrawStorages*",
    "*5mirui2ui13render_system5paint22prepare_paint_requests*",
    "*5mirui2ui13render_system6damage30try_collect_dirty_regions_into*",
    "*5mirui2ui13render_system6damage25acknowledge_painted_frame*",
    "*5mirui2ui13render_system6damage22visible_paint_coverage*",
    "*5mirui2ui13render_system6damage19prepare_dirty_rects*",
    "*5mirui2ui13render_system6damage26needs_geometry_preparation*",
    "*5mirui2ui13render_system6damage13visual_bounds*",
    "*5mirui2ui13render_system14prepared_paint13PreparedPaint14matching_views*",
    "*5mirui2ui4view8registry12ViewRegistry22reconcile_observations*",
];

// Frame scheduling, ECS reads and fills. Avoid pulling in the entire
// render_system (layout, text and offscreen planning) on a small target.
const FRAME: &[&str] = &[
    "*5mirui3app5frame*",
    "*5mirui3app6runner*",
    "*5mirui3ecs5world5World3get*",
    "*5mirui3ecs5world5World8resource*",
    "*5mirui3ecs5world5World12resource_mut*",
    "*5mirui3ecs5world5World7storage*",
    "*5mirui3ecs5world*component_storage*",
    "*5mirui3ecs5world*resource_value*",
    "*6render8backends2sw9rect_fill*",
    "*5mirui2ui13render_system14prepared_paint*",
];

// Additional hot-path samples: change tracking, view dispatch, board
// present path and the type checks shared by ECS lookups. Board
// patterns adapted from wsesp32's BoardSurface group to this
// firmware's `esp::surface::BoardSurface` + CPU1 flush worker.
const FAST: &[&str] = &[
    "*5mirui3ecs5world17resource_slot_mut*",
    "*5mirui3ecs5world5World19get_mut_with_change*",
    "*5mirui3ecs5world23record_component_change*",
    "*5mirui2ui5dirty*",
    "*5mirui2ui6branch*",
    "*5mirui2ui4view8registry*",
    "*5mirui2ui8bindings*",
    "*5mirui2ui7outputs9relations15OutputRelations9reconcile*",
    "*5mirui2ui9lifecycle*prepare*",
    "*5mirui2ui5state*",
    "*5mirui4core4time*",
    "*5mirui4anim18sync_delta_time_ms*",
    "*8backends2sw11SwRenderer*17poll_draw_request*",
    "*esp32_ws_driver_mirui3esp7surface12BoardSurface*invalidate_rect*",
    "*esp32_ws_driver_mirui3esp7surface12BoardSurface*submit_pending*",
    "*esp32_ws_driver_mirui3esp7surface12BoardSurface*ack_in_flight*",
    "*esp32_ws_driver_mirui3esp7surface12BoardSurface*flush*",
    "*esp32_ws_driver_mirui7drivers7display*flush_worker*",
    "*7esp_hal3spi6master*",
    "*4core3any7type_id*",
];

fn linker_be_nice() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() > 1 {
        let kind = &args[1];
        let what = &args[2];

        match kind.as_str() {
            "undefined-symbol" => match what.as_str() {
                "_defmt_timestamp" => {
                    eprintln!();
                    eprintln!("`defmt` not found - make sure `defmt.x` is added as a linker script and you have included `use defmt_rtt as _;`");
                    eprintln!();
                }
                "_stack_start" => {
                    eprintln!();
                    eprintln!("Is the linker script `linkall.x` missing?");
                    eprintln!();
                }
                "esp_wifi_preempt_enable"
                | "esp_wifi_preempt_yield_task"
                | "esp_wifi_preempt_task_create" => {
                    eprintln!();
                    eprintln!("`esp-wifi` has no scheduler enabled. Make sure the `builtin-scheduler` feature is enabled, or provide an external scheduler.");
                    eprintln!();
                }
                "embedded_test_linker_file_not_added_to_rustflags" => {
                    eprintln!();
                    eprintln!("`embedded-test` not found - make sure `embedded-test.x` is added as a linker script for tests");
                    eprintln!();
                }
                _ => (),
            },
            _ => {
                std::process::exit(1);
            }
        }

        std::process::exit(0);
    }

    println!(
        "cargo:rustc-link-arg=-Wl,--error-handling-script={}",
        std::env::current_exe().unwrap().display()
    );
}
