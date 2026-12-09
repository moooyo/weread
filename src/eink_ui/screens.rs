//! Monochrome E-ink screen renderers for Library, Bookstore/Search, Book Detail,
//! Auth/QR Login, Auxiliary (Notes / Statistics / Settings & Local Import), and
//! Sleep Cover, localized via `crate::i18n`.

use kindle_eink_ui::{
    Align, BoxStyle, Edges, GrayImageRef, IconId, ImageFit, Justify, LayoutStyle, PopoverItem,
    PressStyle, Size, TextAlign, TextStyle, ThemeMetrics, Ui, action_button, bottom_nav,
    cover_card, empty_state, filter_chip, page_bar, page_header, popover_menu, sleep_screen,
    tab_strip, text_input, toast, toggle_row, touch_keyboard,
};

use crate::i18n;

use super::{Action, AuxTab, LibraryFilter, LibrarySort, NavTab, WereadEinkApp};

/// Responsive `(columns, rows_per_page)` for the Library cover grid across
/// portrait and landscape orientations on KSC and KPW6.
pub const fn library_grid_dims(t: &ThemeMetrics) -> (u16, usize) {
    if t.landscape {
        (4, 1)
    } else if t.scribe {
        (4, 2)
    } else {
        (3, 2)
    }
}

/// Number of books shown per Library page for `t`.
pub const fn library_page_size(t: &ThemeMetrics) -> usize {
    let (cols, rows) = library_grid_dims(t);
    (cols as usize) * rows
}

/// Render the shared 4-tab bottom navigation bar.
fn render_bottom_nav(ui: &mut Ui<'_, Action>, active: NavTab) {
    let idx = match active {
        NavTab::Library => 0,
        NavTab::Bookstore => 1,
        NavTab::Notes => 2,
        NavTab::Profile => 3,
    };
    let lbl_lib = i18n::text("library");
    let lbl_store = i18n::text("store");
    let lbl_notes = i18n::text("notes");
    let lbl_profile = i18n::text("settings");
    bottom_nav(
        ui,
        &[
            (IconId::Book, lbl_lib.as_str(), Action::SelectNavTab(NavTab::Library)),
            (
                IconId::Search,
                lbl_store.as_str(),
                Action::SelectNavTab(NavTab::Bookstore),
            ),
            (
                IconId::Bookmark,
                lbl_notes.as_str(),
                Action::SelectNavTab(NavTab::Notes),
            ),
            (
                IconId::Settings,
                lbl_profile.as_str(),
                Action::SelectNavTab(NavTab::Profile),
            ),
        ],
        idx,
    );
}

/// 1. Library / Bookshelf screen (KSC 4-col / KPW6 3-col cover grid).
pub fn render_library_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let (cols, rows_per_page) = library_grid_dims(&t);
    let per_page = (cols as usize) * rows_per_page;

    let filtered = app.filtered_library_books();
    let total_pages = filtered.len().div_ceil(per_page).max(1);
    let page = app.library_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(filtered.len());

    let title = if app.demo_mode {
        format!("{} ({})", i18n::text("my_shelf"), i18n::text("demo_notice"))
    } else {
        i18n::text("my_shelf")
    };
    let f_all = i18n::text("filter_all");
    let f_reading = i18n::text("filter_reading");
    let f_unread = i18n::text("filter_unread");
    let f_local = i18n::text("filter_local");

    ui.zstack(LayoutStyle::fill(), |ui| {
        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                &title,
                Some((IconId::Sliders, Action::ToggleSortPopover)),
                Some((IconId::Search, Action::SelectNavTab(NavTab::Bookstore))),
            );

            // Filter chip strip.
            ui.hstack(
                LayoutStyle::fill_width()
                    .with_padding(Edges::vh(t.gap_sm, t.margin))
                    .with_gap(t.gap_sm)
                    .with_align(Align::Center),
                |ui| {
                    filter_chip(
                        ui,
                        &f_all,
                        app.library_filter == LibraryFilter::All,
                        Action::SetLibraryFilter(LibraryFilter::All),
                    );
                    filter_chip(
                        ui,
                        &f_reading,
                        app.library_filter == LibraryFilter::Reading,
                        Action::SetLibraryFilter(LibraryFilter::Reading),
                    );
                    filter_chip(
                        ui,
                        &f_unread,
                        app.library_filter == LibraryFilter::Unread,
                        Action::SetLibraryFilter(LibraryFilter::Unread),
                    );
                    filter_chip(
                        ui,
                        &f_local,
                        app.library_filter == LibraryFilter::Local,
                        Action::SetLibraryFilter(LibraryFilter::Local),
                    );
                },
            );

            // Responsive 4-col (KSC) / 3-col (KPW6) cover grid.
            ui.vstack(
                LayoutStyle::fill().with_padding(Edges::vh(t.gap_sm, t.margin)),
                |ui| {
                    if filtered.is_empty() {
                        let empty_title = i18n::text("empty_library");
                        let empty_hint = i18n::text("empty_library_hint");
                        let cta_label = i18n::text("browse_store");
                        empty_state(
                            ui,
                            IconId::Book,
                            &empty_title,
                            Some(&empty_hint),
                            Some((cta_label.as_str(), Action::SelectNavTab(NavTab::Bookstore))),
                        );
                    } else {
                        ui.grid(
                            cols,
                            LayoutStyle::fill_width().with_gap(t.gap_md),
                            |ui| {
                                for book in &filtered[start..end] {
                                    let cover = app.covers.get_loaded(&book.id);
                                    let progress = format_book_progress(book.progress, book.finished);
                                    let author = if book.author.is_empty() {
                                        None
                                    } else {
                                        Some(book.author.as_str())
                                    };
                                    cover_card(
                                        ui,
                                        &book.title,
                                        author,
                                        cover,
                                        Some(&progress),
                                        Action::OpenBookDetail(book.id.clone()),
                                    );
                                }
                            },
                        );
                    }
                },
            );

            page_bar(
                ui,
                page + 1,
                total_pages,
                (page > 0).then(|| Action::SetLibraryPage(page - 1)),
                (page + 1 < total_pages).then(|| Action::SetLibraryPage(page + 1)),
            );

            render_bottom_nav(ui, NavTab::Library);
        });

        // Optional sort & actions popover wrapped in a modal event barrier.
        if app.show_sort_popover {
            let pop_title = i18n::text("sort_bookshelf");
            let s_recent = i18n::text("sort_recent");
            let s_title = i18n::text("title");
            let s_progress = i18n::text("progress");
            let s_sync = i18n::text("sync");
            let s_auth = i18n::text("login_title");
            let s_sleep = i18n::text("sleep_cover_preview");

            ui.modal_barrier(
                LayoutStyle::fill()
                    .with_padding(Edges::new(t.header_height + 6, t.margin, 0, t.margin))
                    .with_align(Align::Start),
                BoxStyle::default(),
                Some(Action::ToggleSortPopover),
                |ui| {
                    popover_menu(
                        ui,
                        Some(&pop_title),
                        &[
                            PopoverItem::new(
                                &s_recent,
                                Action::SetLibrarySort(LibrarySort::Recent),
                            )
                            .with_checked(app.library_sort == LibrarySort::Recent),
                            PopoverItem::new(&s_title, Action::SetLibrarySort(LibrarySort::Title))
                                .with_checked(app.library_sort == LibrarySort::Title),
                            PopoverItem::new(
                                &s_progress,
                                Action::SetLibrarySort(LibrarySort::Progress),
                            )
                            .with_checked(app.library_sort == LibrarySort::Progress),
                            PopoverItem::new(&s_sync, Action::SyncBookshelf)
                                .with_icon(IconId::Refresh),
                            PopoverItem::new(&s_auth, Action::OpenAuth).with_icon(IconId::Lock),
                            PopoverItem::new(&s_sleep, Action::EnterSleepCover)
                                .with_icon(IconId::Power),
                        ],
                    );
                },
            );
        }

        render_toast_overlay(ui, app.toast.as_deref());
    });
}

