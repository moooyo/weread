//! Monochrome E-ink screen renderers for Library, Bookstore/Search, Book Detail,
//! Auth/QR Login, Auxiliary (Notes / Statistics / Settings & Local Import), and
//! Sleep Cover.

use kindle_eink_ui::{
    Align, BoxStyle, Edges, GrayImageRef, IconId, ImageFit, Justify, LayoutStyle, PopoverItem,
    PressStyle, Size, TextAlign, TextStyle, Ui, action_button, bottom_nav, cover_card, empty_state,
    filter_chip, page_bar, page_header, popover_menu, sleep_screen, tab_strip, text_input, toast,
    toggle_row, touch_keyboard,
};

use super::{Action, AuxTab, LibraryFilter, LibrarySort, NavTab, WereadEinkApp};

/// Render the shared 4-tab bottom navigation bar.
fn render_bottom_nav(ui: &mut Ui<'_, Action>, active: NavTab) {
    let idx = match active {
        NavTab::Library => 0,
        NavTab::Bookstore => 1,
        NavTab::Notes => 2,
        NavTab::Profile => 3,
    };
    bottom_nav(
        ui,
        &[
            (IconId::Book, "Library", Action::SelectNavTab(NavTab::Library)),
            (
                IconId::Search,
                "Bookstore",
                Action::SelectNavTab(NavTab::Bookstore),
            ),
            (
                IconId::Bookmark,
                "Notes",
                Action::SelectNavTab(NavTab::Notes),
            ),
            (
                IconId::Settings,
                "Profile",
                Action::SelectNavTab(NavTab::Profile),
            ),
        ],
        idx,
    );
}

