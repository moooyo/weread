//! Standalone zero-Slint native Kindle E-ink binary (`weread`).
//!
//! Uses a fast, zero-clap argument parser for minimal cold-start `.text`
//! footprint and runs directly atop `kindle-eink-ui`, `SharedAssetStore`,
//! and `weread`'s core modules.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use kindle_eink_ui::{
    DisplayBackend, EinkRuntime, HeadlessBackend, RefreshIntent, ThemeMetrics,
};
use kindle_hw::profile::DeviceProfile;
use kindle_hw::refresh_policy::{RefreshPolicyConfig, RefreshPreset};
use serde::Serialize;
use weread::eink_ui::{Action, AuxTab, EinkAppConfig, Screen, WereadEinkApp};

struct CliArgs {
    kindle: bool,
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
         \t--demo                    Seed and use isolated demonstration catalog\n\
         \t--offline                 Disable remote network requests\n\
         \t--screen <name>           Start screen: library|bookstore|search|detail|reader|auth|stats|settings|notes|sleep\n\
         \t--device <profile>        Device geometry: scribe|pw6 (default: scribe)\n\
         \t--data-dir <dir>          Application data directory\n\
         \t--capture <png>           Render screen headlessly and write 8-bit grayscale PNG\n\
         \t--bench-perf <json>       Measure first screen + 6 non-flashing reader page turns\n\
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
    first_screen_ms: f64,
    page_turns_ms: Vec<f64>,
    non_flashing_turns: usize,
    page_turn_avg_ms: f64,
    page_turn_median_ms: f64,
    page_turn_min_ms: f64,
    page_turn_max_ms: f64,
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
    // Frame 0: measure real first screen (including wait_for_complete).
    let _ = rt.render_frame(RefreshIntent::FastFirstScreen { fast_text: true })?;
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

    // Ensure reader has a multi-page book open if any readable book exists.
    let mut can_turn = rt.app().screen == Screen::Reader;
    if !can_turn {
        if let Some(book_id) = rt.app().first_readable_book_id() {
            let _ = rt.dispatch(Action::OpenReaderForBook {
                book_id,
                chapter_index: Some(0),
            })?;
            rt.backend_mut().wait_for_complete()?;
            can_turn = rt.app().screen == Screen::Reader && rt.app().reader.page_count() > 1;
        }
    }

    // Configure non-flashing cadence for the 6 measured page turns so full-refresh
    // flashes are excluded per Kindle performance timing rules.
    rt.set_refresh_policy(RefreshPolicyConfig {
        preset: RefreshPreset::Normal,
        reader_full_every: 20,
        ..RefreshPolicyConfig::default()
    });

    let mut page_turns_ms = Vec::with_capacity(6);
    let mut non_flashing_turns = 0usize;
    if can_turn {
        for step in 0..6 {
            let turn_start = Instant::now();
            let action =
                if step % 2 == 0 || rt.app().reader.page_index + 1 < rt.app().reader.page_count() {
                    Action::ReaderNextPage { swipe: None }
                } else {
                    Action::ReaderPrevPage { swipe: None }
                };
            let plan = rt.dispatch(action)?;
            rt.backend_mut().wait_for_complete()?;
            let elapsed_ms = turn_start.elapsed().as_secs_f64() * 1000.0;
            if !plan.flashing {
                non_flashing_turns += 1;
            }
            page_turns_ms.push(elapsed_ms);
        }
    }

    let mut sorted = page_turns_ms.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let sum: f64 = page_turns_ms.iter().sum();
    let avg = if page_turns_ms.is_empty() {
        0.0
    } else {
        sum / (page_turns_ms.len() as f64)
    };
    let median = if sorted.is_empty() {
        0.0
    } else {
        let mid = sorted.len() / 2;
        if sorted.len() % 2 == 0 {
            (sorted[mid - 1] + sorted[mid]) * 0.5
        } else {
            sorted[mid]
        }
    };
    let min = sorted.first().copied().unwrap_or(0.0);
    let max = sorted.last().copied().unwrap_or(0.0);

    let report = PerfBenchReport {
        binary: "weread",
        mode,
        device: rt.theme().profile.id(),
        screen: if screen_arg.is_empty() {
            "library".to_owned()
        } else {
            screen_arg.to_owned()
        },
        first_screen_ms,
        page_turns_ms,
        non_flashing_turns,
        page_turn_avg_ms: avg,
        page_turn_median_ms: median,
        page_turn_min_ms: min,
        page_turn_max_ms: max,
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
        "weread bench ({mode}, {}): first_screen={:.2}ms, page_turn_avg={:.2}ms (median={:.2}ms)",
        report.device, first_screen_ms, avg, median
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn run_kindle_mode(t0: Instant, args: &CliArgs, config: EinkAppConfig) -> Result<()> {
    use kindle_eink_ui::{
        EvdevTouchReader, EventLoopCore, KindleFbBackend, Rotation, run_kindle_event_loop,
    };
    use kindle_hw::supervisor_sock::SupervisorSockEndpoint;

    let backend = KindleFbBackend::open(2).context("open Kindle /dev/fb0 EPDC backend")?;
    let obs = backend.observation();
    let detected_profile = args
        .device
        .or_else(|| DeviceProfile::from_native_framebuffer(obs.xres, obs.yres))
        .unwrap_or_else(|| {
            if obs.xres.max(obs.yres) >= 2000 {
                DeviceProfile::Scribe
            } else {
                DeviceProfile::Paperwhite6
            }
        });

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
    let rt = EinkRuntime::new(app, backend, theme)
        .with_fonts(fonts)
        .with_refresh_policy(policy);

    if let Some(ref bench_path) = args.bench_perf {
        return run_bench_with_backend(t0, "kindle", &args.screen, rt, bench_path);
    }

    let mut core = EventLoopCore::new(rt)?
        .with_initial_refresh_intent(RefreshIntent::FastFirstScreen { fast_text: true })
        .with_sleep_cover_hook(|runtime, allow_cover| {
            if allow_cover && runtime.app().preferences.sleep_cover {
                runtime.app_mut().enter_sleep_cover();
                let _ = runtime.render_frame(RefreshIntent::CleanFlash)?;
                runtime.backend_mut().wait_for_complete()?;
                runtime.app_mut().exit_sleep_cover();
                Ok(true)
            } else {
                Ok(false)
            }
        });

    core.timers_mut()
        .schedule_after(2, Duration::from_millis(16), Action::WarmStartupDeferred);

    if let Some(ms) = args.exit_after_ms {
        core.timers_mut()
            .schedule_after(1, Duration::from_millis(ms), Action::Quit);
    }

    let mut touch = EvdevTouchReader::discover(obs.xres, obs.yres)?;
    let supervisor = SupervisorSockEndpoint::from_env()?;
    run_kindle_event_loop(&mut core, touch.as_mut(), supervisor.as_ref())?;
    let glyph_cache_path = core.runtime().app().data_dir.join("eink-glyph-cache.bin");
    let fp = core.runtime().app().font_fingerprint;
    if fp != 0 && core.runtime().fonts().atlas().misses() > 0 {
        let _ = core
            .runtime()
            .fonts()
            .save_warm_cache(&glyph_cache_path, fp, 256);
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn run_kindle_mode(_t0: Instant, _args: &CliArgs, _config: EinkAppConfig) -> Result<()> {
    bail!("--kindle mode is only supported on Linux Kindle targets");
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
            "Rendered initial {} screen headlessly for {} ({}x{}). Pass --capture <png>, --bench-perf <json>, or --kindle.",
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
    } else {
        run_headless_mode(t0, &args, config)
    }
}
