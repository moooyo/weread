//! Standalone zero-Slint native Kindle E-ink binary (`weread`).
//!
//! Uses a fast, zero-clap argument parser for minimal cold-start `.text`
//! footprint and runs directly atop `kindle-eink-ui`, `kindle-book-kit`,
//! `SharedFontBundle`, and `weread`'s core modules.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use kindle_bench::{ContinuousTurnOutcome, TurnCacheStatus, measure_continuous_turns};
use kindle_eink_ui::{
    DisplayBackend, EinkRuntime, HeadlessBackend, PreviewConfig, RefreshIntent,
    serve_preview_with_event_loop,
};
use kindle_hw::profile::DeviceProfile;
use kindle_hw::refresh_policy::{RefreshPolicyConfig, RefreshPreset};
use serde::Serialize;
use weread::eink_ui::{Action, AuxTab, EinkAppConfig, Screen, WereadEinkApp};

struct CliArgs {
    kindle: bool,
    preview: bool,
    preview_addr: String,
    demo: bool,
    offline: bool,
    screen: String,
    device: Option<DeviceProfile>,
    data_dir: Option<PathBuf>,
    capture: Option<PathBuf>,
    bench_perf: Option<PathBuf>,
    exit_after_ms: Option<u64>,
    show_help: bool,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            kindle: false,
            preview: false,
            preview_addr: "127.0.0.1:7878".to_owned(),
            demo: false,
            offline: false,
            screen: String::new(),
            device: None,
            data_dir: None,
            capture: None,
            bench_perf: None,
            exit_after_ms: None,
            show_help: false,
        }
    }
}

fn parse_args() -> Result<CliArgs> {
    let mut args = CliArgs::default();
    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--kindle" => args.kindle = true,
            "--preview" => args.preview = true,
            "--preview-addr" => {
                let val = it.next().context("missing value for --preview-addr")?;
                args.preview = true;
                args.preview_addr = val;
            }
            "--demo" => args.demo = true,
            "--offline" => args.offline = true,
            "--help" | "-h" => args.show_help = true,
            "--screen" => {
                let val = it.next().context("missing value for --screen")?;
                if Screen::parse(&val).is_none() {
                    bail!("unsupported --screen value: {val}");
                }
                args.screen = val;
            }
            "--device" => {
                let val = it.next().context("missing value for --device")?;
                let profile = DeviceProfile::parse(&val)
                    .with_context(|| format!("unsupported --device value: {val}"))?;
                args.device = Some(profile);
            }
            "--data-dir" => {
                let val = it.next().context("missing value for --data-dir")?;
                args.data_dir = Some(PathBuf::from(val));
            }
            "--capture" => {
                let val = it.next().context("missing value for --capture")?;
                args.capture = Some(PathBuf::from(val));
            }
            "--bench-perf" => {
                let val = it.next().context("missing value for --bench-perf")?;
                args.bench_perf = Some(PathBuf::from(val));
            }
            "--exit-after-ms" => {
                let val = it.next().context("missing value for --exit-after-ms")?;
                let ms: u64 = val
                    .parse()
                    .with_context(|| format!("invalid --exit-after-ms value: {val}"))?;
                args.exit_after_ms = Some(ms);
            }
            other => bail!("unknown argument: {other}"),
        }
    }
    Ok(args)
}

fn print_help() {
    println!(
        "weread - Zero-Slint native Kindle E-ink reading application\n\
         \n\
         USAGE:\n\
         \tweread [OPTIONS]\n\
         \n\
         OPTIONS:\n\
         \t--kindle                  Use native Linux /dev/fb0 EPDC + evdev + supervisor IPC\n\
         \t--preview                 Serve interactive HTML5 desktop E-ink previewer (127.0.0.1:7878)\n\
         \t--preview-addr <addr>     Serve desktop previewer on custom host:port\n\
         \t--demo                    Seed and use isolated demonstration catalog\n\
         \t--offline                 Disable remote network requests\n\
         \t--screen <name>           Start screen: library|bookstore|search|detail|reader|auth|stats|settings|notes|sleep\n\
         \t--device <profile>        Device geometry: scribe|pw6 (default: scribe)\n\
         \t--data-dir <dir>          Application data directory\n\
         \t--capture <png>           Render screen headlessly and write 8-bit grayscale PNG\n\
         \t--bench-perf <json>       Measure first screen + honest un-prewarmed continuous page turns\n\
         \t--exit-after-ms <ms>      Exit event loop after N milliseconds\n\
         \t-h, --help                Show this help message"
    );
}

