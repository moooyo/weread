std::thread_local! {
    static READER_MODEL_PUBLICATIONS: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn record_reader_model_publication() {
    READER_MODEL_PUBLICATIONS.with(|count| count.set(count.get() + 1));
}

#[derive(Default)]
struct PointerTurnWork {
    models: usize,
    catalogs: usize,
    weights: BookWeightWork,
}

fn take_pointer_turn_work() -> PointerTurnWork {
    PointerTurnWork {
        models: READER_MODEL_PUBLICATIONS.with(|count| count.replace(0)),
        catalogs: crate::store::COMPLETED_CHAPTER_HEADER_PROJECTIONS.with(|count| count.replace(0)),
        weights: BOOK_WEIGHT_WORK.with(|work| work.replace(BookWeightWork::default())),
    }
}

#[derive(serde::Serialize)]
struct PointerTurnSample {
    press_ns: u64,
    release_ns: u64,
    draw_ns: u64,
    release_to_draw_ns: u64,
    press_model_publications: usize,
    release_model_publications: usize,
    model_publications: usize,
    catalog_projections: usize,
    weight_builds: usize,
    weight_uid_inserts: usize,
    weight_chapter_lookups: usize,
    page: i32,
    anchor: u32,
}

enum PointerTurnPurpose {
    Regression,
    Measurement,
    Qualification(std::path::PathBuf),
}

struct PointerTurnSurface {
    adapter: Rc<MinimalSoftwareWindow>,
    width: usize,
    height: usize,
    rgb: Vec<Rgb8Pixel>,
}

impl PointerTurnSurface {
    fn primed(ui: &AppWindow, adapter: Rc<MinimalSoftwareWindow>) -> Self {
        let size = ui.window().size();
        let mut surface = Self {
            adapter,
            width: size.width as usize,
            height: size.height as usize,
            rgb: vec![
                Rgb8Pixel {
                    r: 255,
                    g: 255,
                    b: 255,
                };
                (size.width * size.height) as usize
            ],
        };
        surface.adapter.request_redraw();
        let mut primed = false;
        surface.adapter.draw_if_needed(|renderer| {
            renderer.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
            renderer.render(&mut surface.rgb, surface.width);
            primed = true;
        });
        assert!(primed);
        surface
    }

    fn draw(&mut self) -> bool {
        let mut drawn = false;
        self.adapter.draw_if_needed(|renderer| {
            renderer.render(&mut self.rgb, self.width);
            drawn = true;
        });
        drawn
    }

    fn write_ppm(&self, path: std::path::PathBuf) -> Result<()> {
        use std::io::{BufWriter, Write};
        let mut file = BufWriter::new(std::fs::File::create_new(path)?);
        write!(file, "P6\n{} {}\n255\n", self.width, self.height)?;
        let mut row = Vec::with_capacity(self.width * 3);
        for pixels in self.rgb.chunks_exact(self.width) {
            row.clear();
            for pixel in pixels {
                row.extend_from_slice(&[pixel.r, pixel.g, pixel.b]);
            }
            file.write_all(&row)?;
        }
        file.flush()?;
        Ok(())
    }
}

const POINTER_TURN_BOOK: &str = "pointer-turn-fixture";

fn seed_pointer_turn_reader(app: &mut App, count: u32, body: &str) -> Result<()> {
    let current = count / 2;
    app.prefs.pull_on_open = false;
    app.prefs.push_on_close = false;
    app.prefs.report_time = false;
    assert!(app.force_offline);
    app.store.upsert_book(&Book {
        source: "local".into(),
        total_chapters: count,
        ..Book::new(POINTER_TURN_BOOK, "Pointer turn fixture")
    })?;
    let chapters: Vec<_> = (0..count)
        .map(|index| Chapter {
            id: format!("pointer-turn-{index}"),
            book_id: POINTER_TURN_BOOK.into(),
            index,
            title: format!("Public chapter {index}"),
            cached: index == current,
            body: (index == current).then(|| body.to_owned()),
            content_status: if index == current {
                ContentStatus::Full
            } else {
                ContentStatus::Unknown
            },
            ..Default::default()
        })
        .collect();
    app.store.upsert_chapters(&chapters)?;
    let catalog: Vec<_> = chapters
        .iter()
        .map(|chapter| source::RemoteChapter {
            uid: chapter.id.clone(),
            title: chapter.title.clone(),
            index: chapter.index,
            word_count: chapter.index + 1,
            ..Default::default()
        })
        .collect();
    source::content::validate_catalog(&catalog)?;
    app.store
        .set_setting(&format!("catalog.remote:{POINTER_TURN_BOOK}"), &catalog)?;
    app.load_local_reader(POINTER_TURN_BOOK, current, Some(0))?;
    let paginator = app.reader.paginator.as_mut().unwrap();
    assert!(paginator.pages.len() >= 5);
    paginator.set_page(1);
    app.persist_reader_position()?;
    app.render()
}

fn check_pointer_turn_page(
    app: &App,
    ui: &AppWindow,
    count: u32,
    body: &str,
    ordinal: usize,
) -> Result<u32> {
    let current = count / 2;
    assert_eq!(app.route, Route::Reader(POINTER_TURN_BOOK.into(), current));
    assert_eq!(app.reader.body, body);
    assert!(app.reader.selection.is_none());
    let paginator = app.reader.paginator.as_ref().unwrap();
    assert_eq!(paginator.current_index(), ordinal);
    let page = paginator.current_page();
    assert!(page.start > 0 && page.start < page.end);
    let state = ui.global::<ReaderModel>();
    assert!(!state.get_selection_open() && !state.get_menu());
    assert_eq!(state.get_page(), ordinal as i32 + 1);
    assert!(!page.lines.is_empty());
    let lines = state.get_lines();
    assert_eq!(lines.row_count(), page.lines.len());
    for (visible, source) in lines.iter().zip(&page.lines) {
        assert_eq!(
            (visible.start, visible.end),
            (source.start as i32, source.end as i32)
        );
        assert_eq!(visible.text.as_str(), source.text);
    }
    let saved = app.store.position(POINTER_TURN_BOOK)?.unwrap();
    assert_eq!(
        (saved.chapter_index, saved.char_offset),
        (current, page.start)
    );
    let previous_weight = f64::from(current) * f64::from(current + 1) / 2.0;
    let total_weight = f64::from(count) * f64::from(count + 1) / 2.0;
    let fraction = f64::from(page.start) / body.chars().count() as f64;
    let expected = ((previous_weight + f64::from(current + 1) * fraction) / total_weight) as f32;
    assert_eq!(state.get_progress(), expected);
    assert_eq!(
        app.store
            .book_metadata_by_id(POINTER_TURN_BOOK)?
            .unwrap()
            .progress,
        expected
    );
    Ok(page.start)
}

fn freeze_pointer_frame_clock(ui: &AppWindow) {
    ui.global::<ReaderModel>().set_clock("12:34".into());
    ui.global::<ShellModel>().set_clock("12:34".into());
}

fn sample_pointer_turn(
    ui: &AppWindow,
    surface: &mut PointerTurnSurface,
    qualify: bool,
) -> Result<PointerTurnSample> {
    let target = LogicalPosition::new(744.0, 420.0);
    move_pointer(ui, target)?;
    take_pointer_turn_work();
    let press_start = Instant::now();
    ui.window()
        .try_dispatch_event(WindowEvent::PointerPressed {
            position: target,
            button: PointerEventButton::Left,
        })?;
    let press_ns = press_start.elapsed().as_nanos() as u64;
    let down = take_pointer_turn_work();
    surface.draw();
    let release = Instant::now();
    release_pointer(ui, target)?;
    let model_ready = Instant::now();
    if qualify {
        freeze_pointer_frame_clock(ui);
    }
    let drawn = surface.draw();
    let end = Instant::now();
    assert!(
        drawn,
        "A real next-page tap must schedule its software frame"
    );
    let up = take_pointer_turn_work();
    Ok(PointerTurnSample {
        press_ns,
        release_ns: (model_ready - release).as_nanos() as u64,
        draw_ns: (end - model_ready).as_nanos() as u64,
        release_to_draw_ns: (end - release).as_nanos() as u64,
        press_model_publications: down.models,
        release_model_publications: up.models,
        model_publications: down.models + up.models,
        catalog_projections: down.catalogs + up.catalogs,
        weight_builds: down.weights.builds + up.weights.builds,
        weight_uid_inserts: down.weights.uid_inserts + up.weights.uid_inserts,
        weight_chapter_lookups: down.weights.chapter_lookups + up.weights.chapter_lookups,
        page: ui.global::<ReaderModel>().get_page(),
        anchor: 0,
    })
}

fn pointer_turn_quantiles(samples: &[PointerTurnSample], percent: usize) -> serde_json::Value {
    let quantile = |field: fn(&PointerTurnSample) -> u64| {
        let mut values: Vec<_> = samples.iter().map(field).collect();
        values.sort_unstable();
        values[(values.len() * percent).div_ceil(100) - 1]
    };
    serde_json::json!({
        "press_ns": quantile(|sample| sample.press_ns),
        "release_ns": quantile(|sample| sample.release_ns),
        "draw_ns": quantile(|sample| sample.draw_ns),
        "release_to_draw_ns": quantile(|sample| sample.release_to_draw_ns),
    })
}

fn run_pointer_turns(purpose: PointerTurnPurpose) -> Result<()> {
    let windows = Rc::new(RefCell::new(Vec::new()));
    slint::platform::set_platform(Box::new(ReaderTestPlatform {
        windows: windows.clone(),
        elapsed: Rc::new(Cell::new(Duration::ZERO)),
    }))?;
    let metrics = reader_test_metrics()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let body: String = (0..128)
        .map(|paragraph| {
            format!(
                "Public paragraph {paragraph:03}: A reader keeps exact Unicode anchors for \u{96ea}\u{5c71} and \u{6c5f}\u{6d41} while moving between neighboring pages.\n"
            )
        })
        .collect();
    for count in [24, 1863] {
        let directory = tempfile::tempdir()?;
        let (ui, application) = attach_reader_fixture(directory.path(), &metrics, &runtime)?;
        seed_pointer_turn_reader(&mut application.borrow_mut(), count, &body)?;
        let qualify = matches!(purpose, PointerTurnPurpose::Qualification(_));
        if qualify {
            freeze_pointer_frame_clock(&ui);
        }
        let mut surface = PointerTurnSurface::primed(&ui, windows.borrow_mut().pop().unwrap());
        assert_eq!((surface.width, surface.height), (930, 1240));
        let source = check_pointer_turn_page(&application.borrow(), &ui, count, &body, 1)?;
        let (warmups, measured) = if matches!(purpose, PointerTurnPurpose::Measurement) {
            (3, 24)
        } else {
            (0, 1)
        };
        let mut samples = Vec::new();
        for iteration in 0..warmups + measured {
            let mut sample = sample_pointer_turn(&ui, &mut surface, qualify)?;
            sample.anchor = check_pointer_turn_page(&application.borrow(), &ui, count, &body, 2)?;
            assert!(sample.anchor > source);
            if iteration >= warmups {
                if matches!(purpose, PointerTurnPurpose::Regression) {
                    assert_eq!(
                        (
                            sample.press_model_publications,
                            sample.release_model_publications
                        ),
                        (0, 1)
                    );
                    assert_eq!(sample.catalog_projections, 0);
                    assert_eq!(sample.weight_builds, 0);
                }
                samples.push(sample);
            }
            if iteration + 1 < warmups + measured {
                let previous = LogicalPosition::new(186.0, 420.0);
                press_pointer(&ui, previous)?;
                release_pointer(&ui, previous)?;
                assert!(surface.draw());
                assert_eq!(
                    check_pointer_turn_page(&application.borrow(), &ui, count, &body, 1)?,
                    source
                );
            }
        }
        match &purpose {
            PointerTurnPurpose::Measurement => println!(
                "READER_TURN_JSON {}",
                serde_json::json!({
                    "chapters": count,
                    "warmups": warmups,
                    "samples": samples,
                    "p50_ns": pointer_turn_quantiles(&samples, 50),
                    "p95_ns": pointer_turn_quantiles(&samples, 95),
                })
            ),
            PointerTurnPurpose::Qualification(directory) => {
                surface.write_ppm(directory.join(format!("reader-turn-{count}.ppm")))?
            }
            PointerTurnPurpose::Regression => {}
        }
        application.borrow_mut().terminal_shutdown()?;
        ui.hide()?;
    }
    Ok(())
}

#[test]
fn ordinary_pointer_turn_projects_only_the_new_page() -> Result<()> {
    std::thread::spawn(|| run_pointer_turns(PointerTurnPurpose::Regression))
        .join()
        .unwrap()
}

#[test]
#[ignore = "software pointer and draw timing; not Kindle panel latency"]
fn measure_ordinary_pointer_turns() -> Result<()> {
    std::thread::spawn(|| run_pointer_turns(PointerTurnPurpose::Measurement))
        .join()
        .unwrap()
}

#[test]
#[ignore = "writes public software frames only to an explicitly supplied directory"]
fn qualify_ordinary_pointer_turn_frames() -> Result<()> {
    let directory = std::env::var_os("WEREAD_READER_TURN_FRAME_DIR")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| {
            anyhow::anyhow!("WEREAD_READER_TURN_FRAME_DIR must name an explicit output directory")
        })?;
    anyhow::ensure!(
        directory.is_absolute() && directory.is_dir(),
        "An existing absolute output directory is required"
    );
    std::thread::spawn(move || run_pointer_turns(PointerTurnPurpose::Qualification(directory)))
        .join()
        .unwrap()
}