/// 2. Bookstore & Search screen with `TextInputState` + `touch_keyboard` + Pinyin IME.
pub fn render_bookstore_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let results = &app.search_results;
    let keyboard_open = app.ime.is_open();
    let per_page: usize = if keyboard_open {
        if t.landscape {
            if t.scribe { 3 } else { 1 }
        } else if t.scribe {
            5
        } else {
            3
        }
    } else if t.landscape {
        if t.scribe { 6 } else { 4 }
    } else if t.scribe {
        10
    } else {
        7
    };
    let total_pages = results.len().div_ceil(per_page).max(1);
    let page = app.search_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(results.len());

    let title = format!("{} · {}", i18n::text("store"), i18n::text("search"));
    let recent_lbl = format!("{}：", i18n::text("recent_searches"));
    let section_heading = if app.search_input.is_empty() {
        i18n::text("recommended_catalog")
    } else {
        i18n::text("search_results")
    };
    let on_shelf_lbl = i18n::text("on_shelf");

    ui.zstack(LayoutStyle::fill(), |ui| {
        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                &title,
                Some((IconId::Back, Action::SelectNavTab(NavTab::Library))),
                Some((IconId::Search, Action::ExecuteSearch)),
            );

            // Search input box with Pinyin composition preview & clear button.
            ui.vstack(
                LayoutStyle::fill_width()
                    .with_padding(Edges::vh(t.gap_sm, t.margin))
                    .with_gap(t.gap_sm),
                |ui| {
                    let comp = (!app.ime.input.composition.is_empty())
                        .then_some(app.ime.input.composition.as_str());
                    text_input(
                        ui,
                        &app.search_input,
                        comp,
                        Some(IconId::Search),
                        Action::FocusSearchInput,
                        Some(Action::ClearSearchInput),
                    );

                    // Recent query chips when input is empty (bounded count + label
                    // width on KPW6 so chips never overflow 636px, and hidden when
                    // the touch keyboard is open in landscape).
                    let show_recent = app.search_input.is_empty()
                        && !app.recent_queries.is_empty()
                        && !(keyboard_open && t.landscape);
                    if show_recent {
                        let max_chips = if t.scribe {
                            4
                        } else if t.landscape {
                            3
                        } else {
                            2
                        };
                        let max_chars = if t.scribe { 10 } else { 8 };
                        ui.hstack(
                            LayoutStyle::fill_width()
                                .with_gap(t.gap_sm)
                                .with_align(Align::Center),
                            |ui| {
                                ui.text(
                                    &recent_lbl,
                                    TextStyle::new(t.meta_size, t.palette.muted),
                                );
                                for q in app.recent_queries.iter().take(max_chips) {
                                    let clamped = clamp_chip_label(q, max_chars);
                                    recent_query_chip(
                                        ui,
                                        &clamped,
                                        Action::ApplyRecentQuery(q.clone()),
                                    );
                                }
                            },
                        );
                    }
                },
            );

            // Search results or recommended catalog.
            ui.vstack(
                LayoutStyle::fill()
                    .with_padding(Edges::vh(0, t.margin))
                    .with_gap(t.gap_sm),
                |ui| {
                    ui.text(
                        &section_heading,
                        TextStyle::new(t.caption_size, t.palette.secondary).with_bold(true),
                    );

                    if results.is_empty() {
                        let empty_title = i18n::text("no_results");
                        let empty_hint = i18n::text("search_hint");
                        let clear_lbl = i18n::text("clear");
                        empty_state(
                            ui,
                            IconId::Search,
                            &empty_title,
                            Some(&empty_hint),
                            Some((clear_lbl.as_str(), Action::ClearSearchInput)),
                        );
                    } else {
                        for book in &results[start..end] {
                            let meta = if book.on_shelf {
                                format!(
                                    "{on_shelf_lbl}  {}",
                                    format_book_progress(book.progress, book.finished)
                                )
                            } else {
                                book.category.clone()
                            };
                            let row = ui.panel(
                                LayoutStyle::fill_width()
                                    .with_height(Size::Fixed(t.row_height.max(t.touch)))
                                    .with_padding(Edges::vh(t.gap_sm, t.gap_md)),
                                BoxStyle::bordered(
                                    Some(t.palette.paper),
                                    t.palette.weak_line,
                                    t.rule_width,
                                ),
                                |ui| {
                                    ui.hstack(
                                        LayoutStyle::fill()
                                            .with_align(Align::Center)
                                            .with_justify(Justify::SpaceBetween)
                                            .with_gap(t.gap_md),
                                        |ui| {
                                            ui.vstack(LayoutStyle::fill_width().with_gap(2), |ui| {
                                                ui.text(
                                                    &book.title,
                                                    TextStyle::new(t.body_size, t.palette.ink)
                                                        .with_bold(true)
                                                        .with_max_lines(1),
                                                );
                                                ui.text(
                                                    &book.author,
                                                    TextStyle::new(t.meta_size, t.palette.muted)
                                                        .with_max_lines(1),
                                                );
                                            });
                                            ui.text(
                                                &meta,
                                                TextStyle::new(t.meta_size, t.palette.secondary)
                                                    .with_align(TextAlign::Right),
                                            );
                                        },
                                    );
                                },
                            );
                            ui.on_touch(
                                row,
                                Action::OpenBookDetail(book.id.clone()),
                                PressStyle::InvertBinary,
                            );
                        }
                    }
                },
            );

            if keyboard_open {
                touch_keyboard(ui, &app.ime, app.dictionary(), Action::Keyboard);
            } else {
                page_bar(
                    ui,
                    page + 1,
                    total_pages,
                    (page > 0).then(|| Action::SetSearchPage(page - 1)),
                    (page + 1 < total_pages).then(|| Action::SetSearchPage(page + 1)),
                );
                render_bottom_nav(ui, NavTab::Bookstore);
            }
        });

        render_toast_overlay(ui, app.toast.as_deref());
    });
}