/// 1. Library / Bookshelf screen (KSC 4-col / KPW6 3-col cover grid).
pub fn render_library_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let cols: u16 = if t.scribe { 4 } else { 3 };
    let rows_per_page: usize = 2;
    let per_page = (cols as usize) * rows_per_page;

    let filtered = app.filtered_library_books();
    let total_pages = filtered.len().div_ceil(per_page).max(1);
    let page = app.library_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(filtered.len());

    ui.zstack(LayoutStyle::fill(), |ui| {
        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                if app.demo_mode {
                    "WeRead (Demo)"
                } else {
                    "WeRead Library"
                },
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
                        "All",
                        app.library_filter == LibraryFilter::All,
                        Action::SetLibraryFilter(LibraryFilter::All),
                    );
                    filter_chip(
                        ui,
                        "Reading",
                        app.library_filter == LibraryFilter::Reading,
                        Action::SetLibraryFilter(LibraryFilter::Reading),
                    );
                    filter_chip(
                        ui,
                        "Unread",
                        app.library_filter == LibraryFilter::Unread,
                        Action::SetLibraryFilter(LibraryFilter::Unread),
                    );
                    filter_chip(
                        ui,
                        "Local",
                        app.library_filter == LibraryFilter::Local,
                        Action::SetLibraryFilter(LibraryFilter::Local),
                    );
                },
            );

            // Responsive 4-col (KSC) / 3-col (KPW6) cover grid.
            ui.vstack(
                LayoutStyle::fill()
                    .with_padding(Edges::vh(t.gap_sm, t.margin)),
                |ui| {
                    if filtered.is_empty() {
                        empty_state(
                            ui,
                            IconId::Book,
                            "Bookshelf is Empty",
                            Some("Switch filter, import local EPUB/TXT files, or explore Bookstore."),
                            Some(("Browse Bookstore", Action::SelectNavTab(NavTab::Bookstore))),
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

        // Optional sort popover anchored top-left below header.
        if app.show_sort_popover {
            ui.vstack(
                LayoutStyle::fill()
                    .with_padding(Edges::new(t.header_height + 6, t.margin, 0, t.margin))
                    .with_align(Align::Start),
                |ui| {
                    popover_menu(
                        ui,
                        Some("Sort Bookshelf"),
                        &[
                            PopoverItem::new("Recent", Action::SetLibrarySort(LibrarySort::Recent))
                                .with_checked(app.library_sort == LibrarySort::Recent),
                            PopoverItem::new("Title", Action::SetLibrarySort(LibrarySort::Title))
                                .with_checked(app.library_sort == LibrarySort::Title),
                            PopoverItem::new(
                                "Progress",
                                Action::SetLibrarySort(LibrarySort::Progress),
                            )
                            .with_checked(app.library_sort == LibrarySort::Progress),
                            PopoverItem::new("Sign In / Account", Action::OpenAuth)
                                .with_icon(IconId::Lock),
                            PopoverItem::new("Sleep Cover Preview", Action::EnterSleepCover)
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
        if t.scribe { 5 } else { 3 }
    } else if t.scribe {
        10
    } else {
        7
    };
    let total_pages = results.len().div_ceil(per_page).max(1);
    let page = app.search_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(results.len());

    ui.zstack(LayoutStyle::fill(), |ui| {
        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                "Bookstore & Search",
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

                    // Recent query chips when input is empty and keyboard is hidden.
                    if app.search_input.is_empty() && !app.recent_queries.is_empty() {
                        ui.hstack(
                            LayoutStyle::fill_width()
                                .with_gap(t.gap_sm)
                                .with_align(Align::Center),
                            |ui| {
                                ui.text(
                                    "Recent:",
                                    TextStyle::new(t.meta_size, t.palette.muted),
                                );
                                for q in app.recent_queries.iter().take(if t.scribe { 4 } else { 3 })
                                {
                                    filter_chip(
                                        ui,
                                        q,
                                        false,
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
                    let section_heading = if app.search_input.is_empty() {
                        "Recommended & Local Catalog"
                    } else {
                        "Search Results"
                    };
                    ui.text(
                        section_heading,
                        TextStyle::new(t.caption_size, t.palette.secondary).with_bold(true),
                    );

                    if results.is_empty() {
                        empty_state(
                            ui,
                            IconId::Search,
                            "No Matching Books",
                            Some("Try another title, author, or Pinyin keyword."),
                            Some(("Clear Search", Action::ClearSearchInput)),
                        );
                    } else {
                        for book in &results[start..end] {
                            let meta = if book.on_shelf {
                                format!(
                                    "On Shelf  {}",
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
    let Some(book) = &app.detail_book else {
        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                "Book Detail",
                Some((IconId::Back, Action::BackToLibrary)),
                None,
            );
            empty_state(
                ui,
                IconId::Book,
                "No Book Selected",
                Some("Choose a book from your library to inspect details."),
                Some(("Return to Library", Action::BackToLibrary)),
            );
        });
        return;
    };

    let cover = app.covers.get_loaded(&book.id);
    let cover_w = if t.scribe { 180 } else { 132 };
    let cover_h = if t.scribe { 248 } else { 184 };
    let chapters_summary = format!(
        "{} chapters ({} cached)  |  {}",
        book.total_chapters.max(app.detail_chapters.len() as u32),
        book.cached_chapters,
        format_book_progress(book.progress, book.finished)
    );
    let read_label = if book.progress > 0.0 {
        "Continue Reading"
    } else {
        "Start Reading"
    };
    let shelf_label = if book.on_shelf {
        "Remove from Shelf"
    } else {
        "Add to Shelf"
    };

    ui.zstack(LayoutStyle::fill(), |ui| {
        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                "Book Detail",
                Some((IconId::Back, Action::BackToLibrary)),
                Some((IconId::Bookmark, Action::ToggleDetailShelf)),
            );

            ui.vstack(
                LayoutStyle::fill()
                    .with_padding(Edges::all(t.margin))
                    .with_gap(t.gap_md),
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
                                        .with_max_lines(2),
                                    LayoutStyle::fill_width(),
                                );
                                if !book.author.is_empty() {
                                    ui.text(
                                        &book.author,
                                        TextStyle::new(t.body_size, t.palette.secondary),
                                    );
                                }
                                if !book.category.is_empty() {
                                    ui.text(
                                        &book.category,
                                        TextStyle::new(t.caption_size, t.palette.muted),
                                    );
                                }
                                ui.text_with_layout(
                                    &chapters_summary,
                                    TextStyle::new(t.meta_size, t.palette.muted).with_max_lines(2),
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
                    ui.hstack(
                        LayoutStyle::fill_width().with_gap(t.gap_md),
                        |ui| {
                            action_button(
                                ui,
                                read_label,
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
                                shelf_label,
                                Some(IconId::Bookmark),
                                false,
                                true,
                                Some(Action::ToggleDetailShelf),
                            );
                        },
                    );

                    // Introduction card.
                    let intro = if book.intro.trim().is_empty() {
                        "No book introduction available offline."
                    } else {
                        book.intro.as_str()
                    };
                    ui.panel(
                        LayoutStyle::fill_width()
                            .with_padding(Edges::all(t.gap_md))
                            .with_gap(t.gap_sm),
                        BoxStyle::bordered(
                            Some(t.palette.pale),
                            t.palette.weak_line,
                            t.rule_width,
                        ),
                        |ui| {
                            ui.text(
                                "Introduction",
                                TextStyle::new(t.caption_size, t.palette.ink).with_bold(true),
                            );
                            ui.text_with_layout(
                                intro,
                                TextStyle::new(t.caption_size, t.palette.secondary)
                                    .with_max_lines(if t.scribe { 6 } else { 4 }),
                                LayoutStyle::fill_width(),
                            );
                        },
                    );

                    // Table of Contents preview.
                    ui.text(
                        "Table of Contents Preview",
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    if app.detail_chapters.is_empty() {
                        ui.text(
                            "No chapters cached yet. Tap Start Reading to inspect available text.",
                            TextStyle::new(t.caption_size, t.palette.muted),
                        );
                    } else {
                        let preview_count = if t.scribe { 6 } else { 4 };
                        for ch in app.detail_chapters.iter().take(preview_count) {
                            let badge = if ch.cached { "Cached" } else { "Remote" };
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

/// 4. Auth / QR Login screen using `qrcode` + `kindle_imaging::render_qr_matrix_gray8`.
pub fn render_auth_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let qr_box_side = if t.scribe { 340 } else { 250 };

    ui.zstack(LayoutStyle::fill(), |ui| {
        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                "WeRead Account & QR Sign In",
                Some((IconId::Back, Action::BackToLibrary)),
                Some((IconId::Refresh, Action::RefreshQrCode)),
            );

            ui.vstack(
                LayoutStyle::fill()
                    .with_padding(Edges::all(t.margin))
                    .with_align(Align::Center)
                    .with_justify(Justify::Center)
                    .with_gap(t.gap_md),
                |ui| {
                    ui.text(
                        "Scan QR Code with WeChat / WeRead",
                        TextStyle::new(t.heading_size, t.palette.ink)
                            .with_bold(true)
                            .with_align(TextAlign::Center),
                    );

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
                            action_button(
                                ui,
                                "Refresh QR",
                                Some(IconId::Refresh),
                                false,
                                true,
                                Some(Action::RefreshQrCode),
                            );
                            action_button(
                                ui,
                                "Offline Demo Mode",
                                Some(IconId::Book),
                                true,
                                true,
                                Some(Action::EnableOfflineDemo),
                            );
                        },
                    );
                },
            );
        });

        render_toast_overlay(ui, app.toast.as_deref());
    });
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

    ui.zstack(LayoutStyle::fill(), |ui| {
        ui.panel(LayoutStyle::fill(), BoxStyle::solid(t.palette.paper), |ui| {
            page_header(
                ui,
                match app.aux_tab {
                    AuxTab::Notes => "Notes & Highlights",
                    AuxTab::Statistics => "Reading Statistics",
                    AuxTab::Settings => "Settings & Local Import",
                },
                Some((IconId::Back, Action::SelectNavTab(NavTab::Library))),
                Some((IconId::Lock, Action::OpenAuth)),
            );

            tab_strip(
                ui,
                &[
                    ("Notes", Action::SelectAuxTab(AuxTab::Notes)),
                    ("Statistics", Action::SelectAuxTab(AuxTab::Statistics)),
                    ("Settings", Action::SelectAuxTab(AuxTab::Settings)),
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
    let per_page = if t.scribe { 8 } else { 6 };
    let total_pages = app.all_notes.len().div_ceil(per_page).max(1);
    let page = app.notes_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(app.all_notes.len());

    ui.vstack(
        LayoutStyle::fill()
            .with_padding(Edges::vh(t.gap_md, t.margin))
            .with_gap(t.gap_sm),
        |ui| {
            if app.all_notes.is_empty() {
                empty_state(
                    ui,
                    IconId::Bookmark,
                    "No Highlights or Bookmarks",
                    Some("Add a bookmark while reading to see it collected here."),
                    Some(("Open Library", Action::SelectNavTab(NavTab::Library))),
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
    let report = &app.stats_report;
    let total_time = format_duration_minutes(report.seconds);
    let avg_time = format_duration_minutes(report.average_seconds);
    let days_str = format!("{} days", report.days);
    let notes_str = format!("{}", report.annotations);

    ui.vstack(
        LayoutStyle::fill()
            .with_padding(Edges::all(t.margin))
            .with_gap(t.gap_md),
        |ui| {
            // KPI summary strip.
            ui.grid(
                if t.scribe { 4 } else { 2 },
                LayoutStyle::fill_width().with_gap(t.gap_sm),
                |ui| {
                    stat_tile(ui, "Weekly Reading", &total_time);
                    stat_tile(ui, "Active Days", &days_str);
                    stat_tile(ui, "Daily Average", &avg_time);
                    stat_tile(ui, "Notes", &notes_str);
                },
            );

            // Daily bars from `statistics::Report::bars`.
            ui.panel(
                LayoutStyle::fill_width()
                    .with_padding(Edges::all(t.gap_md))
                    .with_gap(t.gap_sm),
                BoxStyle::bordered(Some(t.palette.paper), t.palette.line, t.rule_width),
                |ui| {
                    ui.text(
                        &format!("Reading Activity ({})", report.period_label),
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    let max_sec = report
                        .bars
                        .iter()
                        .map(|b| b.seconds)
                        .max()
                        .unwrap_or(1)
                        .max(1);
                    for bar in report.bars.iter().take(7) {
                        let ratio = (bar.seconds as f32) / (max_sec as f32);
                        let mins = format!("{}m", bar.seconds / 60);
                        ui.hstack(
                            LayoutStyle::fill_width()
                                .with_height(Size::Fixed(24))
                                .with_align(Align::Center)
                                .with_gap(t.gap_sm),
                            |ui| {
                                ui.text_with_layout(
                                    &bar.label,
                                    TextStyle::new(t.meta_size, t.palette.secondary),
                                    LayoutStyle::fixed(if t.scribe { 84 } else { 64 }, 22),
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
                                    LayoutStyle::fixed(56, 22),
                                );
                            },
                        );
                    }
                },
            );

            // Top read books ranking.
            ui.panel(
                LayoutStyle::fill_width()
                    .with_padding(Edges::all(t.gap_md))
                    .with_gap(t.gap_sm),
                BoxStyle::bordered(Some(t.palette.paper), t.palette.line, t.rule_width),
                |ui| {
                    ui.text(
                        "Most Read Books",
                        TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
                    );
                    if report.ranking.is_empty() {
                        ui.text(
                            "No local reading sessions recorded in this period.",
                            TextStyle::new(t.caption_size, t.palette.muted),
                        );
                    } else {
                        for (idx, rank) in report.ranking.iter().take(4).enumerate() {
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
    ui.panel(
        LayoutStyle::fill_width()
            .with_padding(Edges::all(t.gap_md))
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
    let storage = &app.storage_summary;
    let device_info = format!(
        "{} ({}x{} logical)  |  Font: {}",
        t.profile.name(),
        t.logical_width,
        t.logical_height,
        app.font_source_label
    );
    let storage_info = format!(
        "{} books, {} cached chapters, {} KiB text, {} annotations",
        storage.books,
        storage.cached_chapters,
        storage.body_bytes / 1024,
        storage.annotations
    );

    ui.vstack(
        LayoutStyle::fill()
            .with_padding(Edges::vh(t.gap_sm, 0))
            .with_gap(t.gap_sm),
        |ui| {
            // Device & storage info card.
            ui.panel(
                LayoutStyle::fill_width()
                    .with_padding(Edges::vh(t.gap_sm, t.margin))
                    .with_gap(4),
                BoxStyle::bordered(Some(t.palette.pale), t.palette.weak_line, t.rule_width),
                |ui| {
                    ui.text(
                        &device_info,
                        TextStyle::new(t.caption_size, t.palette.ink).with_bold(true),
                    );
                    ui.text(&storage_info, TextStyle::new(t.meta_size, t.palette.muted));
                    ui.text(
                        &format!("Shared Font Store: {}", app.shared_store_root.display()),
                        TextStyle::new(t.meta_size, t.palette.muted),
                    );
                },
            );

            toggle_row(
                ui,
                "Dark Mode",
                Some("High-contrast night reading palette"),
                app.preferences.dark_mode,
                Action::ToggleDarkMode,
            );
            toggle_row(
                ui,
                "Sleep Cover",
                Some("Display active book cover when entering Kindle sleep"),
                app.preferences.sleep_cover,
                Action::TogglePreference("sleep_cover"),
            );
            toggle_row(
                ui,
                "Flash on Navigation",
                Some("Clean GC16 flash when switching screens"),
                app.preferences.flash_on_navigation,
                Action::TogglePreference("flash_on_navigation"),
            );
            toggle_row(
                ui,
                "Keep Awake While Reading",
                Some("Delay idle screensaver during active reading"),
                app.preferences.keep_awake,
                Action::TogglePreference("keep_awake"),
            );

            // Local EPUB / TXT import controls.
            ui.panel(
                LayoutStyle::fill_width()
                    .with_padding(Edges::vh(t.gap_sm, t.margin))
                    .with_gap(t.gap_sm),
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
                                    "Local EPUB / TXT Import",
                                    TextStyle::new(t.body_size, t.palette.ink).with_bold(true),
                                );
                                ui.text(
                                    &format!(
                                        "{} importable file(s) in imports/",
                                        app.import_candidates.len()
                                    ),
                                    TextStyle::new(t.meta_size, t.palette.muted),
                                );
                            });
                            action_button(
                                ui,
                                "Import All",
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
                                "Sign In / QR",
                                Some(IconId::Lock),
                                false,
                                true,
                                Some(Action::OpenAuth),
                            );
                            action_button(
                                ui,
                                "Sleep Cover",
                                Some(IconId::Power),
                                false,
                                true,
                                Some(Action::EnterSleepCover),
                            );
                            action_button(
                                ui,
                                "Exit App",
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
            let sub = if app.reader.book_author.is_empty() {
                format!("Reading progress {pct}%")
            } else {
                format!("{}  |  Reading progress {pct}%", app.reader.book_author)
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
                "WeRead".to_owned(),
                "Kindle E-Ink Reader".to_owned(),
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

fn format_book_progress(progress: f32, finished: bool) -> String {
    if finished || progress >= 0.995 {
        "Finished".to_owned()
    } else if progress <= 0.001 {
        "Unread".to_owned()
    } else {
        format!("{}%", (progress * 100.0).round() as u32)
    }
}

fn format_duration_minutes(seconds: u64) -> String {
    let total_min = seconds / 60;
    let hours = total_min / 60;
    let mins = total_min % 60;
    if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}