#[test]
fn next_chapter_preload_activates_near_chapter_end_and_consumes_on_turn() -> Result<()> {
    std::thread::spawn(|| -> Result<()> {
        let windows = Rc::new(RefCell::new(Vec::new()));
        slint::platform::set_platform(Box::new(ReaderTestPlatform {
            windows: windows.clone(),
            elapsed: Rc::new(Cell::new(Duration::ZERO)),
        }))?;
        let metrics = reader_test_metrics()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let directory = tempfile::tempdir()?;
        let (ui, application) = attach_reader_fixture(directory.path(), &metrics, &runtime)?;
        let ch0_body: String = (0..18)
            .map(|i| format!("Chapter 0 paragraph {i:02}: Short chapter text for preload testing.\n"))
            .collect();
        let ch1_body: String = (0..24)
            .map(|i| format!("Chapter 1 paragraph {i:02}: Preloaded next chapter content ready for instant turn.\n"))
            .collect();
        {
            let mut app = application.borrow_mut();
            app.prefs.pull_on_open = false;
            app.prefs.push_on_close = false;
            app.prefs.report_time = false;
            app.store.upsert_book(&Book {
                source: "local".into(),
                total_chapters: 2,
                cached_chapters: 2,
                ..Book::new("preload-book", "Preload Fixture")
            })?;
            app.store.upsert_chapters(&[
                Chapter {
                    id: "preload-ch-0".into(),
                    book_id: "preload-book".into(),
                    index: 0,
                    title: "Chapter 1".into(),
                    cached: true,
                    body: Some(ch0_body.clone()),
                    content_status: ContentStatus::Full,
                    content_account_key: String::new(),
                },
                Chapter {
                    id: "preload-ch-1".into(),
                    book_id: "preload-book".into(),
                    index: 1,
                    title: "Chapter 2".into(),
                    cached: true,
                    body: Some(ch1_body.clone()),
                    content_status: ContentStatus::Full,
                    content_account_key: String::new(),
                },
            ])?;
            app.load_local_reader("preload-book", 0, Some(0))?;
            let last_index = app.reader.paginator.as_ref().unwrap().pages.len() - 1;
            app.reader.paginator.as_mut().unwrap().set_page(last_index);
            app.render()?;
            assert!(app.reader.pending_next_chapter_preload.is_some());
            app.tick()?;
            assert!(app.reader.preloaded_next_chapter.is_some());
            assert!(app.reader.pending_next_chapter_preload.is_none());

            // Advancing past the last page consumes the preloaded chapter directly.
            app.dispatch("reader", "turn", "1")?;
            assert_eq!(app.route, Route::Reader("preload-book".into(), 1));
            assert_eq!(app.reader.body, ch1_body);
            assert!(app.reader.preloaded_next_chapter.is_none());
            assert_eq!(ui.global::<ReaderModel>().get_page(), 1);
            // Idle ticks incrementally warm the next page's glyphs and then mark it complete.
            for _ in 0..8 {
                app.tick()?;
            }
            assert!(app.reader.prewarmed_glyph_target.is_some());
        }
        application.borrow_mut().terminal_shutdown()?;
        ui.hide()?;
        Ok(())
    })
    .join()
    .unwrap()
}