fn default_data_dir(kindle: bool) -> PathBuf {
    if let Ok(home) = env::var("WEREAD_HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join("data");
    }
    if kindle {
        PathBuf::from("/mnt/us/weread/data")
    } else {
        env::temp_dir().join("weread-data")
    }
}

fn apply_aux_subtab(app: &mut WereadEinkApp, screen_arg: &str) {
    match screen_arg.trim().to_ascii_lowercase().as_str() {
        "notes" => {
            app.aux_tab = AuxTab::Notes;
            app.reload_auxiliary_data();
        }
        "stats" | "statistics" => {
            app.aux_tab = AuxTab::Statistics;
            app.reload_auxiliary_data();
        }
        "settings" | "profile" => {
            app.aux_tab = AuxTab::Settings;
            app.reload_auxiliary_data();
        }
        _ => {}
    }
}

#[derive(Serialize)]
struct PerfBenchReport {
    binary: &'static str,
    mode: &'static str,
    device: &'static str,
    screen: String,
    after_open_ms: f64,
    first_screen_submit_ms: f64,
    first_screen_ms: f64,
    prewarmed_before_bench: bool,
    total_turns: usize,
    non_flashing_turns: usize,
    full_refresh_turns: usize,
    warm_hit_count: usize,
    cold_miss_count: usize,
    page_turn_render_p50_ms: f64,
    page_turn_p50_ms: f64,
    page_turn_p95_ms: f64,
    page_turn_mean_ms: f64,
    page_turn_avg_ms: f64,
    page_turn_median_ms: f64,
    page_turn_min_ms: f64,
    page_turn_max_ms: f64,
    page_turns_ms: Vec<f64>,
    fast_page_turn_p50_ms: f64,
    fast_page_turn_waveform: String,
    fonts_source: String,
    shared_store_root: String,
}