/// 3. Book Detail screen: cover, metadata, intro, TOC preview, shelf toggle, start reading.
pub fn render_detail_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let detail_title = i18n::text("book_detail");
    let Some(book) = &app.detail_book else {
        let empty_t = i18n::text("no_book_selected");
        let empty_h = i18n::text("select_book_hint");
        let ret_lbl = i18n::text("return_library");
        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                &detail_title,
                Some((IconId::Back, Action::BackToLibrary)),
                None,
            );
            empty_state(
                ui,
                IconId::Book,
                &empty_t,
                Some(&empty_h),
                Some((ret_lbl.as_str(), Action::BackToLibrary)),
            );
        });
        return;
    };

    let cover = app.covers.get_loaded(&book.id);
    let compact_landscape = !t.scribe && t.landscape;
    let cover_w = if t.scribe {
        if t.landscape { 150 } else { 180 }
    } else if t.landscape {
        100
    } else {
        132
    };
    let cover_h = if t.scribe {
        if t.landscape { 200 } else { 248 }
    } else if t.landscape {
        128
    } else {
        184
    };
    let outer_pad = if compact_landscape {
        Edges::vh(t.gap_sm, t.margin)
    } else {
        Edges::all(t.margin)
    };
    let outer_gap = if compact_landscape { t.gap_sm } else { t.gap_md };
    let intro_lines = if t.scribe {
        if t.landscape { 3 } else { 6 }
    } else if t.landscape {
        2
    } else {
        4
    };
    let preview_count = if t.scribe {
        if t.landscape { 3 } else { 6 }
    } else if t.landscape {
        2
    } else {
        4
    };
    let chapters_summary = i18n::format(
        "chapter_count_summary",
        &[
            (
                "total",
                book.total_chapters
                    .max(app.detail_chapters.len() as u32)
                    .to_string(),
            ),
            ("cached", book.cached_chapters.to_string()),
            ("progress", format_book_progress(book.progress, book.finished)),
        ],
    );
    let read_label = if book.progress > 0.0 {
        i18n::text("continue_reading")
    } else {
        i18n::text("start_reading")
    };
    let shelf_label = if book.on_shelf {
        i18n::text("remove")
    } else {
        i18n::text("add_to_shelf")
    };
    let intro_title = i18n::text("introduction");
    let no_intro = i18n::text("no_introduction");
    let toc_title = i18n::text("toc_preview");
    let no_ch = i18n::text("no_chapters_yet");
    let cached_lbl = i18n::text("downloaded");
    let remote_lbl = i18n::text("not_downloaded");

    ui.zstack(LayoutStyle::fill(), |ui| {
        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                &detail_title,
                Some((IconId::Back, Action::BackToLibrary)),
                Some((IconId::Bookmark, Action::ToggleDetailShelf)),
            );

            ui.vstack(
                LayoutStyle::fill()
                    .with_padding(outer_pad)
                    .with_gap(outer_gap),
                |ui| {
                    // Cover + title/author/stats block.
                    ui.hstack(
                        LayoutStyle::fill_width()
                            .with_gap(t.gap_md)
                            .with_align(Align::Start),
                        |ui| {
                            if let Some(img) = cover {
                                ui.panel(
                                    LayoutStyle::fixed(cover_w, cover_h),
                                    BoxStyle::bordered(
                                        Some(t.palette.pale),
                                        t.palette.ink,
                                        t.rule_width,
                                    ),
                                    |ui| {
                                        ui.image(img, ImageFit::Cover, LayoutStyle::fill());
                                    },
                                );
                            } else {
                                ui.panel(
                                    LayoutStyle::fixed(cover_w, cover_h)
                                        .with_align(Align::Center)
                                        .with_justify(Justify::Center),
                                    BoxStyle::dashed(
                                        Some(t.palette.pale),
                                        t.palette.line,
                                        t.control_border,
                                    ),
                                    |ui| {
                                        ui.icon(
                                            IconId::Book,
                                            t.icon_size * 2,
                                            t.palette.muted,
                                            false,
                                        );
                                    },
                                );
                            }

                            ui.vstack(LayoutStyle::fill_width().with_gap(t.gap_sm), |ui| {
                                ui.text_with_layout(
                                    &book.title,
                                    TextStyle::new(t.title_size, t.palette.ink)
                                        .with_bold(true)
                                        .with_max_lines(if compact_landscape { 1 } else { 2 }),
                                    LayoutStyle::fill_width(),
                                );
                                if !book.author.is_empty() {
                                    ui.text(
                                        &book.author,
                                        TextStyle::new(t.body_size, t.palette.secondary),
                                    );
                                }
                                if !book.category.is_empty() && !compact_landscape {
                                    ui.text(
                                        &book.category,
                                        TextStyle::new(t.caption_size, t.palette.muted),
                                    );
                                }
                                ui.text_with_layout(
                                    &chapters_summary,
                                    TextStyle::new(t.meta_size, t.palette.muted)
                                        .with_max_lines(if compact_landscape { 1 } else { 2 }),
                                    LayoutStyle::fill_width(),
                                );
                                ui.progress_bar(
                                    book.progress,
                                    LayoutStyle::fill_width().with_height(Size::Fixed(8)),
                                    t.palette.ink,
                                    t.palette.pale,
                                    Some(t.palette.line),
                                );
                            });
                        },
                    );

                    // Action buttons row.
                    ui.hstack(LayoutStyle::fill_width().with_gap(t.gap_md), |ui| {
                        action_button(
                            ui,
                            &read_label,
                            Some(IconId::Book),
                            true,
                            true,
                            Some(Action::OpenReaderForBook {
                                book_id: book.id.clone(),
                                chapter_index: None,
                            }),
                        );
                        action_button(
                            ui,
                            &shelf_label,
                            Some(IconId::Bookmark),
                            false,
                            true,
                            Some(Action::ToggleDetailShelf),
                        );
                    });

                    // Introduction card.
                    let intro = if book.intro.trim().is_empty() {
                        no_intro.as_str()
                    } else {
                        book.intro.as_str()
                    };
                    ui.panel(
                        LayoutStyle::fill_width()
                            .with_padding(Edges::all(if compact_landscape {
                                t.gap_sm
                            } else {
                                t.gap_md
                            }))
                            .with_gap(if compact_landscape { 4 } else { t.gap_sm }),
                        BoxStyle::bordered(
                            Some(t.palette.pale),
                            t.palette.weak_line,
                            t.rule_width,
                        ),
                        |ui| {
                            ui.text(
                                &intro_title,
                                TextStyle::new(t.caption_size, t.palette.ink).with_bold(true),
                            );
                            ui.text_with_layout(
                                intro,
                                TextStyle::new(t.caption_size, t.palette.secondary)
                                    .with_max_lines(intro_lines),
                                LayoutStyle::fill_width(),
                            );
                        },
                    );

                    // Table of Contents preview.
                    ui.text(
                        &toc_title,
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    if app.detail_chapters.is_empty() {
                        ui.text(&no_ch, TextStyle::new(t.caption_size, t.palette.muted));
                    } else {
                        for ch in app.detail_chapters.iter().take(preview_count) {
                            let badge = if ch.cached {
                                cached_lbl.as_str()
                            } else {
                                remote_lbl.as_str()
                            };
                            let row = ui.panel(
                                LayoutStyle::fill_width()
                                    .with_height(Size::Fixed(t.touch))
                                    .with_padding(Edges::vh(0, t.gap_md)),
                                BoxStyle::bordered(
                                    Some(t.palette.paper),
                                    t.palette.weak_line,
                                    t.rule_width,
                                ),
                                |ui| {
                                    ui.hstack(
                                        LayoutStyle::fill()
                                            .with_align(Align::Center)
                                            .with_justify(Justify::SpaceBetween)
                                            .with_gap(t.gap_sm),
                                        |ui| {
                                            ui.text_with_layout(
                                                &ch.title,
                                                TextStyle::new(t.body_size, t.palette.ink)
                                                    .with_max_lines(1),
                                                LayoutStyle::fill_width(),
                                            );
                                            ui.text(
                                                badge,
                                                TextStyle::new(t.meta_size, t.palette.muted),
                                            );
                                        },
                                    );
                                },
                            );
                            ui.on_touch(
                                row,
                                Action::OpenReaderForBook {
                                    book_id: book.id.clone(),
                                    chapter_index: Some(ch.index),
                                },
                                PressStyle::InvertBinary,
                            );
                        }
                    }
                },
            );
        });

        render_toast_overlay(ui, app.toast.as_deref());
    });
}