#[test]
fn prerendered_next_page_queues_fast_frame_and_commits_position_after_present() -> Result<()> {
    use crate::platform::{FrameRenderSpec, PreRenderedGrayFrame, RenderSink};
    use std::sync::{Arc, Mutex};

    struct MockFastRenderSink {
        spec: FrameRenderSpec,
        rendered_calls: Mutex<usize>,
        queued: Mutex<Vec<PreRenderedGrayFrame>>,
    }

    impl RenderSink for MockFastRenderSink {
        fn set_dark_mode(&self, _: bool) -> std::result::Result<(), crate::platform::PlatformError> {
            Ok(())
        }
        fn current_frame_spec(&self) -> Option<FrameRenderSpec> {
            Some(self.spec)
        }
        fn render_offscreen_gray_frame(
            &self,
            spec: FrameRenderSpec,
            _scale_factor: f32,
        ) -> Option<PreRenderedGrayFrame> {
            *self.rendered_calls.lock().unwrap() += 1;
            Some(PreRenderedGrayFrame {
                spec,
                pixels: Arc::from(vec![0xaa; (spec.width * spec.height) as usize]),
            })
        }
        fn queue_prerendered_frame(
            &self,
            frame: PreRenderedGrayFrame,
        ) -> std::result::Result<bool, crate::platform::PlatformError> {
            self.queued.lock().unwrap().push(frame);
            Ok(true)
        }
    }

    std::thread::spawn(|| -> Result<()> {
        let windows = Rc::new(RefCell::new(Vec::new()));
        slint::platform::set_platform(Box::new(ReaderTestPlatform {
            windows: windows.clone(),
            elapsed: Rc::new(Cell::new(Duration::ZERO)),
        }))?;
        let metrics = reader_test_metrics()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let directory = tempfile::tempdir()?;
        let (ui, application) = attach_reader_fixture(directory.path(), &metrics, &runtime)?;
        let sink = Arc::new(MockFastRenderSink {
            spec: FrameRenderSpec {
                width: 16,
                height: 16,
                rotation: 0,
                invert: false,
                black_and_white: false,
            },
            rendered_calls: Mutex::new(0),
            queued: Mutex::new(Vec::new()),
        });
        let body: String = (0..128)
            .map(|p| format!("Paragraph {p:03}: Clean text page for offscreen prerender verification.\n"))
            .collect();
        {
            let mut app = application.borrow_mut();
            app.platform.set_render_sink(sink.clone())?;
            seed_pointer_turn_reader(&mut app, 6, &body)?;
            // Seed puts us on page index 1 (>0); idle tick pre-renders page index 2.
            app.tick()?;
            assert_eq!(*sink.rendered_calls.lock().unwrap(), 1);
            assert!(app.reader.prerendered_next_page.is_some());

            // Forward page turn consumes the pre-rendered frame without touching ReaderModel yet.
            let expected_start = app.reader.paginator.as_ref().unwrap().pages[2].start;
            app.dispatch("reader", "turn", "1")?;
            assert_eq!(sink.queued.lock().unwrap().len(), 1);
            assert!(app.reader.pending_fast_turn_commit);
            assert!(app.reader.fast_turn_model_stale);

            // Post-present callback commits SQLite position and pre-renders page index 3 immediately.
            app.on_fast_frame_presented(true)?;
            assert!(!app.reader.pending_fast_turn_commit);
            let saved = app.store.position(POINTER_TURN_BOOK)?.unwrap();
            assert_eq!(saved.char_offset, expected_start);
            assert_eq!(*sink.rendered_calls.lock().unwrap(), 2);
            assert!(app.reader.prerendered_next_page.is_some());

            // Seed the next chapter body locally, then advance to the last page of
            // the current chapter; tick preloads next chapter and pre-renders page 0.
            let current_chapter = app.reader.chapter_index;
            app.store.upsert_chapters(&[Chapter {
                id: format!("pointer-turn-{}", current_chapter + 1),
                book_id: POINTER_TURN_BOOK.into(),
                index: current_chapter + 1,
                title: format!("Public chapter {}", current_chapter + 1),
                cached: true,
                body: Some(body.clone()),
                content_status: ContentStatus::Full,
                ..Default::default()
            }])?;
            let last_index = app.reader.paginator.as_ref().unwrap().pages.len() - 1;
            app.reader.paginator.as_mut().unwrap().set_page(last_index);
            app.render()?;
            app.tick()?;
            assert!(app.reader.preloaded_next_chapter.is_some());
            assert_eq!(
                app.reader
                    .prerendered_next_page
                    .as_ref()
                    .map(|p| (p.key.chapter_index, p.key.page_index)),
                Some((current_chapter + 1, 0))
            );

            // Cross-chapter forward turn consumes the pre-rendered page 0 frame directly.
            app.dispatch("reader", "turn", "1")?;
            assert_eq!(
                app.route,
                Route::Reader(POINTER_TURN_BOOK.into(), current_chapter + 1)
            );
            assert_eq!(sink.queued.lock().unwrap().len(), 2);
            assert!(app.reader.pending_fast_turn_commit);
            assert!(app.reader.fast_turn_model_stale);
            assert!(app.reader.fast_turn_chapter_changed);

            // Post-present commits chapter + 1 position and pre-renders chapter + 1 page 1.
            app.on_fast_frame_presented(true)?;
            assert!(!app.reader.pending_fast_turn_commit);
            let saved_next = app.store.position(POINTER_TURN_BOOK)?.unwrap();
            assert_eq!(saved_next.chapter_index, current_chapter + 1);
            assert_eq!(saved_next.char_offset, 0);
            assert_eq!(
                app.reader
                    .prerendered_next_page
                    .as_ref()
                    .map(|p| (p.key.chapter_index, p.key.page_index)),
                Some((current_chapter + 1, 1))
            );

            // Turning from page 0 -> page 1 of the new chapter uses Route B and
            // retains page 0 in prerendered_prev_page with zero extra render work.
            app.dispatch("reader", "turn", "1")?;
            assert_eq!(sink.queued.lock().unwrap().len(), 3);
            assert_eq!(
                app.reader
                    .prerendered_prev_page
                    .as_ref()
                    .map(|p| (p.key.chapter_index, p.key.page_index)),
                Some((current_chapter + 1, 0))
            );
            app.on_fast_frame_presented(true)?;
            assert_eq!(
                app.reader.paginator.as_ref().unwrap().current_index(),
                1
            );

            // Backward turn page 1 -> page 0 hits Route B directly and pre-renders
            // the stashed previous chapter's last page inside on_fast_frame_presented.
            app.dispatch("reader", "turn", "-1")?;
            assert_eq!(sink.queued.lock().unwrap().len(), 4);
            assert_eq!(
                app.reader.paginator.as_ref().unwrap().current_index(),
                0
            );
            assert_eq!(
                app.reader
                    .prerendered_next_page
                    .as_ref()
                    .map(|p| (p.key.chapter_index, p.key.page_index)),
                Some((current_chapter + 1, 1))
            );
            app.on_fast_frame_presented(true)?;
            assert_eq!(
                app.reader
                    .prerendered_prev_page
                    .as_ref()
                    .map(|p| (p.key.chapter_index, p.key.page_index)),
                Some((current_chapter, last_index))
            );

            // Cross-chapter backward turn page 0 -> previous chapter last page also hits Route B.
            app.dispatch("reader", "turn", "-1")?;
            assert_eq!(
                app.route,
                Route::Reader(POINTER_TURN_BOOK.into(), current_chapter)
            );
            assert_eq!(sink.queued.lock().unwrap().len(), 5);
            assert_eq!(
                app.reader.paginator.as_ref().unwrap().current_index(),
                last_index
            );
            app.on_fast_frame_presented(true)?;
            let saved_back = app.store.position(POINTER_TURN_BOOK)?.unwrap();
            assert_eq!(saved_back.chapter_index, current_chapter);

            // Opening the reader menu syncs the full ReaderModel (clearing stale flags).
            app.dispatch("reader", "tap", "0.5")?;
            assert!(!app.reader.fast_turn_chapter_changed);
            assert!(!app.reader.fast_turn_model_stale);
            assert_eq!(
                ui.global::<ReaderModel>().get_page(),
                last_index as i32 + 1
            );

            // Bookmarks, personal annotations, and popular underlines must still
            // allow Route B pre-rendering on text pages and invalidate cleanly.
            app.dispatch("reader", "menu", "false")?;
            app.reader.paginator.as_mut().unwrap().set_page(0);
            app.confirm_reader_position()?;
            let next_page = app.reader.paginator.as_ref().unwrap().pages[1].clone();
            app.store.save_bookmark(&crate::domain::Bookmark {
                id: "bm-route-b".into(),
                book_id: POINTER_TURN_BOOK.into(),
                chapter_index: current_chapter,
                char_offset: next_page.start,
                label: "Bookmark".into(),
                created_at: 1,
            })?;
            app.store.save_annotation(&crate::domain::Annotation {
                id: "note-route-b".into(),
                book_id: POINTER_TURN_BOOK.into(),
                chapter_index: current_chapter,
                start: next_page.start,
                end: (next_page.start + 12).min(next_page.end),
                quote: "Paragraph".into(),
                note: String::new(),
                created_at: 1,
            })?;
            app.reader.replace_underlines(vec![crate::source::RemoteUnderline {
                range: format!(
                    "{}-{}",
                    next_page.start,
                    (next_page.start + 15).min(next_page.end)
                ),
                text: "Clean text page".into(),
                count: 42,
                thoughts: 3,
            }]);
            app.prefs.mine = true;
            app.prefs.popular = true;
            app.reader.bump_marks_revision();
            app.render()?;
            assert!(app.reader.chapter_cache.as_ref().unwrap().has_bookmarks);
            assert!(app.reader.chapter_cache.as_ref().unwrap().has_annotations);

            let renders_before = *sink.rendered_calls.lock().unwrap();
            let queued_before = sink.queued.lock().unwrap().len();
            app.tick()?;
            assert_eq!(*sink.rendered_calls.lock().unwrap(), renders_before + 1);
            assert_eq!(
                app.reader
                    .prerendered_next_page
                    .as_ref()
                    .map(|p| (p.key.chapter_index, p.key.page_index, p.key.mine, p.key.popular)),
                Some((current_chapter, 1, true, true))
            );
            let cached_marks_rev = app.reader.prerendered_next_page.as_ref().unwrap().key.marks_revision;
            app.dispatch("reader", "turn", "1")?;
            assert_eq!(sink.queued.lock().unwrap().len(), queued_before + 1);
            app.on_fast_frame_presented(true)?;

            // Toggling a bookmark bumps marks_revision and clears cached frames.
            app.dispatch("reader", "bookmark", "")?;
            assert_ne!(app.reader.marks_revision, cached_marks_rev);
            assert!(app.reader.prerendered_next_page.is_none());

            // Cross-chapter forward and backward turns into a chapter with cached
            // popular underlines must still hit Route B and install the underlines.
            ui.global::<ShellModel>().set_toast("".into());
            app.toast_until = None;
            let next_chapter = current_chapter + 1;
            let next_uid = format!("pointer-turn-{next_chapter}");
            app.store.set_setting(
                &format!("underlines:{POINTER_TURN_BOOK}:{next_uid}"),
                &vec![serde_json::json!({
                    "range": "0-24",
                    "text": "Paragraph 000: Clean tex",
                    "count": 88,
                    "thoughts": 4
                })],
            )?;
            app.reader.preloaded_next_chapter = None;
            app.reader.preloaded_prev_chapter = None;
            app.reader.clear_prerendered_frames();
            let last_index = app.reader.paginator.as_ref().unwrap().pages.len() - 1;
            app.reader.paginator.as_mut().unwrap().set_page(last_index);
            app.render()?;
            app.tick()?;
            assert!(
                app.reader
                    .preloaded_next_chapter
                    .as_ref()
                    .and_then(|p| p.chapter_cache.as_ref())
                    .is_some(),
                "preloaded next chapter with cached underlines must retain chapter_cache"
            );
            assert_eq!(
                app.reader
                    .prerendered_next_page
                    .as_ref()
                    .map(|p| (p.key.chapter_index, p.key.page_index)),
                Some((next_chapter, 0))
            );
            let queued_before_xchap = sink.queued.lock().unwrap().len();
            app.dispatch("reader", "turn", "1")?;
            assert_eq!(sink.queued.lock().unwrap().len(), queued_before_xchap + 1);
            assert_eq!(
                app.route,
                Route::Reader(POINTER_TURN_BOOK.into(), next_chapter)
            );
            assert_eq!(app.reader.underlines.len(), 1);
            assert_eq!(app.reader.underlines[0].count, 88);
            app.on_fast_frame_presented(true)?;
            assert!(app.reader.prerendered_current_page.is_some());
            // Next idle tick pre-renders the stashed previous chapter's last page
            // (with its stashed underlines) for backward cross-chapter Route B.
            app.tick()?;

            // Turning back across the boundary preserves Route B in reverse too.
            let queued_before_xchap_back = sink.queued.lock().unwrap().len();
            app.dispatch("reader", "turn", "-1")?;
            assert_eq!(
                sink.queued.lock().unwrap().len(),
                queued_before_xchap_back + 1
            );
            assert_eq!(
                app.route,
                Route::Reader(POINTER_TURN_BOOK.into(), current_chapter)
            );
            app.on_fast_frame_presented(true)?;
        }
        application.borrow_mut().terminal_shutdown()?;
        ui.hide()?;
        Ok(())
    })
    .join()
    .unwrap()
}

