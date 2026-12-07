//! Standalone offline desktop fixture runner. This is not a product entry point.

#![recursion_limit = "256"]

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use flate2::read::GzDecoder;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use slint::{ComponentHandle, Model, fontique_010::fontique};
use weread::{
    app::{App, AppOptions, FontRecord, model},
    i18n,
    platform::{self, DeviceProfile, Platform},
    preferences::{AppPreferences, ImageDithering},
    reader::TextMetrics,
    ui::{
        AppWindow, ArticleModel, AuxiliaryModel, DetailModel, DetailReview, LibraryModel,
        LoginModel, ReaderModel, SearchModel, ShellModel, SleepScreenModel, Theme,
    },
};

const MAX_FONT_BYTES: u64 = 64 * 1024 * 1024;
const SLEEP_COVER_SIZE: (u32, u32) = (300, 450);
const RAMP_SIZE: (u32, u32) = (1024, 256);
const RAMP_FORMAT: &str = "weread-offline-gray8-ramp-v1";
const PERFORMANCE_FORMAT: &str = "weread-reader-image-performance-v1";
const PERFORMANCE_SOURCE_FORMAT: &str = "weread-offline-perf05-images-v1";
const PERFORMANCE_COVER_URL: &str = "https://example.invalid/perf05-cover.png";

#[derive(Parser)]
#[command(about = "Render isolated offline UI states with observable public models")]
struct Arguments {
    #[arg(long)]
    source_dir: Option<PathBuf>,
    #[arg(long, default_value = "pw6")]
    device: DeviceProfile,
    #[arg(long, default_value = "library")]
    screen: String,
    #[arg(long)]
    data_dir: PathBuf,
    #[arg(long)]
    capture: Option<PathBuf>,
    #[arg(long)]
    actions: Option<PathBuf>,
    /// Accepted for command compatibility; fixture mode always uses demo data.
    #[arg(long)]
    demo: bool,
    /// Accepted for command compatibility; fixture mode always disables networking.
    #[arg(long)]
    offline: bool,
    #[arg(long, default_value_t = 1_200)]
    exit_after_ms: u64,
    #[arg(long, value_parser = ["login-qr", "login-loading", "login-expired", "login-code", "login-code-empty", "detail-reviews", "detail-notes", "detail-download", "detail-downloading", "article-qr", "sleep-cover", "sleep-title", "sleep-neutral", "image-processing-default", "image-processing-software", "image-processing-hardware", "image-processing-persisted"])]
    fixture: Option<String>,
    /// Create only public synthetic current-layout data for a separate offline process.
    #[arg(long)]
    seed_image_ramp_only: bool,
    /// A complete current preference snapshot; never a legacy payload patch.
    #[arg(long, value_parser = ["off", "software", "hardware"])]
    image_method: Option<String>,
    /// Eight public Perf05 PNG members, extracted by the remote verifier.
    #[arg(long)]
    performance_images: Option<PathBuf>,
    /// Export real dispatch/tick samples and prepared-model checkpoints.
    #[arg(long)]
    performance_report: Option<PathBuf>,
    #[arg(long, default_value = "candidate")]
    performance_label: String,
    #[arg(long, default_value = "full", value_parser = ["full", "thumbnail", "none"])]
    performance_cover: String,
    /// Seed only a fresh public performance directory without opening a window.
    #[arg(long)]
    seed_performance_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Action {
    at_ms: u64,
    section: String,
    action: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    label: String,
}

#[derive(Clone, PartialEq, Eq)]
struct ReaderTarget {
    chapter: String,
    page: i32,
    images: Vec<String>,
}

struct PendingPerformanceAction {
    index: usize,
    started: Instant,
    target: Option<ReaderTarget>,
}

struct PerformanceRecorder {
    started: Instant,
    attach_us: u64,
    initial_ready_us: Option<u64>,
    initial_target: Option<ReaderTarget>,
    dispatches: Vec<Value>,
    ticks: Vec<Value>,
    checkpoints: Vec<Value>,
    pending: Option<PendingPerformanceAction>,
}

fn elapsed_us(started: Instant) -> u64 {
    started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
}

fn reader_target(ui: &AppWindow) -> Option<ReaderTarget> {
    if ui.global::<ShellModel>().get_route().as_str() != "reader" {
        return None;
    }
    let reader = ui.global::<ReaderModel>();
    Some(ReaderTarget {
        chapter: reader.get_chapter_title().to_string(),
        page: reader.get_page(),
        images: reader
            .get_images()
            .iter()
            .map(|row| row.id.to_string())
            .collect(),
    })
}

fn target_ready(ui: &AppWindow, target: &Option<ReaderTarget>) -> bool {
    reader_target(ui).as_ref() == target.as_ref()
        && ui
            .global::<ReaderModel>()
            .get_images()
            .iter()
            .all(|row| row.loaded)
}

fn compact_reader_state(ui: &AppWindow) -> Value {
    let reader = ui.global::<ReaderModel>();
    json!({
        "route": ui.global::<ShellModel>().get_route().to_string(),
        "chapter": reader.get_chapter_title().to_string(),
        "page": reader.get_page(), "page_count": reader.get_page_count(),
        "show_heading": reader.get_show_heading(), "menu": reader.get_menu(),
        "images": reader.get_images().iter().map(|row| json!({
            "id": row.id.to_string(), "loaded": row.loaded,
            "y": row.y, "width": row.width, "height": row.height,
        })).collect::<Vec<_>>(),
    })
}

fn performance_diagnostics(application: &App) -> Value {
    #[cfg(feature = "performance-diagnostics")]
    {
        application.image_preparation_diagnostics()
    }
    #[cfg(not(feature = "performance-diagnostics"))]
    {
        let _ = application;
        Value::Null
    }
}

impl PerformanceRecorder {
    fn new(started: Instant, attach_us: u64, ui: &AppWindow) -> Self {
        Self {
            started,
            attach_us,
            initial_ready_us: None,
            initial_target: reader_target(ui),
            dispatches: Vec::new(),
            ticks: Vec::new(),
            checkpoints: Vec::new(),
            pending: None,
        }
    }

    fn poll_ready(&mut self, ui: &AppWindow) {
        if self.initial_ready_us.is_none() && target_ready(ui, &self.initial_target) {
            self.initial_ready_us = Some(elapsed_us(self.started));
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| target_ready(ui, &pending.target))
        {
            let pending = self.pending.take().unwrap();
            self.dispatches[pending.index]["ready_us"] = json!(elapsed_us(pending.started));
            self.dispatches[pending.index]["ready_state"] = compact_reader_state(ui);
        }
    }