/// 4. Auth / QR Login screen using real `LoginFlow`, 4-digit OTP keypad, and
/// `render_qr_image_gray8`.
pub fn render_auth_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let compact_landscape = !t.scribe && t.landscape;
    let qr_box_side = if t.scribe {
        if t.landscape { 260 } else { 340 }
    } else if t.landscape {
        180
    } else {
        250
    };
    let title = i18n::text("login_title");
    let scan_lbl = if app.auth_need_otp {
        i18n::text("login_code_hint")
    } else {
        i18n::text("login_scan")
    };
    let refresh_lbl = i18n::text("login_refresh");
    let demo_lbl = i18n::text("demo_library");
    let submit_lbl = i18n::text("login_submit");
    let logout_lbl = i18n::text("logout");

    ui.zstack(LayoutStyle::fill(), |ui| {
        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                &title,
                Some((IconId::Back, Action::BackToLibrary)),
                Some((IconId::Refresh, Action::RefreshQrCode)),
            );

            ui.vstack(
                LayoutStyle::fill()
                    .with_padding(if compact_landscape {
                        Edges::vh(t.gap_sm, t.margin)
                    } else {
                        Edges::all(t.margin)
                    })
                    .with_align(Align::Center)
                    .with_justify(Justify::Center)
                    .with_gap(if compact_landscape { t.gap_sm } else { t.gap_md }),
                |ui| {
                    ui.text(
                        &scan_lbl,
                        TextStyle::new(t.heading_size, t.palette.ink)
                            .with_bold(true)
                            .with_align(TextAlign::Center),
                    );

                    if app.auth_need_otp {
                        render_otp_entry_widget(ui, app);
                    } else {
                        ui.panel(
                            LayoutStyle::fixed(qr_box_side, qr_box_side)
                                .with_padding(Edges::all(t.gap_sm))
                                .with_align(Align::Center)
                                .with_justify(Justify::Center),
                            BoxStyle::bordered(
                                Some(kindle_eink_ui::Gray::WHITE),
                                t.palette.ink,
                                t.popup_border,
                            ),
                            |ui| {
                                if let Some(qr) = app.auth_qr_image.clone() {
                                    ui.image(qr, ImageFit::Contain, LayoutStyle::fill());
                                } else {
                                    ui.icon(IconId::Lock, 64, t.palette.muted, false);
                                }
                            },
                        );
                    }

                    ui.text_with_layout(
                        &app.auth_status,
                        TextStyle::new(t.body_size, t.palette.secondary)
                            .with_align(TextAlign::Center)
                            .with_max_lines(2),
                        LayoutStyle::fill_width(),
                    );

                    if !app.account_label.is_empty() {
                        ui.text(
                            &app.account_label,
                            TextStyle::new(t.caption_size, t.palette.muted)
                                .with_align(TextAlign::Center),
                        );
                    }

                    ui.hstack(
                        LayoutStyle::default()
                            .with_align(Align::Center)
                            .with_gap(t.gap_md),
                        |ui| {
                            if app.auth_need_otp {
                                action_button(
                                    ui,
                                    &submit_lbl,
                                    Some(IconId::Check),
                                    true,
                                    app.auth_otp_digits.len() == 4 && !app.auth_otp_submitting,
                                    Some(Action::AuthOtpSubmit),
                                );
                            }
                            action_button(
                                ui,
                                &refresh_lbl,
                                Some(IconId::Refresh),
                                false,
                                true,
                                Some(Action::RefreshQrCode),
                            );
                            if app.backend.is_authenticated() {
                                action_button(
                                    ui,
                                    &logout_lbl,
                                    Some(IconId::Close),
                                    false,
                                    true,
                                    Some(Action::SignOut),
                                );
                            } else {
                                action_button(
                                    ui,
                                    &demo_lbl,
                                    Some(IconId::Book),
                                    !app.auth_need_otp,
                                    true,
                                    Some(Action::EnableOfflineDemo),
                                );
                            }
                        },
                    );
                },
            );
        });

        render_toast_overlay(ui, app.toast.as_deref());
    });
}