#[test]
fn inline_illustration_pages_predecode_and_use_route_b_with_hardware_y4_regions() -> Result<()> {
    use crate::platform::{FrameRenderSpec, ImageRegion, PreRenderedGrayFrame, RenderSink};
    use crate::preferences::ImageDithering;
    use crate::source::images::{DownloadedChapterImages, ImageAsset};
    use sha2::{Digest, Sha256};
    use std::sync::Mutex;

    struct ImageFastRenderSink {
        spec: FrameRenderSpec,
        queued: Mutex<Vec<PreRenderedGrayFrame>>,
        y4_history: Mutex<Vec<Vec<ImageRegion>>>,
    }

    impl RenderSink for ImageFastRenderSink {
        fn set_dark_mode(&self, _: bool) -> std::result::Result<(), crate::platform::PlatformError> {
            Ok(())
        }
        fn hardware_y4_available(&self) -> bool {
            true
        }
        fn set_hardware_y4_for_frame(
            &self,
            regions: &[ImageRegion],
        ) -> std::result::Result<(), crate::platform::PlatformError> {
            self.y4_history.lock().unwrap().push(regions.to_vec());
            Ok(())
        }
        fn current_frame_spec(&self) -> Option<FrameRenderSpec> {
            Some(self.spec)
        }
        fn render_offscreen_gray_frame(
            &self,
            spec: FrameRenderSpec,
            _scale_factor: f32,
        ) -> Option<PreRenderedGrayFrame> {
            Some(PreRenderedGrayFrame {
                spec,
                pixels: Arc::from(vec![0xbb; (spec.width * spec.height) as usize]),
            })
        }
        fn queue_prerendered_frame(
            &self,
            frame: PreRenderedGrayFrame,
        ) -> std::result::Result<bool, crate::platform::PlatformError> {
            self.queued.lock().unwrap().push(frame);
            Ok(true)
        }
    }

    std::thread::spawn(|| -> Result<()> {
        let windows = Rc::new(RefCell::new(Vec::new()));
        slint::platform::set_platform(Box::new(ReaderTestPlatform {
            windows: windows.clone(),
            elapsed: Rc::new(Cell::new(Duration::ZERO)),
        }))?;
        let metrics = reader_test_metrics()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let directory = tempfile::tempdir()?;
        let (ui, application) = attach_reader_fixture(directory.path(), &metrics, &runtime)?;
        let sink = Arc::new(ImageFastRenderSink {
            spec: FrameRenderSpec {
                width: 120,
                height: 160,
                rotation: 0,
                invert: false,
                black_and_white: false,
            },
            queued: Mutex::new(Vec::new()),
            y4_history: Mutex::new(Vec::new()),
        });
        {
            let mut app = application.borrow_mut();
            app.platform.set_render_sink(sink.clone())?;
            app.prefs.image_dithering = ImageDithering::Hardware;
            // Build a multi-page chapter HTML with an inline illustration on a later page.
            let para = "Reading on Kindle Scribe with pre-decoded inline illustrations keeps page turns instantaneous. ".repeat(14);
            let html = format!(
                "<p>{para}</p><p>{para}</p><p>{para}</p><p>{para}</p><p>{para}</p><img src=\"fig-01.png\" width=\"600\" height=\"1000\" alt=\"Figure 1\"/><p>{para}</p><p>{para}</p>"
            );
            let canonical_text =
                format!("{para}\n\n{para}\n\n{para}\n\n{para}\n\n{para}\n\n{para}\n\n{para}");
            seed_pointer_turn_reader(&mut app, 4, &canonical_text)?;
            let book_id = POINTER_TURN_BOOK.to_string();
            let chapter_index = 2u32;
            let chapter = app
                .store
                .chapter(&book_id, chapter_index)?
                .expect("fixture chapter");

            let gray = image::GrayImage::from_fn(600, 1000, |x, y| {
                image::Luma([((x + y) % 256) as u8])
            });
            let mut png_bytes = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageLuma8(gray)
                .write_to(&mut png_bytes, image::ImageFormat::Png)?;
            let png_bytes = png_bytes.into_inner();
            let asset_id = hex::encode(Sha256::digest(&png_bytes));
            let downloaded = DownloadedChapterImages {
                assets: vec![ImageAsset {
                    id: asset_id.clone(),
                    media_type: "image/png".into(),
                    extension: "png".into(),
                    source_names: vec!["fig-01.png".into()],
                    bytes: png_bytes,
                }],
                source_to_asset: std::collections::BTreeMap::from([(
                    "fig-01.png".to_string(),
                    asset_id,
                )]),
            };
            app.book_assets.get(&app.store)?.commit_chapter(
                &app.store,
                &book_id,
                &chapter.id,
                &html,
                &canonical_text,
                Some(&downloaded),
            )?;

            // Reload chapter so paginator places the inline image.
            app.load_local_reader(&book_id, chapter_index, Some(0))?;
            let img_page_index = app
                .reader
                .paginator
                .as_ref()
                .unwrap()
                .pages
                .iter()
                .position(|p| !p.images.is_empty())
                .expect("chapter should contain a placed illustration page");
            assert!(
                img_page_index > 0,
                "illustration should sit after page 0 so we can turn into it"
            );

            // Position on the page immediately preceding the illustration page.
            app.reader
                .paginator
                .as_mut()
                .unwrap()
                .set_page(img_page_index - 1);
            app.reader.clear_prerendered_frames();
            app.render()?;
            assert!(
                app.reader.chapter_cache.as_ref().unwrap().has_images,
                "chapter_cache.has_images must reflect images on later pages, not only the current page"
            );

            // Stage 1: first prerender poll kicks off background image pre-decode.
            assert!(!app.poll_reader_prerender_next_page());
            assert!(app.image_preparation_busy());
            for _ in 0..500 {
                if app.poll_image_preparation_outcome()?
                    == super::image_preparation::ImagePreparationPoll::PrefetchReady
                    && !app.image_preparation_busy()
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(!app.image_preparation_busy());

            // Stage 2: Hardware Y4 illustration pages skip wasted offscreen Gray8
            // prerendering (which Kindle's fast-frame path rejects because Y4 needs
            // the RGB fallback buffer). Stage 1 already pre-decoded the image pixels,
            // so turning onto the page hits Route A with loaded=true immediately and
            // applies hardware Y4 regions cleanly.
            assert!(
                !app.poll_reader_prerender_next_page(),
                "Hardware Y4 illustration page should skip wasted Gray8 offscreen prerender"
            );
            assert!(app.reader.prerendered_next_page.is_none());

            let queued_before = sink.queued.lock().unwrap().len();
            app.dispatch("reader", "turn", "1")?;
            assert_eq!(sink.queued.lock().unwrap().len(), queued_before);
            assert_eq!(
                app.reader.paginator.as_ref().unwrap().current_index(),
                img_page_index
            );
            let images_model = ui.global::<ReaderModel>().get_images();
            assert!(
                slint::Model::row_count(&images_model) > 0,
                "Route A turn onto pre-decoded illustration page must publish ReaderModel.images"
            );
            assert!(
                slint::Model::iter(&images_model).all(|row| row.loaded),
                "pre-decoded illustration page must be immediately loaded with zero placeholder"
            );
            assert!(
                sink.y4_history
                    .lock()
                    .unwrap()
                    .last()
                    .is_some_and(|regions| !regions.is_empty()),
                "Route A enter on illustration page must apply hardware Y4 regions"
            );
            app.on_frame_presented()?;
            // Pre-render the previous text page and turn back: Route B succeeds and clears Y4 regions.
            assert!(app.poll_reader_prerender_prev_page());
            let queued_back = sink.queued.lock().unwrap().len();
            app.dispatch("reader", "turn", "-1")?;
            assert_eq!(sink.queued.lock().unwrap().len(), queued_back + 1);
            assert!(
                sink.y4_history
                    .lock()
                    .unwrap()
                    .last()
                    .is_some_and(|regions| regions.is_empty()),
                "Route B return to text page must clear hardware Y4 regions"
            );
            app.on_fast_frame_presented(true)?;

            // Turning into and out of the illustration page without a Route B cached
            // frame must still publish and clear ReaderModel.images via the fast turn path.
            app.reader.clear_prerendered_frames();
            app.render()?;
            assert!(app.reader.chapter_cache.as_ref().unwrap().has_images);
            assert_eq!(slint::Model::row_count(&ui.global::<ReaderModel>().get_images()), 0);
            app.dispatch("reader", "turn", "1")?;
            assert_eq!(
                app.reader.paginator.as_ref().unwrap().current_index(),
                img_page_index
            );
            assert!(
                slint::Model::row_count(&ui.global::<ReaderModel>().get_images()) > 0,
                "intra-chapter turn onto an illustration page must publish ReaderModel.images"
            );
            app.dispatch("reader", "turn", "-1")?;
            assert_eq!(
                slint::Model::row_count(&ui.global::<ReaderModel>().get_images()),
                0,
                "intra-chapter turn back to a text-only page must clear ReaderModel.images"
            );
        }
        application.borrow_mut().terminal_shutdown()?;
        ui.hide()?;
        Ok(())
    })
    .join()
    .unwrap()
}