    fn record_dispatch(
        &mut self,
        action: &Action,
        started: Instant,
        dispatch_us: u64,
        ui: &AppWindow,
        application: &App,
    ) {
        if let Some(pending) = self.pending.take() {
            self.dispatches[pending.index]["superseded"] = json!(true);
        }
        let index = self.dispatches.len();
        self.dispatches.push(json!({
            "at_us": elapsed_us(self.started), "label": action.label,
            "section": action.section, "action": action.action, "value": action.value,
            "dispatch_us": dispatch_us, "ready_us": null, "superseded": false,
            "state": compact_reader_state(ui),
            "diagnostics": performance_diagnostics(application),
        }));
        self.pending = Some(PendingPerformanceAction {
            index,
            started,
            target: reader_target(ui),
        });
        self.poll_ready(ui);
    }
}

fn main() -> std::process::ExitCode {
    match run(Arguments::parse()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("offline UI fixture: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(arguments: Arguments) -> Result<()> {
    if !cfg!(target_os = "linux") {
        bail!("Run this disposable harness on the designated remote Linux worker");
    }
    if arguments.exit_after_ms == 0 {
        bail!("A nonzero bounded deadline is required");
    }
    if let Some(images) = arguments.performance_images.as_deref() {
        seed_performance_images(
            &arguments.data_dir,
            images,
            arguments.device,
            arguments.image_method.as_deref().unwrap_or("software"),
            &arguments.performance_cover,
        )?;
        if arguments.seed_performance_only {
            println!("Public performance data: {}", arguments.data_dir.display());
            return Ok(());
        }
    } else if arguments.seed_performance_only || arguments.performance_report.is_some() {
        bail!("Performance runs require --performance-images");
    }
    let image_fixture = arguments
        .fixture
        .as_deref()
        .is_some_and(|name| name.starts_with("image-processing-"));
    if arguments.seed_image_ramp_only || image_fixture {
        let method = arguments
            .image_method
            .as_deref()
            .or(match arguments.fixture.as_deref() {
                Some("image-processing-software") => Some("software"),
                Some("image-processing-hardware") => Some("hardware"),
                _ => None,
            });
        seed_image_ramp(
            &arguments.data_dir,
            arguments.device,
            method,
            arguments.seed_image_ramp_only,
            arguments.fixture.as_deref() == Some("image-processing-persisted"),
        )?;
        if arguments.seed_image_ramp_only {
            println!(
                "Synthetic current-layout image data: {}",
                arguments.data_dir.display()
            );
            return Ok(());
        }
    }
    let capture = arguments
        .capture
        .clone()
        .context("A UI capture path is required")?;
    let mut actions: Vec<Action> = arguments
        .actions
        .as_ref()
        .map(|path| -> Result<_> { Ok(serde_json::from_slice(&fs::read(path)?)?) })
        .transpose()?
        .unwrap_or_default();
    actions.sort_by_key(|action| action.at_ms);
    if actions
        .last()
        .is_some_and(|action| action.at_ms >= arguments.exit_after_ms)
    {
        bail!("Every action must run before the requested deadline");
    }
    fs::create_dir_all(&arguments.data_dir)?;
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()?;
    let ui = AppWindow::new()?;
    let platform = Arc::new(Platform::new(arguments.device, false)?);
    platform::configure_window(ui.window(), &platform)?;
    let source_dir = arguments.source_dir.clone().unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("The standalone fixture package must be under tools/")
            .to_path_buf()
    });
    let fonts = initialize_fonts(&ui, &source_dir)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let attach_started = Instant::now();
    let application = App::attach(
        &ui,
        AppOptions {
            data_dir: arguments.data_dir.clone(),
            profile: arguments.device,
            demo: true,
            offline: true,
            initial_screen: arguments.screen.clone(),
            fonts,
        },
        platform.clone(),
        &runtime,
    )?;
    let attach_us = elapsed_us(attach_started);
    let performance = arguments.performance_report.as_ref().map(|_| {
        Rc::new(RefCell::new(PerformanceRecorder::new(
            attach_started,
            attach_us,
            &ui,
        )))
    });
    let fixture_qr = fixture_qr()?;
    let fixture_cover = fixture_sleep_cover();
    let fixture_visible = Rc::new(Cell::new(true));
    apply_fixture(
        &ui,
        arguments.fixture.as_deref(),
        &fixture_qr,
        &fixture_cover,
        fixture_visible.get(),
    );
    let failures = Rc::new(RefCell::new(Vec::<String>::new()));
    let timer = slint::Timer::default();
    let weak_ui = ui.as_weak();
    let timer_application = application.clone();
    let timer_failures = failures.clone();
    let fixture = arguments.fixture.clone();
    let fixture_capture = capture.clone();
    let timer_platform = platform.clone();
    let timer_fixture_visible = fixture_visible.clone();
    let profile = arguments.device;
    let deadline = arguments.exit_after_ms;
    let timer_performance = performance.clone();
    let started = Instant::now();
    let mut next_action = 0;
    let mut last_performance_tick = Instant::now();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(if performance.is_some() { 20 } else { 50 }),
        move || {
            let Some(ui) = weak_ui.upgrade() else {
                timer_failures
                    .borrow_mut()
                    .push("Window was dropped".into());
                let _ = slint::quit_event_loop();
                return;
            };
            let update = (|| -> Result<()> {
                let (width, height) = profile.logical_size();
                let actual = ui.window().size();
                if actual.width != width || actual.height != height {
                    set_geometry(ui.window(), profile)?;
                }
                let elapsed = started.elapsed().as_millis() as u64;
                if let Some(performance) = timer_performance.as_ref() {
                    performance.borrow_mut().poll_ready(&ui);
                }
                while let Some(action) = actions.get(next_action) {
                    if action.at_ms > elapsed {
                        break;
                    }
                    if action.section == "probe" {
                        let recorder = timer_performance
                            .as_ref()
                            .context("Probe actions require --performance-report")?;
                        if action.action != "checkpoint" {
                            bail!("Unknown performance probe action {}", action.action);
                        }
                        let checkpoint = capture_performance_checkpoint(
                            &ui,
                            &fixture_capture,
                            profile,
                            &timer_platform,
                            &timer_application.borrow(),
                            &action.value,
                        )?;
                        recorder.borrow_mut().checkpoints.push(checkpoint);
                    } else if action.section == "fixture" {
                        if !fixture.as_deref().is_some_and(|name| {
                            name.starts_with("sleep-") || name.starts_with("login-")
                        }) {
                            bail!(
                                "Fixture actions require an explicit login or sleep view overlay"
                            );
                        }
                        match action.action.as_str() {
                            "hide" => timer_fixture_visible.set(false),
                            "show" => timer_fixture_visible.set(true),
                            "capture" => {
                                // A slow timer can batch a visibility change and its capture.
                                // Publish the requested overlay before taking that checkpoint.
                                let visible = timer_fixture_visible.get();
                                apply_fixture(
                                    &ui,
                                    fixture.as_deref(),
                                    &fixture_qr,
                                    &fixture_cover,
                                    visible,
                                );
                                capture_fixture_checkpoint(
                                    &ui,
                                    &fixture_capture,
                                    profile,
                                    &timer_platform,
                                    fixture.as_deref(),
                                    visible,
                                    &action.value,
                                )?;
                            }
                            _ => bail!("Unsupported fixture action {}", action.action),
                        }
                    } else if action.section == "pointer" {
                        dispatch_pointer(ui.window(), &action.action, &action.value)?;
                    } else if action.section == "keyboard" {
                        dispatch_keyboard(ui.window(), &action.action, &action.value)?;
                    } else {
                        let dispatch_started = Instant::now();
                        timer_application.borrow_mut().dispatch(
                            &action.section,
                            &action.action,
                            &action.value,
                        )?;
                        let dispatch_us = elapsed_us(dispatch_started);
                        if let Some(performance) = timer_performance.as_ref() {
                            performance.borrow_mut().record_dispatch(
                                action,
                                dispatch_started,
                                dispatch_us,
                                &ui,
                                &timer_application.borrow(),
                            );
                        }
                    }
                    next_action += 1;
                }
                if timer_performance.is_none()
                    || last_performance_tick.elapsed() >= Duration::from_millis(100)
                {
                    last_performance_tick = Instant::now();
                    let tick_started = Instant::now();
                    timer_application.borrow_mut().tick()?;
                    let tick_us = elapsed_us(tick_started);
                    if let Some(performance) = timer_performance.as_ref() {
                        let mut performance = performance.borrow_mut();
                        let at_us = elapsed_us(performance.started);
                        performance
                            .ticks
                            .push(json!({"at_us": at_us, "tick_us": tick_us}));
                        performance.poll_ready(&ui);
                    }
                }
                // These named overlays expose otherwise unavailable display states only.
                // They neither alter controller authorization nor invoke source operations.
                apply_fixture(
                    &ui,
                    fixture.as_deref(),
                    &fixture_qr,
                    &fixture_cover,
                    timer_fixture_visible.get(),
                );
                if elapsed >= deadline {
                    if next_action != actions.len() {
                        bail!("Not every scheduled action was dispatched");
                    }
                    slint::quit_event_loop()?;
                }
                Ok(())
            })();
            if let Err(error) = update {
                timer_failures.borrow_mut().push(format!("{error:#}"));
                let _ = slint::quit_event_loop();
            }
        },
    );
    ui.show()?;
    set_geometry(ui.window(), arguments.device)?;
    slint::run_event_loop()?;
    timer.stop();
    let final_diagnostics = performance
        .as_ref()
        .map(|_| performance_diagnostics(&application.borrow()));
    application.borrow_mut().shutdown()?;
    if !failures.borrow().is_empty() {
        bail!("{}", failures.borrow().join("\n"));
    }
    capture_window(&ui, &capture, arguments.device)?;
    if image_fixture {
        capture_reader_picture_buffers(&ui, &capture)?;
    }
    fs::write(
        capture.with_extension("state.json"),
        serde_json::to_vec_pretty(&model_state(
            &ui,
            arguments.fixture.as_deref(),
            fixture_visible.get(),
            &platform,
        ))?,
    )?;
    if let (Some(performance), Some(report_path)) =
        (performance.as_ref(), arguments.performance_report.as_ref())
    {
        let performance = performance.borrow();
        if let Some(parent) = report_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(
            report_path,
            serde_json::to_vec_pretty(&json!({
                "format": PERFORMANCE_FORMAT,
                "label": arguments.performance_label,
                "environment": "Designated remote Linux desktop; real App, public isolated fixtures, no physical Kindle",
                "timing_boundary": "App dispatch/tick CPU wall time and model-ready polling; excludes panel submission and optical completion",
                "action_and_ready_poll_ms": 20, "app_tick_ms": 100,
                "profile": arguments.device.id(),
                "image_method": arguments.image_method.as_deref().unwrap_or("software"),
                "cover_seed": arguments.performance_cover,
                "source_receipt": arguments.data_dir.join("synthetic-perf05-images.json"),
                "attach_us": performance.attach_us,
                "initial_ready_us": performance.initial_ready_us,
                "duration_us": elapsed_us(performance.started),
                "dispatches": performance.dispatches,
                "ticks": performance.ticks,
                "checkpoints": performance.checkpoints,
                "final_diagnostics": final_diagnostics,
                "diagnostics_available": cfg!(feature = "performance-diagnostics"),
                "preload_boundary": "WeRead has no prepared next-page bitmap mode. Offline chapter-download prefetch is inapplicable; model-ready reuse and page/chapter transitions are measured separately.",
            }))?,
        )?;
    }
    ui.hide()?;
    drop(application);
    runtime.shutdown_timeout(Duration::from_secs(3));
    Ok(())
}