fn render_otp_entry_widget(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let slot_side = if t.scribe { 68 } else { 56 };
    let key_w = if t.scribe { 96 } else { 78 };
    let key_h = t.touch;

    // 4-digit OTP slot display.
    ui.hstack(
        LayoutStyle::default()
            .with_align(Align::Center)
            .with_gap(t.gap_md),
        |ui| {
            let digits: Vec<char> = app.auth_otp_digits.chars().collect();
            for idx in 0..4 {
                let text = digits
                    .get(idx)
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "_".to_owned());
                ui.panel(
                    LayoutStyle::fixed(slot_side, slot_side)
                        .with_align(Align::Center)
                        .with_justify(Justify::Center),
                    BoxStyle::bordered(Some(t.palette.paper), t.palette.ink, t.popup_border),
                    |ui| {
                        ui.text(
                            &text,
                            TextStyle::new(t.title_size, t.palette.ink)
                                .with_bold(true)
                                .with_align(TextAlign::Center),
                        );
                    },
                );
            }
        },
    );

    // 3x4 E-ink numeric keypad with guaranteed minimum touch targets.
    let rows: [[(&str, Action); 3]; 4] = [
        [
            ("1", Action::AuthOtpDigit('1')),
            ("2", Action::AuthOtpDigit('2')),
            ("3", Action::AuthOtpDigit('3')),
        ],
        [
            ("4", Action::AuthOtpDigit('4')),
            ("5", Action::AuthOtpDigit('5')),
            ("6", Action::AuthOtpDigit('6')),
        ],
        [
            ("7", Action::AuthOtpDigit('7')),
            ("8", Action::AuthOtpDigit('8')),
            ("9", Action::AuthOtpDigit('9')),
        ],
        [
            ("C", Action::AuthOtpClear),
            ("0", Action::AuthOtpDigit('0')),
            ("<-", Action::AuthOtpBackspace),
        ],
    ];
    ui.vstack(
        LayoutStyle::default()
            .with_align(Align::Center)
            .with_gap(t.gap_sm),
        |ui| {
            for row in rows {
                ui.hstack(
                    LayoutStyle::default()
                        .with_align(Align::Center)
                        .with_gap(t.gap_sm),
                    |ui| {
                        for (label, act) in row {
                            let btn = ui.panel(
                                LayoutStyle::fixed(key_w, key_h)
                                    .with_align(Align::Center)
                                    .with_justify(Justify::Center),
                                BoxStyle::bordered(
                                    Some(t.palette.paper),
                                    t.palette.ink,
                                    t.control_border,
                                ),
                                |ui| {
                                    ui.text(
                                        label,
                                        TextStyle::new(t.heading_size, t.palette.ink)
                                            .with_bold(true)
                                            .with_align(TextAlign::Center),
                                    );
                                },
                            );
                            ui.on_touch(btn, act, PressStyle::InvertBinary);
                        }
                    },
                );
            }
        },
    );
}