fn run_bench_with_backend<B: DisplayBackend>(
    t0: Instant,
    mode: &'static str,
    screen_arg: &str,
    mut rt: EinkRuntime<WereadEinkApp, B>,
    out_path: &PathBuf,
) -> Result<()> {
    let after_open_ms = t0.elapsed().as_secs_f64() * 1000.0;
    // Frame 0: measure real first screen (both CPU submit and full EPDC complete).
    let _ = rt.render_frame(RefreshIntent::FastFirstScreen { fast_text: true })?;
    let first_screen_submit_ms = t0.elapsed().as_secs_f64() * 1000.0;
    rt.backend_mut().wait_for_complete()?;
    let first_screen_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Persist warm Frame #1 UI glyphs so subsequent launches skip skrifa
    // rasterization on the library header and visible titles.
    let glyph_cache_path = rt.app().data_dir.join("eink-glyph-cache.bin");
    if rt.app().font_fingerprint != 0 && rt.fonts().atlas().misses() > 0 {
        let _ = rt
            .fonts()
            .save_warm_cache(&glyph_cache_path, rt.app().font_fingerprint, 256);
    }

    // Record startup hot pages for subsequent cold boots (`KHOT0001`).
    let hot_pages_path = rt.app().data_dir.join("hot-pages.v1");
    let _ = weread::hot_pages::record_self_if_needed(&hot_pages_path);

    // Ensure reader has a multi-page book open if any readable book exists.
    let mut can_turn = rt.app().screen == Screen::Reader;
    if !can_turn
        && let Some(book_id) = rt.app().first_readable_book_id()
    {
        let _ = rt.dispatch(Action::OpenReaderForBook {
            book_id,
            chapter_index: Some(0),
        })?;
        rt.backend_mut().wait_for_complete()?;
        can_turn = rt.app().screen == Screen::Reader;
    }
    if can_turn {
        let theme = *rt.theme();
        rt.app_mut().ensure_multi_page_bench_chapter(&theme);
        let _ = rt.render_frame(RefreshIntent::UiNormal)?;
        rt.backend_mut().wait_for_complete()?;
        can_turn = rt.app().reader.page_count() > 1;
    }

    // Configure non-flashing cadence for continuous turns so full-refresh
    // flashes are excluded per Kindle performance timing rules.
    rt.set_refresh_policy(RefreshPolicyConfig {
        preset: RefreshPreset::Normal,
        reader_full_every: 20,
        ..RefreshPolicyConfig::default()
    });

    let turn_count = if can_turn { 10 } else { 0 };
    let mut render_samples_ms: Vec<f64> = Vec::with_capacity(turn_count);
    let continuous = measure_continuous_turns(
        format!("weread-{mode}"),
        turn_count,
        &mut rt,
        |runtime| {
            // Honest continuous-turn rule: reset in-memory caches immediately
            // before turn 0 (zero pre-bench prewarming).
            runtime.app_mut().covers.clear_memory();
            runtime.app_mut().reader.clear_prelayout_cache();
            runtime.fonts_mut().atlas_mut().clear();
        },
        |runtime, _step| {
            let misses_before = runtime.fonts().atlas().misses();
            let action =
                if runtime.app().reader.page_index() + 1 < runtime.app().reader.page_count() {
                    Action::ReaderNextPage { swipe: None }
                } else {
                    Action::ReaderPrevPage { swipe: None }
                };
            let turn_t0 = Instant::now();
            let flashing = match runtime.dispatch(action) {
                Ok(plan) => {
                    render_samples_ms.push(turn_t0.elapsed().as_secs_f64() * 1000.0);
                    let _ = runtime.backend_mut().wait_for_complete();
                    plan.flashing
                }
                Err(_) => false,
            };
            let misses_after = runtime.fonts().atlas().misses();
            let cache_status = if misses_after > misses_before {
                TurnCacheStatus::ColdMiss
            } else {
                TurnCacheStatus::WarmHit
            };
            ContinuousTurnOutcome {
                cache_status,
                is_full_refresh: flashing,
            }
        },
    );

    // Measure 6 consecutive Fast-preset turns (`RefreshPreset::Fast`).
    let mut fast_ms: Vec<f64> = Vec::new();
    let mut fast_waveform = String::from("None");
    if can_turn {
        rt.set_refresh_policy(RefreshPolicyConfig {
            preset: RefreshPreset::Fast,
            reader_full_every: 20,
            ..RefreshPolicyConfig::default()
        });
        for _ in 0..6 {
            let action = if rt.app().reader.page_index() > 0 {
                Action::ReaderPrevPage { swipe: None }
            } else {
                Action::ReaderNextPage { swipe: None }
            };
            let ft0 = Instant::now();
            let plan = rt.dispatch(action)?;
            rt.backend_mut().wait_for_complete()?;
            if !plan.flashing {
                fast_ms.push(ft0.elapsed().as_secs_f64() * 1000.0);
                fast_waveform = format!("{:?}", plan.waveform);
            }
        }
    }
    fast_ms.sort_by(|a, b| a.total_cmp(b));
    let fast_p50 = if fast_ms.is_empty() {
        0.0
    } else {
        fast_ms[fast_ms.len() / 2]
    };

    render_samples_ms.sort_by(|a, b| a.total_cmp(b));
    let render_p50 = if render_samples_ms.is_empty() {
        0.0
    } else {
        render_samples_ms[render_samples_ms.len() / 2]
    };

    rt.app_mut().flush_reader_progress_local();

    let page_turns_ms: Vec<f64> = continuous.samples.iter().map(|s| s.complete_ms).collect();
    let min_ms = page_turns_ms
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    let min_ms = if min_ms.is_finite() { min_ms } else { 0.0 };
    let p50 = continuous.p50_ms.unwrap_or(0.0);
    let p95 = continuous.p95_ms.unwrap_or(0.0);
    let max_ms = continuous.max_ms.unwrap_or(0.0);
    let mean = continuous.mean_ms.unwrap_or(0.0);

    let report = PerfBenchReport {
        binary: "weread",
        mode,
        device: rt.theme().profile.id(),
        screen: if screen_arg.is_empty() {
            "library".to_owned()
        } else {
            screen_arg.to_owned()
        },
        after_open_ms,
        first_screen_submit_ms,
        first_screen_ms,
        prewarmed_before_bench: continuous.prewarmed_before_bench,
        total_turns: continuous.total_turns,
        non_flashing_turns: continuous.non_flashing_turns,
        full_refresh_turns: continuous.full_refresh_turns,
        warm_hit_count: continuous.warm_hit_count,
        cold_miss_count: continuous.cold_miss_count,
        page_turn_render_p50_ms: render_p50,
        page_turn_p50_ms: p50,
        page_turn_p95_ms: p95,
        page_turn_mean_ms: mean,
        page_turn_avg_ms: mean,
        page_turn_median_ms: p50,
        page_turn_min_ms: min_ms,
        page_turn_max_ms: max_ms,
        page_turns_ms,
        fast_page_turn_p50_ms: fast_p50,
        fast_page_turn_waveform: fast_waveform,
        fonts_source: rt.app().font_source_label.clone(),
        shared_store_root: rt.app().shared_store_root.display().to_string(),
    };

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(&report)?;
    fs::write(out_path, json)?;
    println!(
        "weread bench ({mode}, {}): first_screen={:.2}ms (open={:.2}ms, submit={:.2}ms), p50={:.2}ms (render={:.2}ms), p95={:.2}ms, fast_{}={:.2}ms (warm={}, cold={})",
        report.device,
        first_screen_ms,
        after_open_ms,
        first_screen_submit_ms,
        p50,
        render_p50,
        p95,
        report.fast_page_turn_waveform,
        fast_p50,
        report.warm_hit_count,
        report.cold_miss_count
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn rasterize_saved_strokes(
    surface: &mut kindle_eink_ui::PhysicalSurface<'_>,
    strokes: &[kindle_eink_ui::StylusStroke],
    damage_rects: &[kindle_hw::refresh::PhysicalRect],
) -> Option<kindle_hw::refresh::PhysicalRect> {
    use kindle_eink_ui::align_rect_4px;
    use kindle_hw::refresh::PhysicalRect;

    if strokes.is_empty() || damage_rects.is_empty() {
        return None;
    }
    let w = surface.width();
    let h = surface.height();
    let mut union: Option<PhysicalRect> = None;

    for stroke in strokes {
        let Some(bounds) = stroke.bounds() else {
            continue;
        };
        let hits = damage_rects.iter().any(|r| {
            let ax1 = i64::from(bounds.x) + i64::from(bounds.width);
            let ay1 = i64::from(bounds.y) + i64::from(bounds.height);
            let bx1 = i64::from(r.x) + i64::from(r.width);
            let by1 = i64::from(r.y) + i64::from(r.height);
            i64::from(bounds.x) < bx1
                && i64::from(r.x) < ax1
                && i64::from(bounds.y) < by1
                && i64::from(r.y) < ay1
        });
        if !hits {
            continue;
        }
        let min_d = f32::from(stroke.min_width_q2) * 0.25;
        let max_d = f32::from(stroke.max_width_q2).max(f32::from(stroke.min_width_q2)) * 0.25;
        let luma = stroke.ink_luma;
        for pair in stroke.points.windows(2) {
            let (p0, p1) = (pair[0], pair[1]);
            let dx = (p1.x - p0.x) as f32;
            let dy = (p1.y - p0.y) as f32;
            let steps = dx.hypot(dy).ceil().max(1.0) as i32;
            let t_p = if stroke.max_pressure == 0 {
                0.5
            } else {
                (f32::from(p1.pressure) / f32::from(stroke.max_pressure)).clamp(0.0, 1.0)
            };
            let radius = (((min_d + (max_d - min_d) * t_p) * 0.5).ceil() as i32).max(1);
            for s in 0..=steps {
                let frac = (s as f32) / (steps as f32);
                let cx = p0.x + (dx * frac).round() as i32;
                let cy = p0.y + (dy * frac).round() as i32;
                for oy in -radius..=radius {
                    for ox in -radius..=radius {
                        if ox * ox + oy * oy <= radius * radius {
                            surface.put_luma(cx + ox, cy + oy, luma);
                        }
                    }
                }
            }
        }
        let aligned = align_rect_4px(bounds, w, h);
        if aligned.width > 0 && aligned.height > 0 {
            union = Some(match union {
                Some(prev) => prev.union(aligned),
                None => aligned,
            });
        }
    }
    union
}

#[cfg(target_os = "linux")]
fn run_kindle_mode(t0: Instant, args: &CliArgs, config: EinkAppConfig) -> Result<()> {
    use std::sync::Arc;
    use std::time::Duration;

    use kindle_book_kit::AnnotationPageKey;
    use kindle_eink_ui::{
        DamageRegion, EventLoopCore, FrontlightControl, InkFastPathConfig, KindleRunConfig,
        Rotation, StylusTool, SurfaceClass, SysfsFrontlightBackend, ThemeMetrics,
        open_hardware_with_supervisor, run_kindle_event_loop_with_stylus,
    };
    use kindle_hw::frontlight::LightCapabilities;
    use kindle_hw::refresh::RefreshWaveform;

    let run_cfg = KindleRunConfig::default();
    let mut hw =
        open_hardware_with_supervisor(&run_cfg).context("open Kindle hardware via supervisor")?;
    let obs = hw.backend.observation();
    let detected_profile = args.device.unwrap_or(hw.profile);

    let mut effective_cfg = config;
    effective_cfg.profile = detected_profile;

    let (mut app, fonts, mut theme) = WereadEinkApp::open(effective_cfg, true)?;
    apply_aux_subtab(&mut app, &args.screen);

    let landscape = matches!(
        Rotation::from_fb_rotate(obs.rotation),
        Rotation::Deg90 | Rotation::Deg270
    );
    if landscape {
        theme = ThemeMetrics::for_profile_oriented(detected_profile, true, theme.dark_surface);
    }

    let policy = app.refresh_policy_config();
    let rt = EinkRuntime::new(app, hw.backend, theme)
        .with_fonts(fonts)
        .with_refresh_policy(policy);

    if let Some(ref bench_path) = args.bench_perf {
        return run_bench_with_backend(t0, "kindle", &args.screen, rt, bench_path);
    }

    let frontlight_ctrl = match SysfsFrontlightBackend::discover() {
        Some(sysfs_backend) => {
            let caps = sysfs_backend.capabilities();
            FrontlightControl::with_worker(caps, Arc::new(sysfs_backend))
                .unwrap_or_else(|_| FrontlightControl::new(caps))
        }
        None => FrontlightControl::new(LightCapabilities::from_profile(detected_profile.name())),
    };

    let mut last_ink_key: Option<AnnotationPageKey> = None;
    let mut committed_stroke_count: usize = 0;

    let mut core = EventLoopCore::new(rt)?
        .with_frontlight(frontlight_ctrl)
        .with_initial_refresh_intent(RefreshIntent::FastFirstScreen { fast_text: true })
        .with_sleep_cover_hook(|runtime, allow_cover| {
            if allow_cover && runtime.app().preferences.sleep_cover {
                runtime.app_mut().enter_sleep_cover();
                let _ = runtime.render_frame(RefreshIntent::CleanFlash)?;
                runtime.backend_mut().wait_for_complete()?;
                runtime.app_mut().exit_sleep_cover();
                Ok(true)
            } else {
                runtime.app_mut().flush_reader_progress_local();
                Ok(false)
            }
        })
        .with_ink_overlay_hook(move |runtime, ink, plan| {
            // 1. Commit any newly completed strokes from `InkFastPath` into `InkAnnotationStore`.
            if let Some(ref prev_key) = last_ink_key {
                let strokes = ink.strokes();
                if strokes.len() > committed_stroke_count {
                    for stroke in &strokes[committed_stroke_count..] {
                        match stroke.tool {
                            StylusTool::Pen => {
                                runtime
                                    .app_mut()
                                    .reader
                                    .ink_store
                                    .add_stroke(prev_key.clone(), stroke.clone());
                            }
                            StylusTool::Rubber => {
                                if let Some(bounds) = stroke.bounds() {
                                    runtime
                                        .app_mut()
                                        .reader
                                        .ink_store
                                        .erase_strokes_in_rect(prev_key, bounds);
                                }
                            }
                        }
                    }
                    committed_stroke_count = strokes.len();
                }
            }

            // 2. Track active reader page key (only overlay ink when reader chrome is hidden).
            let current_key = if runtime.app().screen == Screen::Reader
                && !runtime.app().reader.chrome_visible
            {
                runtime.app().reader.current_annotation_key()
            } else {
                None
            };

            if current_key != last_ink_key {
                ink.clear();
                committed_stroke_count = 0;
                last_ink_key = current_key.clone();
            }

            // 3. Always replay persisted strokes from `InkAnnotationStore` AND live
            // strokes from `InkFastPath` over re-rendered UI tiles.
            if let Some(ref key) = current_key {
                let damage_rects = plan.active_rects();
                let saved_strokes = runtime.app().reader.ink_store.strokes(key).to_vec();
                if !saved_strokes.is_empty() {
                    let saved_rect = {
                        let mut surface = runtime.backend_mut().surface_mut();
                        rasterize_saved_strokes(&mut surface, &saved_strokes, damage_rects)
                    };
                    if let Some(rect) = saved_rect {
                        let region = DamageRegion {
                            rect,
                            class: SurfaceClass::UiGray,
                            waveform: RefreshWaveform::Gl16,
                            flashing: false,
                            animation: None,
                        };
                        runtime.backend_mut().present_direct_region(&region)?;
                    }
                }

                let live_req = {
                    let mut surface = runtime.backend_mut().surface_mut();
                    ink.replay_strokes_over_rects(&mut surface, damage_rects, None)
                };
                if let Some(req) = live_req {
                    let region = req.to_damage_region();
                    runtime.backend_mut().present_direct_region(&region)?;
                }
            }
            Ok(())
        });

    if hw.stylus.is_some() {
        core.enable_ink_fast_path(InkFastPathConfig::default());
    }

    if let Some(ref hello) = hw.initial_hello {
        let _ = core.handle_supervisor_message(hello);
    }

    // Attach `AppProxy` so async WeRead backend jobs wake `poll(2)` immediately.
    let proxy = core.proxy();
    core.runtime().app().attach_proxy(proxy);

    core.timers_mut()
        .schedule_after(2, Duration::from_millis(16), Action::WarmStartupDeferred);

    if let Some(ms) = args.exit_after_ms {
        core.timers_mut()
            .schedule_after(1, Duration::from_millis(ms), Action::Quit);
    }

    run_kindle_event_loop_with_stylus(
        &mut core,
        hw.touch.as_mut(),
        hw.stylus.as_mut(),
        hw.supervisor.as_ref(),
    )?;

    // Flush any remaining dirty reading progress and Scribe EMR ink annotations.
    core.runtime_mut().app_mut().flush_reader_progress_local();

    // Persist warm Frame #1 glyph cache (`eink-glyph-cache.bin`).
    let glyph_cache_path = core.runtime().app().data_dir.join("eink-glyph-cache.bin");
    let fp = core.runtime().app().font_fingerprint;
    if fp != 0 && core.runtime().fonts().atlas().misses() > 0 {
        let _ = core
            .runtime()
            .fonts()
            .save_warm_cache(&glyph_cache_path, fp, 256);
    }

    // Record `KHOT0001` startup hot pages (`hot-pages.v1`) on clean exit.
    let hot_pages_path = core.runtime().app().data_dir.join("hot-pages.v1");
    let _ = weread::hot_pages::record_self_if_needed(&hot_pages_path);

    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn run_kindle_mode(_t0: Instant, _args: &CliArgs, _config: EinkAppConfig) -> Result<()> {
    bail!("--kindle mode is only supported on Linux Kindle targets");
}

fn run_preview_mode(args: &CliArgs, config: EinkAppConfig) -> Result<()> {
    use std::time::Duration;

    let profile = config.profile;
    let (mut app, fonts, theme) = WereadEinkApp::open(config, true)?;
    apply_aux_subtab(&mut app, &args.screen);
    let policy = app.refresh_policy_config();

    let preview_cfg = PreviewConfig {
        bind_addr: args.preview_addr.clone(),
        initial_profile: profile,
        initial_dark_mode: theme.dark_surface,
        initial_landscape: theme.landscape,
    };
    let exit_after_ms = args.exit_after_ms;
    serve_preview_with_event_loop(app, fonts, preview_cfg, move |core| {
        core.runtime_mut().set_refresh_policy(policy);
        let proxy = core.proxy();
        core.runtime_mut().app_mut().attach_proxy(proxy);
        core.timers_mut()
            .schedule_after(2, Duration::from_millis(16), Action::WarmStartupDeferred);
        if let Some(ms) = exit_after_ms {
            core.timers_mut()
                .schedule_after(1, Duration::from_millis(ms), Action::Quit);
        }
    })
    .context("run desktop preview server")?;
    Ok(())
}

fn run_headless_mode(t0: Instant, args: &CliArgs, config: EinkAppConfig) -> Result<()> {
    let profile = config.profile;
    let (mut app, fonts, theme) = WereadEinkApp::open(config, true)?;
    apply_aux_subtab(&mut app, &args.screen);

    let backend = match profile {
        DeviceProfile::Scribe | DeviceProfile::Scribe2 | DeviceProfile::Scribe3 => {
            HeadlessBackend::new_ksc()
        }
        _ => HeadlessBackend::new_kpw6(),
    };
    let policy = app.refresh_policy_config();
    let mut rt = EinkRuntime::new(app, backend, theme)
        .with_fonts(fonts)
        .with_refresh_policy(policy);

    if let Some(ref bench_path) = args.bench_perf {
        return run_bench_with_backend(t0, "headless", &args.screen, rt, bench_path);
    }

    let _ = rt.render_frame(RefreshIntent::Auto)?;
    if let Some(ref capture_path) = args.capture {
        rt.backend().write_png(capture_path)?;
        println!("Captured {} PNG to {}", profile.id(), capture_path.display());
    } else {
        println!(
            "Rendered initial {} screen headlessly for {} ({}x{}). Pass --preview, --capture <png>, --bench-perf <json>, or --kindle.",
            if args.screen.is_empty() {
                "library"
            } else {
                args.screen.as_str()
            },
            profile.id(),
            rt.theme().logical_width,
            rt.theme().logical_height
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    let t0 = Instant::now();
    let args = parse_args()?;
    if args.show_help {
        print_help();
        return Ok(());
    }

    let profile = args.device.unwrap_or(DeviceProfile::Scribe);
    let data_dir = args
        .data_dir
        .clone()
        .unwrap_or_else(|| default_data_dir(args.kindle));
    let _diag_guard = kindle_diag::init_app_diagnostics(
        &data_dir,
        "weread",
        env!("CARGO_PKG_VERSION"),
        option_env!("GIT_SHA").unwrap_or("dev"),
    );
    let initial_screen = Screen::parse(&args.screen).unwrap_or(Screen::Library);

    let config = EinkAppConfig {
        data_dir,
        profile,
        demo: args.demo,
        offline: args.offline,
        initial_screen,
    };

    if args.kindle {
        run_kindle_mode(t0, &args, config)
    } else if args.preview {
        run_preview_mode(&args, config)
    } else {
        run_headless_mode(t0, &args, config)
    }
}