fn seed_image_ramp(
    root: &Path,
    profile: DeviceProfile,
    method: Option<&str>,
    fresh_only: bool,
    persisted_only: bool,
) -> Result<()> {
    use weread::{
        book_assets::{BookAssetStore, DEFAULT_IMAGE_BUDGET},
        source::images::{DownloadedChapterImages, ImageAsset},
        store::Store,
    };

    let receipt_path = root.join("synthetic-image-ramp.json");
    let existing = receipt_path.is_file();
    if fresh_only && root.exists() && fs::read_dir(root)?.next().is_some() {
        bail!("Seed-only export requires a fresh empty data directory");
    }
    if persisted_only && !existing {
        bail!("A persisted image fixture requires a previously seeded synthetic directory");
    }
    if !existing && root.exists() && fs::read_dir(root)?.next().is_some() {
        bail!("Refusing to seed a nonempty directory without a synthetic fixture receipt");
    }
    if existing {
        let receipt: Value = serde_json::from_slice(&fs::read(&receipt_path)?)?;
        if receipt["format"] != RAMP_FORMAT || receipt["synthetic"] != true {
            bail!("The existing directory does not identify this public synthetic fixture");
        }
    }
    let data = root.join("demo");
    fs::create_dir_all(&data)?;
    let store = Store::open(data.join("library.sqlite"))?;
    if !existing {
        weread::demo::seed(&store)?;
        let assets = BookAssetStore::open(data.join("images"), DEFAULT_IMAGE_BUDGET)?;
        let image = image::GrayImage::from_fn(RAMP_SIZE.0, RAMP_SIZE.1, |x, y| {
            let value = if y < 4 || y >= RAMP_SIZE.1 - 4 || x == 0 || x == RAMP_SIZE.0 - 1 {
                0
            } else {
                (x / 4) as u8
            };
            image::Luma([value])
        });
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageLuma8(image).write_to(&mut encoded, image::ImageFormat::Png)?;
        let bytes = encoded.into_inner();
        let digest = hex::encode(Sha256::digest(&bytes));
        let source_name = "synthetic-gray8-ramp.png";
        fs::write(root.join(source_name), &bytes)?;
        let packet = DownloadedChapterImages {
            assets: vec![ImageAsset {
                id: digest.clone(),
                media_type: "image/png".into(),
                extension: "png".into(),
                source_names: vec![source_name.into()],
                bytes,
            }],
            source_to_asset: BTreeMap::from([(source_name.into(), digest.clone())]),
        };
        let mut chapters = Vec::new();
        for index in [0, 1] {
            let chapter = store
                .chapter("demo-0", index)?
                .context("The public demo chapter is missing")?;
            let body = chapter
                .body
                .context("The public demo chapter has no canonical body")?;
            let mut html = String::new();
            for (paragraph, text) in body.split('\n').enumerate() {
                let escaped = text
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('"', "&quot;");
                html.push_str(&format!("<p>{escaped}</p>"));
                if paragraph == 0 {
                    html.push_str(&format!(
                        "<img src=\"{source_name}\" alt=\"Synthetic Gray8 ramp\" />"
                    ));
                }
            }
            let manifest = assets.commit_chapter(
                &store,
                "demo-0",
                &chapter.id,
                &html,
                &body,
                Some(&packet),
            )?;
            if !manifest.complete
                || manifest.images.len() != 1
                || !assets.complete(&store, "demo-0", &chapter.id)?
            {
                bail!("The public asset API did not publish a complete ramp manifest");
            }
            let picture = &manifest.images[0];
            let path = assets
                .image_path(picture)?
                .context("The canonical ramp image is unavailable")?;
            chapters.push(json!({
                "index": index, "chapter_uid": chapter.id,
                "text_sha256": manifest.text_sha256, "anchor": picture.anchor,
                "asset_id": picture.asset_id, "cache_key": picture.cache_key,
                "canonical_path": path, "size": [picture.width, picture.height],
                "caption": picture.caption,
            }));
        }
        // The normal demo initializer must retain these complete replacement assets.
        store.set_setting("demo.images-seeded", &true)?;
        fs::write(
            &receipt_path,
            serde_json::to_vec_pretty(&json!({
                "format": RAMP_FORMAT, "synthetic": true, "current_layout": true,
                "purpose": "Public offline Gray8 input fixture; no account or source entitlement proof",
                "book_id": "demo-0", "source_file": source_name,
                "source_sha256": digest, "source_size": [RAMP_SIZE.0, RAMP_SIZE.1],
                "chapters": chapters,
                "native_usage": "Use a fresh isolated root with production --demo --offline --screen reader",
                "coverage_limit": "Seed data do not establish hardware Y4 application, completion, panel levels or device support",
            }))?,
        )?;
    }
    if let Some(method) = method {
        let mut preferences = store
            .setting::<AppPreferences>("preferences")?
            .unwrap_or_else(|| AppPreferences::for_device(profile.is_scribe()));
        preferences.image_dithering = ImageDithering::parse(method);
        store.set_setting("preferences", &preferences)?;
    } else if persisted_only && store.setting::<AppPreferences>("preferences")?.is_none() {
        bail!("The persisted fixture has no complete current preferences snapshot");
    }
    Ok(())
}