/// 5. Auxiliary screen: Notes / Statistics / Settings & Local Import.
pub fn render_auxiliary_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let active_tab_idx = match app.aux_tab {
        AuxTab::Notes => 0,
        AuxTab::Statistics => 1,
        AuxTab::Settings => 2,
    };
    let active_nav = if app.aux_tab == AuxTab::Notes {
        NavTab::Notes
    } else {
        NavTab::Profile
    };

    let header_title = match app.aux_tab {
        AuxTab::Notes => i18n::text("my_notes"),
        AuxTab::Statistics => i18n::text("reading_statistics"),
        AuxTab::Settings => i18n::text("settings"),
    };
    let tab_notes = i18n::text("notes");
    let tab_stats = i18n::text("statistics");
    let tab_settings = i18n::text("settings");

    ui.zstack(LayoutStyle::fill(), |ui| {
        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                &header_title,
                Some((IconId::Back, Action::SelectNavTab(NavTab::Library))),
                Some((IconId::Lock, Action::OpenAuth)),
            );

            tab_strip(
                ui,
                &[
                    (tab_notes.as_str(), Action::SelectAuxTab(AuxTab::Notes)),
                    (tab_stats.as_str(), Action::SelectAuxTab(AuxTab::Statistics)),
                    (tab_settings.as_str(), Action::SelectAuxTab(AuxTab::Settings)),
                ],
                active_tab_idx,
            );

            match app.aux_tab {
                AuxTab::Notes => render_notes_tab(ui, app),
                AuxTab::Statistics => render_statistics_tab(ui, app),
                AuxTab::Settings => render_settings_tab(ui, app),
            }

            render_bottom_nav(ui, active_nav);
        });

        render_toast_overlay(ui, app.toast.as_deref());
    });
}

fn render_notes_tab(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let per_page = if t.scribe {
        if t.landscape { 5 } else { 8 }
    } else if t.landscape {
        3
    } else {
        6
    };
    let total_pages = app.all_notes.len().div_ceil(per_page).max(1);
    let page = app.notes_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(app.all_notes.len());

    ui.vstack(
        LayoutStyle::fill()
            .with_padding(Edges::vh(
                if t.landscape { t.gap_sm } else { t.gap_md },
                t.margin,
            ))
            .with_gap(t.gap_sm),
        |ui| {
            if app.all_notes.is_empty() {
                let empty_t = i18n::text("no_notes");
                let empty_h = i18n::text("notes_empty_hint");
                let cta = i18n::text("return_library");
                empty_state(
                    ui,
                    IconId::Bookmark,
                    &empty_t,
                    Some(&empty_h),
                    Some((cta.as_str(), Action::SelectNavTab(NavTab::Library))),
                );
            } else {
                for note in &app.all_notes[start..end] {
                    let row = ui.panel(
                        LayoutStyle::fill_width()
                            .with_padding(Edges::vh(t.gap_sm, t.gap_md))
                            .with_gap(4),
                        BoxStyle::bordered(
                            Some(t.palette.paper),
                            t.palette.weak_line,
                            t.rule_width,
                        ),
                        |ui| {
                            ui.hstack(
                                LayoutStyle::fill_width()
                                    .with_justify(Justify::SpaceBetween)
                                    .with_align(Align::Center),
                                |ui| {
                                    ui.text(
                                        &note.book_title,
                                        TextStyle::new(t.caption_size, t.palette.ink)
                                            .with_bold(true),
                                    );
                                    ui.text(
                                        &note.location,
                                        TextStyle::new(t.meta_size, t.palette.muted),
                                    );
                                },
                            );
                            ui.text_with_layout(
                                &note.excerpt,
                                TextStyle::new(t.caption_size, t.palette.secondary)
                                    .with_max_lines(2),
                                LayoutStyle::fill_width(),
                            );
                        },
                    );
                    ui.on_touch(
                        row,
                        Action::OpenReaderForBook {
                            book_id: note.book_id.clone(),
                            chapter_index: Some(note.chapter_index),
                        },
                        PressStyle::InvertBinary,
                    );
                }
            }
        },
    );

    page_bar(
        ui,
        page + 1,
        total_pages,
        (page > 0).then(|| Action::SetNotesPage(page - 1)),
        (page + 1 < total_pages).then(|| Action::SetNotesPage(page + 1)),
    );
}