fn performance_cover_key(prefix: &str) -> String {
    let book = "demo-0";
    let mut digest = Sha256::new();
    digest.update((book.len() as u64).to_be_bytes());
    digest.update(book.as_bytes());
    digest.update(PERFORMANCE_COVER_URL.as_bytes());
    format!("{prefix}:{}", hex::encode(digest.finalize()))
}

fn seed_performance_images(
    root: &Path,
    images: &Path,
    profile: DeviceProfile,
    method: &str,
    cover: &str,
) -> Result<()> {
    use weread::{
        book_assets::{BookAssetStore, DEFAULT_IMAGE_BUDGET},
        cache::FileCache,
        domain::{Book, Chapter, ContentStatus, ReadingPosition},
        source::images::{DownloadedChapterImages, ImageAsset},
        store::Store,
    };

    let receipt_path = root.join("synthetic-perf05-images.json");
    if receipt_path.is_file() {
        let receipt: Value = serde_json::from_slice(&fs::read(&receipt_path)?)?;
        if receipt["format"] != PERFORMANCE_SOURCE_FORMAT
            || receipt["synthetic"] != true
            || receipt["method"] != method
            || receipt["cover_seed"] != cover
        {
            bail!("The existing directory does not match this public performance fixture");
        }
        return Ok(());
    }
    if root.exists() && fs::read_dir(root)?.next().is_some() {
        bail!("Performance seeding requires a fresh empty directory");
    }
    let mut inputs = Vec::new();
    for entry in fs::read_dir(images)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("png"))
        {
            inputs.push(entry.path());
            if inputs.len() > 8 {
                bail!("The public Perf05 fixture must contain exactly eight PNG files");
            }
        }
    }
    inputs.sort();
    if inputs.len() != 8 {
        bail!("The public Perf05 fixture must contain exactly eight PNG files");
    }
    let data = root.join("demo");
    fs::create_dir_all(&data)?;
    let store = Store::open(data.join("library.sqlite"))?;
    weread::demo::seed(&store)?;
    store.upsert_book(&Book {
        id: "demo-0".into(),
        title: "Perf05 public image fixture".into(),
        author: "Offline performance fixture".into(),
        source: "demo".into(),
        cover_url: if cover == "none" {
            String::new()
        } else {
            PERFORMANCE_COVER_URL.into()
        },
        total_chapters: 8,
        on_shelf: true,
        ..Default::default()
    })?;
    let assets = BookAssetStore::open(data.join("images"), DEFAULT_IMAGE_BUDGET)?;
    let cache = FileCache::open(data.join("covers"), 96 * 1024 * 1024)?;
    let mut chapters = Vec::new();
    for (index, input) in inputs.iter().enumerate() {
        let mut bytes = Vec::new();
        fs::File::open(input)?
            .take(8 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.is_empty() || bytes.len() > 8 * 1024 * 1024 {
            bail!("A Perf05 PNG exceeds the existing eight-MiB source-image allowance");
        }
        let dimensions = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()?
            .into_dimensions()?;
        if dimensions != (2480, 3508) {
            bail!("The input is not the expected 2480 by 3508 Perf05 PNG");
        }
        let digest = hex::encode(Sha256::digest(&bytes));
        let source_name = format!("perf05-frame-{index:02}.png");
        let chapter_id = format!("demo-chapter-{index}");
        let body = format!(
            "Public performance frame {index}. This short text belongs to the isolated fixture."
        );
        store.upsert_chapter(&Chapter {
            id: chapter_id.clone(),
            book_id: "demo-0".into(),
            index: index as u32,
            title: format!("Perf05 frame {index}"),
            body: Some(body.clone()),
            cached: true,
            content_status: ContentStatus::Full,
            ..Default::default()
        })?;
        if index == 0 && cover != "none" {
            cache.put_cover(&performance_cover_key("cover"), &bytes, 400, 560)?;
            if cover == "full" {
                let viewport = profile.physical_size();
                cache.put_cover(
                    &performance_cover_key("sleep-cover"),
                    &bytes,
                    viewport.0.clamp(1, 1536),
                    viewport.1.clamp(1, 2048),
                )?;
            }
        }
        let packet = DownloadedChapterImages {
            assets: vec![ImageAsset {
                id: digest.clone(),
                media_type: "image/png".into(),
                extension: "png".into(),
                source_names: vec![source_name.clone()],
                bytes,
            }],
            source_to_asset: BTreeMap::from([(source_name.clone(), digest.clone())]),
        };
        let html = format!(
            "<img src=\"{source_name}\" alt=\"Perf05 public frame {index}\" /><p>{body}</p>"
        );
        let manifest =
            assets.commit_chapter(&store, "demo-0", &chapter_id, &html, &body, Some(&packet))?;
        if !manifest.complete
            || manifest.images.len() != 1
            || !assets.complete(&store, "demo-0", &chapter_id)?
        {
            bail!("The public asset API did not complete the Perf05 chapter");
        }
        let picture = &manifest.images[0];
        if picture.anchor != Some(0) {
            bail!("The Perf05 picture must precede the canonical body text");
        }
        let canonical_path = assets
            .image_path(picture)?
            .context("The Perf05 canonical picture is missing")?;
        chapters.push(json!({"index": index, "chapter_uid": chapter_id,
            "input_name": input.file_name().map(|name| name.to_string_lossy().into_owned()), "source_sha256": digest,
            "source_size": [dimensions.0, dimensions.1], "source_bytes": packet.assets[0].bytes.len(),
            "asset_id": picture.asset_id, "image_id": picture.id, "anchor": picture.anchor,
            "canonical_path": canonical_path, "canonical_size": [picture.width, picture.height],
            "text_sha256": manifest.text_sha256}));
    }
    store.save_position(&ReadingPosition {
        book_id: "demo-0".into(),
        device: "fixture".into(),
        ..Default::default()
    })?;
    store.set_setting("demo.images-seeded", &true)?;
    let mut preferences = AppPreferences::for_device(profile.is_scribe());
    preferences.image_dithering = ImageDithering::parse(method);
    preferences.sleep_cover = true;
    store.set_setting("preferences", &preferences)?;
    fs::write(
        receipt_path,
        serde_json::to_vec_pretty(&json!({
            "format": PERFORMANCE_SOURCE_FORMAT, "synthetic": true, "book_id": "demo-0",
            "method": method, "cover_seed": cover, "chapters": chapters,
            "boundary": "Only public Perf05 image members and synthetic canonical text; no account or network source operations",
        }))?,
    )?;
    Ok(())
}

fn capture_performance_checkpoint(
    ui: &AppWindow,
    capture: &Path,
    profile: DeviceProfile,
    platform: &Platform,
    application: &App,
    label: &str,
) -> Result<Value> {
    if label.is_empty()
        || label.len() > 64
        || !label
            .bytes()
            .all(|value| value.is_ascii_alphanumeric() || matches!(value, b'-' | b'_'))
    {
        bail!("A performance checkpoint needs a short ASCII identifier");
    }
    let stem = capture
        .file_stem()
        .context("The capture has no filename")?
        .to_string_lossy();
    let path = capture.with_file_name(format!("{stem}.{label}.png"));
    if path.exists() {
        bail!("A performance checkpoint must not replace an earlier capture");
    }
    capture_window(ui, &path, profile)?;
    let mut pictures = Vec::new();
    for (index, row) in ui.global::<ReaderModel>().get_images().iter().enumerate() {
        if !row.loaded {
            continue;
        }
        let pixels = row
            .picture
            .to_rgb8()
            .context("The prepared Reader picture has no inspectable RGB pixels")?;
        let picture_path = path.with_file_name(format!("{stem}.{label}.picture-{index}.png"));
        image::save_buffer_with_format(
            &picture_path,
            pixels.as_bytes(),
            pixels.width(),
            pixels.height(),
            image::ColorType::Rgb8,
            image::ImageFormat::Png,
        )?;
        pictures.push(json!({"id": row.id.to_string(), "path": picture_path,
            "size": [pixels.width(), pixels.height()], "sha256": hex::encode(Sha256::digest(pixels.as_bytes())),
            "shared_buffer_address": pixels.as_bytes().as_ptr() as usize,
            "y": row.y, "width": row.width, "height": row.height, "caption": row.caption.to_string()}));
    }
    let state_path = path.with_extension("state.json");
    fs::write(
        &state_path,
        serde_json::to_vec_pretty(&model_state(ui, None, true, platform))?,
    )?;
    Ok(
        json!({"label": label, "path": path, "state_path": state_path,
        "state": compact_reader_state(ui), "pictures": pictures,
        "diagnostics": performance_diagnostics(application)}),
    )
}

fn capture_reader_picture_buffers(ui: &AppWindow, capture: &Path) -> Result<()> {
    let mut pictures = Vec::new();
    let stem = capture
        .file_stem()
        .context("The capture has no filename")?
        .to_string_lossy();
    for (index, row) in ui.global::<ReaderModel>().get_images().iter().enumerate() {
        if !row.loaded {
            continue;
        }
        let pixels = row
            .picture
            .to_rgb8()
            .context("The actual App picture is not an inspectable prepared RGB buffer")?;
        let path = capture.with_file_name(format!("{stem}.picture-{index}.png"));
        image::save_buffer_with_format(
            &path,
            pixels.as_bytes(),
            pixels.width(),
            pixels.height(),
            image::ColorType::Rgb8,
            image::ImageFormat::Png,
        )?;
        pictures.push(json!({
            "id": row.id.to_string(), "path": path,
            "size": [pixels.width(), pixels.height()],
            "y": row.y, "width": row.width, "height": row.height,
            "caption": row.caption.to_string(),
            "origin": "Actual public ReaderModel image produced by App image preparation",
        }));
    }
    if pictures.is_empty() {
        bail!("The real Reader pipeline did not publish the synthetic ramp image");
    }
    fs::write(
        capture.with_extension("images.json"),
        serde_json::to_vec_pretty(&pictures)?,
    )?;
    Ok(())
}