fn render_statistics_tab(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let compact = !t.scribe || t.landscape;
    let kpi_cols = if t.scribe || t.landscape { 4 } else { 2 };
    let bar_count = if !t.scribe && t.landscape { 5 } else { 7 };
    let bar_row_h = if t.scribe {
        24
    } else if t.landscape {
        18
    } else {
        20
    };
    let bar_gap = if t.scribe && !t.landscape { t.gap_sm } else { 4 };
    let rank_count = if t.scribe {
        if t.landscape { 3 } else { 4 }
    } else if t.landscape {
        2
    } else {
        3
    };
    let panel_pad = if compact { t.gap_sm } else { t.gap_md };

    let report = &app.stats_report;
    let total_time = format_duration_minutes(report.seconds);
    let avg_time = format_duration_minutes(report.average_seconds);
    let days_str = i18n::format("days", &[("count", report.days.to_string())]);
    let notes_str = format!("{}", report.annotations);

    let lbl_time = i18n::text("reading_time");
    let lbl_days = i18n::text("reading_days");
    let lbl_avg = i18n::text("daily_average");
    let lbl_notes = i18n::text("annotations_count");
    let activity_title = i18n::format(
        "weekly_activity_title",
        &[("period", report.period_label.clone())],
    );
    let ranking_title = i18n::text("reading_ranking");
    let stats_empty = i18n::text("stats_empty");

    ui.vstack(
        LayoutStyle::fill()
            .with_padding(Edges::vh(
                if t.landscape { t.gap_sm } else { t.gap_md },
                t.margin,
            ))
            .with_gap(if compact { t.gap_sm } else { t.gap_md }),
        |ui| {
            // KPI summary strip.
            ui.grid(
                kpi_cols,
                LayoutStyle::fill_width().with_gap(t.gap_sm),
                |ui| {
                    stat_tile(ui, &lbl_time, &total_time);
                    stat_tile(ui, &lbl_days, &days_str);
                    stat_tile(ui, &lbl_avg, &avg_time);
                    stat_tile(ui, &lbl_notes, &notes_str);
                },
            );

            // Daily bars from `statistics::Report::bars`.
            ui.panel(
                LayoutStyle::fill_width()
                    .with_padding(Edges::all(panel_pad))
                    .with_gap(bar_gap),
                BoxStyle::bordered(Some(t.palette.paper), t.palette.line, t.rule_width),
                |ui| {
                    ui.text(
                        &activity_title,
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    let max_sec = report
                        .bars
                        .iter()
                        .map(|b| b.seconds)
                        .max()
                        .unwrap_or(1)
                        .max(1);
                    let bar_start = report.bars.len().saturating_sub(bar_count);
                    for bar in &report.bars[bar_start..] {
                        let ratio = (bar.seconds as f32) / (max_sec as f32);
                        let mins = format!("{}m", bar.seconds / 60);
                        ui.hstack(
                            LayoutStyle::fill_width()
                                .with_height(Size::Fixed(bar_row_h))
                                .with_align(Align::Center)
                                .with_gap(t.gap_sm),
                            |ui| {
                                ui.text_with_layout(
                                    &bar.label,
                                    TextStyle::new(t.meta_size, t.palette.secondary),
                                    LayoutStyle::fixed(
                                        if t.scribe { 84 } else { 64 },
                                        bar_row_h,
                                    ),
                                );
                                ui.progress_bar(
                                    ratio,
                                    LayoutStyle::fill_width().with_height(Size::Fixed(10)),
                                    t.palette.ink,
                                    t.palette.pale,
                                    Some(t.palette.weak_line),
                                );
                                ui.text_with_layout(
                                    &mins,
                                    TextStyle::new(t.meta_size, t.palette.muted)
                                        .with_align(TextAlign::Right),
                                    LayoutStyle::fixed(56, bar_row_h),
                                );
                            },
                        );
                    }
                },
            );

            // Top read books ranking.
            ui.panel(
                LayoutStyle::fill_width()
                    .with_padding(Edges::all(panel_pad))
                    .with_gap(bar_gap),
                BoxStyle::bordered(Some(t.palette.paper), t.palette.line, t.rule_width),
                |ui| {
                    ui.text(
                        &ranking_title,
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    if report.ranking.is_empty() {
                        ui.text(
                            &stats_empty,
                            TextStyle::new(t.caption_size, t.palette.muted),
                        );
                    } else {
                        for (idx, rank) in report.ranking.iter().take(rank_count).enumerate() {
                            let dur = format_duration_minutes(rank.seconds);
                            let line = format!("{}. {}", idx + 1, rank.title);
                            ui.hstack(
                                LayoutStyle::fill_width()
                                    .with_justify(Justify::SpaceBetween)
                                    .with_align(Align::Center),
                                |ui| {
                                    ui.text_with_layout(
                                        &line,
                                        TextStyle::new(t.body_size, t.palette.ink)
                                            .with_max_lines(1),
                                        LayoutStyle::fill_width(),
                                    );
                                    ui.text(
                                        &dur,
                                        TextStyle::new(t.caption_size, t.palette.secondary),
                                    );
                                },
                            );
                        }
                    }
                },
            );
        },
    );
}

fn stat_tile(ui: &mut Ui<'_, Action>, label: &str, value: &str) {
    let t = *ui.theme();
    let pad = if t.scribe && !t.landscape {
        t.gap_md
    } else {
        t.gap_sm
    };
    ui.panel(
        LayoutStyle::fill_width()
            .with_padding(Edges::all(pad))
            .with_gap(4),
        BoxStyle::bordered(Some(t.palette.pale), t.palette.line, t.rule_width),
        |ui| {
            ui.text(label, TextStyle::new(t.meta_size, t.palette.muted));
            ui.text(
                value,
                TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
            );
        },
    );
}

fn render_settings_tab(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let compact_landscape = !t.scribe && t.landscape;
    let stack_gap = if compact_landscape { 4 } else { t.gap_sm };
    let storage = &app.storage_summary;
    let device_info = format!(
        "{} ({}x{})  |  {}",
        t.profile.name(),
        t.logical_width,
        t.logical_height,
        app.font_source_label
    );
    let storage_info = i18n::format(
        "storage_summary_line",
        &[
            ("books", storage.books.to_string()),
            ("chapters", storage.cached_chapters.to_string()),
            ("kib", (storage.body_bytes / 1024).to_string()),
            ("notes", storage.annotations.to_string()),
        ],
    );
    let font_store_line = i18n::format(
        "shared_font_store",
        &[("path", app.shared_store_root.display().to_string())],
    );

    let dark_lbl = i18n::text("night_mode");
    let dark_hint = i18n::text("dark_mode_hint");
    let sleep_lbl = i18n::text("sleep_cover");
    let sleep_hint = i18n::text("sleep_cover_hint");
    let flash_lbl = i18n::text("flash_on_navigation");
    let flash_hint = i18n::text("flash_on_navigation_hint");
    let awake_lbl = i18n::text("keep_awake");
    let awake_hint = i18n::text("keep_awake_hint");
    let import_title = i18n::text("import_book");
    let import_count = i18n::format(
        "importable_files_count",
        &[("count", app.import_candidates.len().to_string())],
    );
    let import_all_lbl = i18n::text("import_all");
    let login_btn_lbl = if app.backend.is_authenticated() {
        i18n::text("logout")
    } else {
        i18n::text("login_title")
    };
    let login_btn_action = if app.backend.is_authenticated() {
        Action::SignOut
    } else {
        Action::OpenAuth
    };
    let sleep_btn_lbl = i18n::text("sleep_cover_preview");
    let exit_btn_lbl = i18n::text("exit_app");

    ui.vstack(
        LayoutStyle::fill()
            .with_padding(Edges::vh(stack_gap, 0))
            .with_gap(stack_gap),
        |ui| {
            // Device & storage info card.
            ui.panel(
                LayoutStyle::fill_width()
                    .with_padding(Edges::vh(stack_gap, t.margin))
                    .with_gap(4),
                BoxStyle::bordered(Some(t.palette.pale), t.palette.weak_line, t.rule_width),
                |ui| {
                    ui.text(
                        &device_info,
                        TextStyle::new(t.caption_size, t.palette.ink)
                            .with_bold(true)
                            .with_max_lines(1),
                    );
                    ui.text(
                        &storage_info,
                        TextStyle::new(t.meta_size, t.palette.muted).with_max_lines(1),
                    );
                    if !compact_landscape {
                        ui.text(
                            &font_store_line,
                            TextStyle::new(t.meta_size, t.palette.muted).with_max_lines(1),
                        );
                    }
                },
            );

            toggle_row(
                ui,
                &dark_lbl,
                (!compact_landscape).then_some(dark_hint.as_str()),
                app.preferences.dark_mode,
                Action::ToggleDarkMode,
            );
            toggle_row(
                ui,
                &sleep_lbl,
                (!compact_landscape).then_some(sleep_hint.as_str()),
                app.preferences.sleep_cover,
                Action::TogglePreference("sleep_cover"),
            );
            toggle_row(
                ui,
                &flash_lbl,
                (!compact_landscape).then_some(flash_hint.as_str()),
                app.preferences.flash_on_navigation,
                Action::TogglePreference("flash_on_navigation"),
            );
            toggle_row(
                ui,
                &awake_lbl,
                (!compact_landscape).then_some(awake_hint.as_str()),
                app.preferences.keep_awake,
                Action::TogglePreference("keep_awake"),
            );

            // Local EPUB / TXT import controls.
            ui.panel(
                LayoutStyle::fill_width()
                    .with_padding(Edges::vh(stack_gap, t.margin))
                    .with_gap(stack_gap),
                BoxStyle::bordered(Some(t.palette.paper), t.palette.weak_line, t.rule_width),
                |ui| {
                    ui.hstack(
                        LayoutStyle::fill_width()
                            .with_align(Align::Center)
                            .with_justify(Justify::SpaceBetween)
                            .with_gap(t.gap_sm),
                        |ui| {
                            ui.vstack(LayoutStyle::fill_width().with_gap(2), |ui| {
                                ui.text(
                                    &import_title,
                                    TextStyle::new(t.body_size, t.palette.ink).with_bold(true),
                                );
                                ui.text(
                                    &import_count,
                                    TextStyle::new(t.meta_size, t.palette.muted),
                                );
                            });
                            action_button(
                                ui,
                                &import_all_lbl,
                                Some(IconId::Download),
                                false,
                                !app.import_candidates.is_empty(),
                                Some(Action::ImportLocalFiles),
                            );
                        },
                    );
                    ui.hstack(
                        LayoutStyle::fill_width()
                            .with_align(Align::Center)
                            .with_gap(t.gap_md),
                        |ui| {
                            action_button(
                                ui,
                                &login_btn_lbl,
                                Some(IconId::Lock),
                                false,
                                true,
                                Some(login_btn_action),
                            );
                            action_button(
                                ui,
                                &sleep_btn_lbl,
                                Some(IconId::Power),
                                false,
                                true,
                                Some(Action::EnterSleepCover),
                            );
                            action_button(
                                ui,
                                &exit_btn_lbl,
                                Some(IconId::Close),
                                false,
                                true,
                                Some(Action::Quit),
                            );
                        },
                    );
                },
            );
        },
    );
}

/// 6. Full-screen Sleep Cover presented on `SleepReq` or explicit preview.
pub fn render_sleep_cover_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let (title, subtitle, cover): (String, String, Option<GrayImageRef>) =
        if !app.reader.book_id.is_empty() {
            let pct = (app.reader.progress_ratio() * 100.0).round() as u32;
            let pct_label = i18n::format("reading_progress_pct", &[("pct", pct.to_string())]);
            let sub = if app.reader.book_author.is_empty() {
                pct_label
            } else {
                format!("{}  |  {pct_label}", app.reader.book_author)
            };
            (
                app.reader.book_title.clone(),
                sub,
                app.covers.get_loaded(&app.reader.book_id),
            )
        } else if let Some(first) = app.library_books.first() {
            let sub = format!(
                "{}  |  {}",
                first.author,
                format_book_progress(first.progress, first.finished)
            );
            (
                first.title.clone(),
                sub,
                app.covers.get_loaded(&first.id),
            )
        } else {
            (
                i18n::text("app_name"),
                i18n::text("login_subtitle"),
                None,
            )
        };

    sleep_screen(ui, &title, Some(&subtitle), cover);
}

fn render_toast_overlay(ui: &mut Ui<'_, Action>, msg: Option<&str>) {
    let Some(message) = msg else {
        return;
    };
    let t = *ui.theme();
    ui.vstack(
        LayoutStyle::fill()
            .with_align(Align::Center)
            .with_justify(Justify::End)
            .with_padding(Edges::new(0, 0, t.bottom_nav_height + 24, 0)),
        |ui| {
            toast(ui, message);
        },
    );
}

fn clamp_chip_label(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let kept: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{kept}…")
    } else {
        kept
    }
}