fn read_font(source: &Path, name: &str) -> Result<Arc<Vec<u8>>> {
    let mut bytes = Vec::new();
    GzDecoder::new(fs::File::open(source.join("assets/fonts").join(name))?)
        .take(MAX_FONT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FONT_BYTES {
        bail!("Bundled font exceeds the font size limit");
    }
    Ok(Arc::new(bytes))
}

struct RegisteredFace {
    family: String,
    index: u32,
    weight: f32,
}

fn register_font_data(bytes: Arc<Vec<u8>>) -> Result<Vec<RegisteredFace>> {
    let mut collection = slint::fontique_010::shared_collection();
    let registered = collection.register_fonts(fontique::Blob::new(bytes), None);
    let mut faces = Vec::new();
    for (family, fonts) in registered {
        let family = collection
            .family_name(family)
            .context("Registered font has no family name")?
            .to_owned();
        for font in fonts {
            faces.push(RegisteredFace {
                family: family.clone(),
                index: font.index(),
                weight: font.weight().value(),
            });
        }
    }
    if faces.is_empty() {
        bail!("The font contains no supported font faces");
    }
    Ok(faces)
}

fn register_bundled_weight(
    bytes: Arc<Vec<u8>>,
    family: &str,
    weight: f32,
) -> Result<RegisteredFace> {
    register_font_data(bytes)?
        .into_iter()
        .find(|face| face.family == family && face.weight == weight)
        .with_context(|| {
            format!(
                "The bundled {family} weight {weight} did not register under its typographic family"
            )
        })
}

fn registered_metrics(bytes: &Arc<Vec<u8>>, face: &RegisteredFace) -> Result<TextMetrics> {
    TextMetrics::from_font(bytes.as_slice(), face.index).map_err(|error| anyhow!(error))
}

fn initialize_fonts(ui: &AppWindow, source: &Path) -> Result<Vec<FontRecord>> {
    let sans_regular = read_font(source, "NotoSansSC-Regular.otf.gz")?;
    let sans_medium_bytes = read_font(source, "NotoSansSC-Medium.otf.gz")?;
    let sans_bold_bytes = read_font(source, "NotoSansSC-Bold.otf.gz")?;
    let serif_light_bytes = read_font(source, "NotoSerifSC-Light.otf.gz")?;
    let serif_regular = read_font(source, "NotoSerifSC-Regular.otf.gz")?;
    let serif_medium_bytes = read_font(source, "NotoSerifSC-Medium.otf.gz")?;
    let serif_bold_bytes = read_font(source, "NotoSerifSC-Bold.otf.gz")?;
    // Keep family registration and metrics selection identical to src/main.rs.
    let sans_faces = register_font_data(sans_regular.clone())?;
    let serif_faces = register_font_data(serif_regular.clone())?;
    let sans = sans_faces
        .first()
        .context("Bundled Sans font has no face")?;
    let serif = serif_faces
        .first()
        .context("Bundled Serif font has no face")?;
    let sans_medium = register_bundled_weight(sans_medium_bytes.clone(), &sans.family, 500.0)?;
    let sans_bold = register_bundled_weight(sans_bold_bytes.clone(), &sans.family, 700.0)?;
    let serif_light = register_bundled_weight(serif_light_bytes.clone(), &serif.family, 300.0)?;
    let serif_medium = register_bundled_weight(serif_medium_bytes.clone(), &serif.family, 500.0)?;
    let serif_bold = register_bundled_weight(serif_bold_bytes.clone(), &serif.family, 700.0)?;
    let sans_metrics = registered_metrics(&sans_regular, sans)?;
    let serif_metrics = registered_metrics(&serif_regular, serif)?;
    ui.global::<Theme>().set_ui_font(sans.family.clone().into());
    ui.global::<Theme>()
        .set_serif_font(serif.family.clone().into());
    Ok(vec![
        FontRecord {
            id: "song".into(),
            label: i18n::text("song_font"),
            family: serif.family.clone(),
            metrics: serif_metrics.clone(),
            weights: BTreeMap::from([
                (300, registered_metrics(&serif_light_bytes, &serif_light)?),
                (400, serif_metrics),
                (500, registered_metrics(&serif_medium_bytes, &serif_medium)?),
                (700, registered_metrics(&serif_bold_bytes, &serif_bold)?),
            ]),
            available: true,
        },
        FontRecord {
            id: "kai".into(),
            label: i18n::text("kai_font"),
            family: String::new(),
            metrics: TextMetrics::default(),
            weights: BTreeMap::new(),
            available: false,
        },
        FontRecord {
            id: "hei".into(),
            label: i18n::text("hei_font"),
            family: sans.family.clone(),
            metrics: sans_metrics.clone(),
            weights: BTreeMap::from([
                (400, sans_metrics),
                (500, registered_metrics(&sans_medium_bytes, &sans_medium)?),
                (700, registered_metrics(&sans_bold_bytes, &sans_bold)?),
            ]),
            available: true,
        },
    ])
}

fn fixture_qr() -> Result<slint::Image> {
    let code = qrcode::QrCode::new(b"https://example.invalid/offline-ui-fixture")?;
    let quiet = 4usize;
    let scale = 8usize;
    let side = (code.width() + quiet * 2) * scale;
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(side as u32, side as u32);
    for (index, pixel) in buffer.make_mut_bytes().chunks_exact_mut(4).enumerate() {
        let x = index % side / scale;
        let y = index / side / scale;
        let dark = x >= quiet
            && y >= quiet
            && x < code.width() + quiet
            && y < code.width() + quiet
            && code[(x - quiet, y - quiet)] == qrcode::Color::Dark;
        pixel.copy_from_slice(&[0, 0, 0, if dark { 255 } else { 0 }]);
    }
    Ok(slint::Image::from_rgba8(buffer))
}

fn fixture_sleep_cover() -> slint::Image {
    let (width, height) = SLEEP_COVER_SIZE;
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(width, height);
    for (index, pixel) in buffer.make_mut_bytes().chunks_exact_mut(3).enumerate() {
        let x = index as u32 % width;
        let y = index as u32 / width;
        let tone = if x < 8 || x >= width - 8 || y < 8 || y >= height - 8 {
            0
        } else if (16..56).contains(&x) && (16..56).contains(&y) {
            51
        } else if (244..284).contains(&x) && (16..56).contains(&y) {
            102
        } else if (16..56).contains(&x) && (394..434).contains(&y) {
            153
        } else if (244..284).contains(&x) && (394..434).contains(&y) {
            204
        } else if (100..200).contains(&x) && (180..270).contains(&y) {
            119
        } else {
            238
        };
        pixel.fill(tone);
    }
    slint::Image::from_rgb8(buffer)
}

fn apply_fixture(
    ui: &AppWindow,
    fixture: Option<&str>,
    qr: &slint::Image,
    sleep_cover: &slint::Image,
    overlay_visible: bool,
) {
    if fixture.is_some_and(|name| name.starts_with("login-")) && !overlay_visible {
        return;
    }
    match fixture {
        Some("login-qr" | "login-loading" | "login-expired") => {
            let loading = fixture == Some("login-loading");
            let expired = fixture == Some("login-expired");
            let login = ui.global::<LoginModel>();
            login.set_step("qr".into());
            login.set_qr(if loading {
                slint::Image::default()
            } else {
                qr.clone()
            });
            login.set_qr_label(if expired {
                i18n::text("login_expired").into()
            } else {
                i18n::format("qr_expiry", &[("time", "02:48".into())]).into()
            });
            login.set_busy(loading);
            login.set_status(if loading {
                i18n::text("login_connecting").into()
            } else if expired {
                i18n::text("login_expired").into()
            } else {
                "".into()
            });
        }
        Some("login-code" | "login-code-empty") => {
            let code = if fixture == Some("login-code-empty") {
                ""
            } else {
                "482"
            };
            let login = ui.global::<LoginModel>();
            login.set_step("code".into());
            login.set_code(code.into());
            login.set_code_length(code.len() as i32);
            login.set_digits(model(
                (0..4)
                    .map(|index| {
                        code.chars()
                            .nth(index)
                            .map(|digit| digit.to_string())
                            .unwrap_or_default()
                            .into()
                    })
                    .collect(),
            ));
            login.set_can_submit(false);
            login.set_busy(false);
            login.set_status("".into());
        }
        Some("detail-reviews") | Some("detail-notes") => {
            let detail = ui.global::<DetailModel>();
            let notes = fixture == Some("detail-notes");
            detail.set_tab(if notes { "notes" } else { "reviews" }.into());
            detail.set_reviews(model(vec![DetailReview {
                id: "offline-review-fixture".into(),
                author: "离线示例读者".into(),
                meta: "12 赞 · 2026-11-03".into(),
                body: "文字的分量来自读者耐心的停留。这里是独立的离线界面样本。".into(),
                chapter: "第一章".into(),
                date: "2026-11-03".into(),
                quote: if notes {
                    "学而时习之，不亦说乎。"
                } else {
                    ""
                }
                .into(),
                thought: if notes {
                    "每一次重读都会看到新的细节。"
                } else {
                    ""
                }
                .into(),
                ..Default::default()
            }]));
            detail.set_status("".into());
            detail.set_selecting(false);
        }
        Some("detail-download" | "detail-downloading") => {
            let shell = ui.global::<ShellModel>();
            let downloading = fixture == Some("detail-downloading");
            shell.set_dialog_kind(
                if downloading {
                    "downloading"
                } else {
                    "download"
                }
                .into(),
            );
            shell.set_dialog_title(
                i18n::text(if downloading {
                    "download"
                } else {
                    "download_all"
                })
                .into(),
            );
            shell.set_dialog_body("".into());
            shell.set_dialog_secondary(
                i18n::text(if downloading {
                    "cancel_download"
                } else {
                    "cancel"
                })
                .into(),
            );
            shell.set_dialog_primary(
                i18n::text(if downloading {
                    "background_download"
                } else {
                    "begin_download"
                })
                .into(),
            );
            if downloading {
                shell.set_dialog_completed(
                    i18n::format(
                        "download_progress_completed",
                        &[("done", "12".into()), ("total", "219".into())],
                    )
                    .into(),
                );
                shell.set_dialog_progress(12.0 / 219.0);
            } else {
                shell.set_dialog_summary(
                    i18n::format(
                        "download_catalog_summary",
                        &[
                            ("total", "222".into()),
                            ("cached", "3".into()),
                            ("selected", "219".into()),
                        ],
                    )
                    .into(),
                );
                shell.set_dialog_size("".into());
            }
        }
        Some("article-qr") => {
            let article = ui.global::<ArticleModel>();
            article.set_qr(qr.clone());
            article.set_qr_open(true);
            article.set_menu(false);
        }
        Some("sleep-cover") | Some("sleep-title") | Some("sleep-neutral") => {
            let sleep = ui.global::<SleepScreenModel>();
            let has_cover = fixture == Some("sleep-cover");
            let neutral = fixture == Some("sleep-neutral");
            sleep.set_active(overlay_visible);
            sleep.set_has_cover(has_cover);
            sleep.set_cover(if has_cover {
                sleep_cover.clone()
            } else {
                slint::Image::default()
            });
            sleep.set_title(
                if neutral {
                    "WeRead for Kindle"
                } else {
                    "Offline Cover Fixture"
                }
                .into(),
            );
            sleep.set_author(if neutral { "" } else { "Fixture Author" }.into());
        }
        _ => {}
    }
}

fn capture_fixture_checkpoint(
    ui: &AppWindow,
    capture: &Path,
    profile: DeviceProfile,
    platform: &Platform,
    fixture: Option<&str>,
    fixture_visible: bool,
    checkpoint: &str,
) -> Result<()> {
    if checkpoint.is_empty()
        || checkpoint.len() > 48
        || !checkpoint
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        bail!("Unsupported fixture checkpoint {checkpoint}");
    }
    let stem = capture
        .file_stem()
        .context("The fixture capture must have a filename")?
        .to_string_lossy();
    let path = capture.with_file_name(format!("{stem}.{checkpoint}.png"));
    if path.exists() {
        bail!("A fixture checkpoint must not replace an earlier capture");
    }
    capture_window(ui, &path, profile)?;
    fs::write(
        path.with_extension("state.json"),
        serde_json::to_vec_pretty(&model_state(ui, fixture, fixture_visible, platform))?,
    )?;
    Ok(())
}

fn set_geometry(window: &slint::Window, profile: DeviceProfile) -> Result<()> {
    let (width, height) = profile.logical_size();
    let size = slint::LogicalSize::new(width as f32, height as f32);
    window.set_size(size);
    window.try_dispatch_event(slint::platform::WindowEvent::Resized { size })?;
    Ok(())
}

fn dispatch_pointer(window: &slint::Window, action: &str, value: &str) -> Result<()> {
    use slint::platform::{PointerEventButton, WindowEvent};
    let (x, y) = value
        .split_once(',')
        .context("Pointer coordinates must use x,y")?;
    let (x, y): (f32, f32) = (x.trim().parse()?, y.trim().parse()?);
    if !x.is_finite() || !y.is_finite() {
        bail!("Pointer coordinates must be finite");
    }
    let position = slint::LogicalPosition::new(x, y);
    match action {
        "tap" => {
            window.try_dispatch_event(WindowEvent::PointerMoved { position })?;
            window.try_dispatch_event(WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            })?;
            window.try_dispatch_event(WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            })?;
        }
        "down" => window.try_dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        })?,
        "up" => window.try_dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        })?,
        "move" => window.try_dispatch_event(WindowEvent::PointerMoved { position })?,
        _ => bail!("Unsupported pointer action {action}"),
    }
    Ok(())
}

fn dispatch_keyboard(window: &slint::Window, action: &str, value: &str) -> Result<()> {
    use slint::platform::{Key, WindowEvent};
    let text: slint::SharedString = match value {
        "Escape" => Key::Escape.into(),
        "Home" => Key::Home.into(),
        "End" => Key::End.into(),
        "LeftArrow" => Key::LeftArrow.into(),
        "RightArrow" => Key::RightArrow.into(),
        "Tab" => Key::Tab.into(),
        _ => value.into(),
    };
    match action {
        "press" => window.try_dispatch_event(WindowEvent::KeyPressed { text })?,
        "release" => window.try_dispatch_event(WindowEvent::KeyReleased { text })?,
        "tap" => {
            window.try_dispatch_event(WindowEvent::KeyPressed { text: text.clone() })?;
            window.try_dispatch_event(WindowEvent::KeyReleased { text })?;
        }
        _ => bail!("Unsupported keyboard operation {action}"),
    }
    Ok(())
}

fn snapshot_window(
    ui: &AppWindow,
    profile: DeviceProfile,
) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    set_geometry(ui.window(), profile)?;
    let expected = profile.logical_size();
    let actual = ui.window().size();
    let snapshot = ui.window().take_snapshot()?;
    if (actual.width, actual.height) != expected
        || (snapshot.width(), snapshot.height()) != expected
    {
        bail!("Window or snapshot does not match the requested profile geometry");
    }
    Ok(snapshot)
}

fn capture_window(ui: &AppWindow, path: &Path, profile: DeviceProfile) -> Result<()> {
    let expected = profile.logical_size();
    let snapshot = snapshot_window(ui, profile)?;
    let actual = ui.window().size();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    image::save_buffer_with_format(
        path,
        snapshot.as_bytes(),
        snapshot.width(),
        snapshot.height(),
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )?;
    fs::write(
        path.with_extension("metadata.json"),
        serde_json::to_vec_pretty(&json!({
            "route": ui.global::<ShellModel>().get_route().to_string(),
            "profile": profile.id(), "backend": "desktop", "logical_size": [expected.0, expected.1],
            "window_size": [actual.width, actual.height], "snapshot_size": [snapshot.width(), snapshot.height()],
            "scale_factor": ui.window().scale_factor(),
        }))?,
    )?;
    Ok(())
}