fn recent_query_chip(ui: &mut Ui<'_, Action>, label: &str, on_tap: Action) {
    let t = *ui.theme();
    let chip = ui.panel(
        LayoutStyle::default()
            .with_width(Size::Min(t.touch))
            .with_height(Size::Fixed(t.touch))
            .with_padding(Edges::vh(0, t.gap_sm))
            .with_align(Align::Center)
            .with_justify(Justify::Center),
        BoxStyle::bordered(Some(t.palette.paper), t.palette.line, t.control_border)
            .with_radius(t.control_radius),
        |ui| {
            ui.text(
                label,
                TextStyle::new(t.caption_size, t.palette.ink)
                    .with_align(TextAlign::Center)
                    .with_max_lines(1),
            );
        },
    );
    ui.on_touch(chip, on_tap, PressStyle::InvertBinary);
}

fn format_book_progress(progress: f32, finished: bool) -> String {
    if finished || progress >= 0.995 {
        i18n::text("read_finished")
    } else if progress <= 0.001 {
        i18n::text("read_not_started")
    } else {
        format!("{}%", (progress * 100.0).round() as u32)
    }
}

fn format_duration_minutes(seconds: u64) -> String {
    let total_min = seconds / 60;
    let hours = total_min / 60;
    let mins = total_min % 60;
    if hours > 0 {
        i18n::format(
            "hours_minutes",
            &[("hours", hours.to_string()), ("minutes", mins.to_string())],
        )
    } else {
        i18n::format("minutes", &[("count", mins.to_string())])
    }
}