fn model_state(
    ui: &AppWindow,
    fixture: Option<&str>,
    fixture_visible: bool,
    platform: &Platform,
) -> Value {
    let shell = ui.global::<ShellModel>();
    let library = ui.global::<LibraryModel>();
    let detail = ui.global::<DetailModel>();
    let search = ui.global::<SearchModel>();
    let reader = ui.global::<ReaderModel>();
    let article = ui.global::<ArticleModel>();
    let auxiliary = ui.global::<AuxiliaryModel>();
    let login = ui.global::<LoginModel>();
    let login_qr_size = login.get_qr().size();
    let skills_qr_size = login.get_skills_qr().size();
    let sleep = ui.global::<SleepScreenModel>();
    let sleep_cover_size = sleep.get_cover().size();
    json!({
        "fixture": fixture,
        "fixture_visible": fixture_visible,
        "boundary": "Offline public demo fixture; no account or physical Kindle verification",
        "image_processing": {"hardware_y4_available": platform.hardware_y4_available(),
            "boundary": "Desktop availability is observed; no hardware submission is simulated"},
        "sleep_screen": {"active": sleep.get_active(), "has_cover": sleep.get_has_cover(),
            "title": sleep.get_title().to_string(), "author": sleep.get_author().to_string(),
            "cover_size": [sleep_cover_size.width, sleep_cover_size.height]},
        "shell": {"route": shell.get_route().to_string(), "dialog_kind": shell.get_dialog_kind().to_string(),
            "dialog_summary": shell.get_dialog_summary().to_string(), "dialog_completed": shell.get_dialog_completed().to_string(),
            "dialog_progress": shell.get_dialog_progress(),
            "selection_count": shell.get_selection_count(), "selection_label": shell.get_selection_label().to_string(),
            "toast": shell.get_toast().to_string(), "online": shell.get_online()},
        "library": {"page": library.get_page(), "page_count": library.get_page_count(),
            "view_mode": library.get_view_mode().to_string(), "selecting": library.get_selecting(),
            "book_ids": library.get_books().iter().map(|book| book.id.to_string()).collect::<Vec<_>>(),
            "books": library.get_books().iter().map(|book| json!({"id": book.id.to_string(),
                "title": book.title.to_string(), "cached": book.cached, "selected": book.selected})).collect::<Vec<_>>()},
        "detail": {"tab": detail.get_tab().to_string(), "selecting": detail.get_selecting(),
            "selected_count": detail.get_selected_count(), "page": detail.get_page(), "page_count": detail.get_page_count(),
            "can_read": detail.get_can_read(), "can_download": detail.get_can_download(),
            "review_count": detail.get_reviews().row_count(),
            "chapters": detail.get_chapters().iter().map(|chapter| json!({"id": chapter.id.to_string(),
                "cached": chapter.cached, "selected": chapter.selected, "current": chapter.current})).collect::<Vec<_>>()},
        "search": {"query": search.get_query().to_string(), "composition": search.get_composition().to_string(),
            "query_width": search.get_query_width(), "composition_width": search.get_composition_width(),
            "scope": search.get_scope().to_string(), "keyboard_visible": search.get_keyboard_visible(),
            "results_visible": search.get_results_visible(), "no_results": search.get_no_results(),
            "page": search.get_page(), "page_count": search.get_page_count(), "result_count": search.get_results().row_count(),
            "results": search.get_results().iter().map(|entry| json!({"id": entry.id.to_string(),
                "title": entry.title.to_string()})).collect::<Vec<_>>(),
            "recent": search.get_recent().iter().map(|value| value.to_string()).collect::<Vec<_>>(),
            "recent_rows": search.get_recent_rows(),
            "recent_chips": search.get_recent_chips().iter().map(|chip| json!({
                "text": chip.text.to_string(), "x": chip.x, "width": chip.width, "row": chip.row})).collect::<Vec<_>>(),
            "candidates": search.get_candidates().iter().map(|value| value.to_string()).collect::<Vec<_>>()},
        "login": {"step": login.get_step().to_string(), "code_length": login.get_code_length(),
            "digits": login.get_digits().iter().map(|value| value.to_string()).collect::<Vec<_>>(),
            "busy": login.get_busy(), "status": login.get_status().to_string(),
            "qr_label": login.get_qr_label().to_string(), "qr_size": [login_qr_size.width, login_qr_size.height],
            "skills_open": login.get_skills_open(), "skills_qr_size": [skills_qr_size.width, skills_qr_size.height],
            "can_submit": login.get_can_submit()},
        "reader": {"menu": reader.get_menu(), "tool": reader.get_tool().to_string(), "subtool": reader.get_subtool().to_string(),
            "show_heading": reader.get_show_heading(), "margin": reader.get_margin(),
            "font_size": reader.get_font_size(), "font_choice": reader.get_font_choice().to_string(),
            "font_family": reader.get_font_family().to_string(), "page": reader.get_page(), "page_count": reader.get_page_count(),
            "toc_open": reader.get_toc_open(), "toc_tab": reader.get_toc_tab().to_string(),
            "chapter_page": reader.get_chapter_page(), "chapter_pages": reader.get_chapter_pages(),
            "thought_open": reader.get_thought_open(), "thought_position": reader.get_thought_position().to_string(),
            "thought_title": reader.get_thought_title().to_string(), "note_id": reader.get_note_id().to_string(),
            "thought_page": reader.get_thought_page(), "thought_pages": reader.get_thought_pages(),
            "bookmarked": reader.get_bookmarked(), "selection_open": reader.get_selection_open(),
            "writing_thought": reader.get_writing_thought(), "notes_panel": reader.get_notes_panel(),
            "popular": reader.get_popular(), "mine": reader.get_mine(),
            "note_count": reader.get_note_count(), "mark_count": reader.get_mark_count(),
            "selection_text": reader.get_selection_text().to_string(),
            "thought_count": reader.get_thoughts().row_count(), "entry_count": reader.get_entries().row_count(),
            "total_thought_count": reader.get_thought_count(),
            "lines": reader.get_lines().iter().map(|line| json!({"start": line.start, "end": line.end,
                "mine": line.mine, "highlight": line.highlight, "count": line.count,
                "marks": line.marks.iter().map(|mark| json!({"id": mark.id.to_string(), "x": mark.x,
                    "width": mark.width, "mine": mark.mine, "selected": mark.selected,
                    "count": mark.count})).collect::<Vec<_>>()})).collect::<Vec<_>>(),
            "thoughts": reader.get_thoughts().iter().map(|entry| json!({"id": entry.id.to_string(),
                "quote": entry.quote.to_string(), "body": entry.body.to_string(), "mine": entry.mine,
                "quote_lines": entry.quote_lines.iter().map(|line| line.to_string()).collect::<Vec<_>>()})).collect::<Vec<_>>(),
            "entries": reader.get_entries().iter().map(|entry| json!({"id": entry.id.to_string(),
                "kind": entry.kind.to_string(), "title": entry.title.to_string(),
                "quote": entry.quote.to_string(), "chapter": entry.chapter.to_string(),
                "date": entry.date.to_string(), "page_label": entry.page_label.to_string(),
                "body": entry.body.to_string(), "cached": entry.cached})).collect::<Vec<_>>()},
        "article": {"menu": article.get_menu(), "tool": article.get_tool().to_string(),
            "font_size": article.get_font_size(), "font_choice": article.get_font_choice().to_string(),
            "font_family": article.get_font_family().to_string(), "starred": article.get_starred(),
            "qr_open": article.get_qr_open(), "list_open": article.get_list_open(), "page": article.get_page(),
            "list_page": article.get_list_page(), "list_pages": article.get_list_pages(),
            "image_summary": article.get_image_summary().to_string(),
            "page_count": article.get_page_count(), "blocks": article.get_blocks().iter().map(|block| json!({
                "id": block.id.to_string(), "kind": block.kind.to_string(), "height": block.height,
                "text": block.text.to_string(), "letter_spacing": block.letter_spacing,
                "inset_top": block.inset_top, "inset_bottom": block.inset_bottom,
                "inset_horizontal": block.inset_horizontal, "content_height": block.content_height,
                "frame_height": block.frame_height, "loaded": block.loaded})).collect::<Vec<_>>()},
        "auxiliary": {"settings_subpage": auxiliary.get_settings_subpage().to_string(),
            "settings_rows": auxiliary.get_settings_rows().iter().map(|entry| json!({
                "id": entry.id.to_string(), "value": entry.value.to_string(), "checked": entry.checked,
                "enabled": entry.enabled, "kind": entry.kind.to_string(),
                "selected_value": entry.selected_value.to_string(), "option_count": entry.options.row_count()})).collect::<Vec<_>>(),
            "stats_period": auxiliary.get_stats_period().to_string(),
            "stats_selected_label": auxiliary.get_stats_selected_label().to_string(),
            "publications_account_id": auxiliary.get_publications_account_id().to_string(),
            "publications_query": auxiliary.get_publications_query().to_string(),
            "publications_row_count": auxiliary.get_publications_rows().row_count()}
    })
}
