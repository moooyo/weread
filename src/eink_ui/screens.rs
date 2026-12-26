//! Monochrome E-ink screen renderers aligned with the Kindle Suite Design System
//! (`kindle-app-shell` frame pages + List Kit) and localized strictly via `crate::i18n`.

use kindle_app_shell::{
    AppKind, ConfirmDialogModel, DetailBookmarkItem, DetailCatalogContent, QrActionButton,
    QrActionCardModel, SearchBodyState, SearchPageModel, SearchResultItem, SettingRow,
    SettingsGroup, SettingsPageModel, SharedSettingsState, ShelfCardItem, ShelfMoreMenuModel,
    ShelfPageModel, ShellHeader, ShellNavTab, SleepCoverModel, SnippetJumpItem, ValueKind,
    WorkDetailModel, build_shared_settings_groups, detail_chapters_per_page, render_confirm_dialog,
    render_cover_grid, render_qr_action_card, render_search_page, render_settings_page,
    render_shelf_page, render_shell_frame, render_sleep_cover, render_snippet_list,
    render_tap_zone_dialog, render_work_detail_page, search_results_per_page, shelf_grid_dims,
    shelf_items_per_page,
};
use kindle_eink_ui::{
    Align, BoxStyle, ChapterRowModel, ChapterTrailing, Edges, GrayImageRef, HeaderAction,
    HeaderPager, IconId, JumpPageEntry, Justify, LayoutStyle, PopoverItem, PressStyle, Size,
    TextAlign, TextStyle, ThemeMetrics, Ui, empty_state, tab_strip_styled, touch_keyboard,
};
use kindle_hw::gestures::TapZonePreset;

use crate::i18n;

use super::{Action, AuxTab, DetailFilter, LibraryFilter, NavTab, WereadEinkApp};

/// Responsive `(columns, rows_per_page)` for the Library cover grid (KS1 5x3 / KPW6 3x2).
pub const fn library_grid_dims(t: &ThemeMetrics) -> (u16, usize) {
    shelf_grid_dims(t)
}

/// Number of books shown per Library page (`15` KS1 / `6` KPW6).
pub const fn library_page_size(t: &ThemeMetrics) -> usize {
    shelf_items_per_page(t)
}

fn build_nav_tabs<'a>() -> [ShellNavTab<'a, Action>; 4] {
    let s = i18n::shell_strings();
    [
        ShellNavTab {
            icon: IconId::Book,
            label: s.nav.shelf.as_str(),
            action: Action::SelectNavTab(NavTab::Library),
        },
        ShellNavTab {
            icon: IconId::Search,
            label: i18n::text_ref("weread_nav_store"),
            action: Action::SelectNavTab(NavTab::Bookstore),
        },
        ShellNavTab {
            icon: IconId::Bookmark,
            label: i18n::text_ref("weread_nav_notes"),
            action: Action::SelectNavTab(NavTab::Notes),
        },
        ShellNavTab {
            icon: IconId::Settings,
            label: s.nav.settings.as_str(),
            action: Action::SelectNavTab(NavTab::Settings),
        },
    ]
}

fn build_jump_entries<F>(
    total_pages: usize,
    current_page: usize,
    make_action: F,
) -> (Vec<String>, Vec<usize>)
where
    F: Fn(usize) -> Action,
{
    let _ = make_action;
    let labels: Vec<String> = (0..total_pages)
        .map(|i| format!("{}", i + 1))
        .collect();
    let indices: Vec<usize> = (0..total_pages).collect();
    let _ = current_page;
    (labels, indices)
}

/// 1. Library / Bookshelf screen (`KS1-P1-Shelf` 5x3 / `KPW6-P1-Shelf` 3x2).
/// Tap cover -> open reader directly; long-press cover -> open book detail (D3=A).
pub fn render_library_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let strings = i18n::shell_strings();
    let nav_tabs = build_nav_tabs();
    let per_page = library_page_size(&t);

    let filtered = app.filtered_library_books();
    let total_pages = filtered.len().div_ceil(per_page).max(1);
    let page = app.library_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(filtered.len());
    let visible = &filtered[start..end];

    let filters = [
        (
            i18n::text_ref("filter_all"),
            Action::SetLibraryFilter(LibraryFilter::All),
        ),
        (
            i18n::text_ref("filter_reading"),
            Action::SetLibraryFilter(LibraryFilter::Reading),
        ),
        (
            i18n::text_ref("filter_unread"),
            Action::SetLibraryFilter(LibraryFilter::Unread),
        ),
        (
            i18n::text_ref("weread_filter_finished"),
            Action::SetLibraryFilter(LibraryFilter::Finished),
        ),
        (
            i18n::text_ref("filter_local"),
            Action::SetLibraryFilter(LibraryFilter::Local),
        ),
    ];
    let active_filter = match app.library_filter {
        LibraryFilter::All => 0,
        LibraryFilter::Reading => 1,
        LibraryFilter::Unread => 2,
        LibraryFilter::Finished => 3,
        LibraryFilter::Local => 4,
    };

    let finished_lbl = i18n::text_ref("read_finished");
    let local_lbl = i18n::text_ref("filter_local");
    let subs_with_prog: Vec<String> = visible
        .iter()
        .map(|b| {
            let p = format_book_progress(b.progress, b.finished);
            if b.author.is_empty() {
                p
            } else {
                format!("{} · {p}", b.author)
            }
        })
        .collect();

    let cards: Vec<ShelfCardItem<'_, Action>> = visible
        .iter()
        .enumerate()
        .map(|(i, book)| {
            let badge = if book.finished || book.progress >= 0.995 {
                Some(finished_lbl)
            } else if book.source == "local" {
                Some(local_lbl)
            } else {
                None
            };
            let (on_tap, on_long_press) = if app.preferences.tap_cover_open_reader {
                (
                    Action::OpenReaderForBook {
                        book_id: book.id.clone(),
                        chapter_index: None,
                    },
                    Some(Action::OpenBookDetail(book.id.clone())),
                )
            } else {
                (
                    Action::OpenBookDetail(book.id.clone()),
                    Some(Action::OpenReaderForBook {
                        book_id: book.id.clone(),
                        chapter_index: None,
                    }),
                )
            };
            ShelfCardItem {
                title: &book.title,
                subtitle_with_progress: Some(subs_with_prog[i].as_str()),
                subtitle_plain: (!book.author.is_empty()).then_some(book.author.as_str()),
                badge,
                cover: app.covers.get_loaded(&book.id),
                on_tap,
                on_long_press,
            }
        })
        .collect();

    let manage_actions = if app.show_sort_popover {
        vec![
            PopoverItem::new(i18n::text_ref("weread_shelf_import"), Action::ImportLocalFiles),
            PopoverItem::new(i18n::text_ref("weread_shelf_refresh"), Action::SyncBookshelf),
            PopoverItem::new(i18n::text_ref("login_title"), Action::OpenAuth),
            PopoverItem::new(i18n::text_ref("sleep_cover_preview"), Action::EnterSleepCover),
        ]
    } else {
        Vec::new()
    };

    let more_menu = app.show_sort_popover.then(|| ShelfMoreMenuModel {
        active_sort: app.library_sort,
        on_select_sort: Action::SetLibrarySort,
        show_progress: app.shelf_show_progress,
        on_toggle_progress: Action::ToggleShelfShowProgress,
        show_badge: app.shelf_show_badge,
        on_toggle_badge: Action::ToggleShelfShowBadge,
        manage_actions: &manage_actions,
        on_dismiss: Action::ToggleSortPopover,
    });

    let (jump_lbls, jump_idxs) = if app.shelf_jump_open {
        build_jump_entries(total_pages, page, Action::SetLibraryPage)
    } else {
        (Vec::new(), Vec::new())
    };
    let jump_entries: Vec<JumpPageEntry<'_, Action>> = jump_lbls
        .iter()
        .zip(jump_idxs.iter())
        .map(|(lbl, &idx)| JumpPageEntry {
            page: idx + 1,
            range_label: lbl.as_str(),
            on_select: Action::SetLibraryPage(idx),
        })
        .collect();

    let model = ShelfPageModel {
        kind: AppKind::Text,
        status: &app.status_snapshot,
        nav_tabs: &nav_tabs,
        on_open_search: Action::FocusSearchInput,
        on_toggle_more_menu: Action::ToggleSortPopover,
        filters: &filters,
        active_filter,
        filter_overflow_open: app.shelf_filter_overflow_open,
        on_toggle_filter_overflow: Some(Action::ToggleShelfFilterOverflow),
        cards: &cards,
        show_progress: app.shelf_show_progress,
        show_badge: app.shelf_show_badge,
        current_page: page + 1,
        total_pages,
        on_prev_page: (page > 0).then(|| Action::SetLibraryPage(page - 1)),
        on_next_page: (page + 1 < total_pages).then(|| Action::SetLibraryPage(page + 1)),
        jump_open: app.shelf_jump_open,
        on_toggle_jump: (total_pages > 1).then_some(Action::ToggleShelfJump),
        jump_entries: &jump_entries,
        jump_group_page: app.shelf_jump_group,
        on_jump_prev_group: (app.shelf_jump_group > 0)
            .then(|| Action::SetShelfJumpGroup(app.shelf_jump_group - 1)),
        on_jump_next_group: ((app.shelf_jump_group + 1) * 10 < total_pages)
            .then(|| Action::SetShelfJumpGroup(app.shelf_jump_group + 1)),
        on_empty_cta: Some(Action::SelectNavTab(NavTab::Bookstore)),
        more_menu,
        toast_msg: app.toast.as_deref(),
    };
    render_shelf_page(ui, &model, strings);
}

/// 2. Bookstore (Tab 2, persistent bottom nav per `04-app-framework.md`) &
///    Global Search (`KS1/KPW6-I1-Search` when searching or keyboard is docked).
pub fn render_bookstore_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let strings = i18n::shell_strings();
    let keyboard_open =
        app.ime.is_open() && app.ime.active_target == Some(super::ImeTarget::Search);
    let query_empty = app.search_input.text().trim().is_empty();

    // Top-level Tab 2 (`书城`) stays inside the persistent App Shell frame with
    // bottom navigation + header inline pager + Search icon (`04-app-framework.md`).
    if !keyboard_open && query_empty {
        let nav_tabs = build_nav_tabs();
        let (cols, _) = shelf_grid_dims(&t);
        let per_page = shelf_items_per_page(&t).max(1);
        let results = &app.search_results;
        let total_pages = results.len().div_ceil(per_page).max(1);
        let page = app.search_page.min(total_pages - 1);
        let start = page * per_page;
        let visible = &results[start..(start + per_page).min(results.len())];

        let subs: Vec<String> = visible
            .iter()
            .map(|b| {
                if b.category.is_empty() {
                    b.author.clone()
                } else {
                    format!("{} · {}", b.author, b.category)
                }
            })
            .collect();
        let on_shelf_lbl = i18n::text("on_shelf");
        let cards: Vec<ShelfCardItem<'_, Action>> = visible
            .iter()
            .enumerate()
            .map(|(i, book)| ShelfCardItem {
                title: &book.title,
                subtitle_with_progress: Some(subs[i].as_str()),
                subtitle_plain: Some(&book.author),
                badge: book.on_shelf.then_some(on_shelf_lbl.as_str()),
                cover: app.covers.get_loaded(&book.id),
                on_tap: Action::OpenBookDetail(book.id.clone()),
                on_long_press: None,
            })
            .collect();

        let header = ShellHeader {
            title: i18n::text_ref("weread_nav_store"),
            left: None,
            pager: (total_pages > 1).then(|| HeaderPager {
                current_page: page + 1,
                total_pages,
                jump_open: false,
                on_prev: (page > 0).then(|| Action::SetSearchPage(page - 1)),
                on_open_jump: None,
                on_next: (page + 1 < total_pages).then(|| Action::SetSearchPage(page + 1)),
            }),
            right: vec![HeaderAction::Icon {
                icon: IconId::Search,
                active: false,
                inverted: false,
                action: Action::FocusSearchInput,
            }],
        };

        render_shell_frame(
            ui,
            Some(&app.status_snapshot),
            Some(header),
            Some((&nav_tabs, 1)),
            app.toast.as_deref(),
            |ui| {
                if cards.is_empty() {
                    let empty_t = i18n::text("no_books");
                    empty_state(ui, IconId::Book, &empty_t, None, None);
                } else {
                    ui.vstack(
                        LayoutStyle::fill().with_padding(Edges::new(
                            t.shelf_grid_pad_top,
                            t.margin,
                            t.shelf_grid_pad_bottom,
                            t.margin,
                        )),
                        |ui| {
                            render_cover_grid(ui, cols, &cards, true, true);
                        },
                    );
                }
            },
        );
        return;
    }

    let per_page = search_results_per_page(&t, keyboard_open);
    let results = &app.search_results;
    let total_pages = results.len().div_ceil(per_page).max(1);
    let page = app.search_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(results.len());

    let recent_tags: Vec<(&str, Action)> = app
        .recent_queries
        .iter()
        .take(6)
        .map(|q| (q.as_str(), Action::ApplyRecentQuery(q.clone())))
        .collect();
    let hot_tags: Vec<(&str, Action)> = app
        .library_books
        .iter()
        .filter(|b| !b.id.starts_with("article:"))
        .take(6)
        .map(|b| (b.title.as_str(), Action::ApplyRecentQuery(b.title.clone())))
        .collect();

    let on_shelf_lbl = i18n::text("on_shelf");
    let visible = &results[start..end];
    let metas: Vec<String> = visible
        .iter()
        .map(|b| {
            if b.on_shelf {
                format!(
                    "{on_shelf_lbl} · {}",
                    format_book_progress(b.progress, b.finished)
                )
            } else {
                b.category.clone()
            }
        })
        .collect();
    let items: Vec<SearchResultItem<'_, Action>> = visible
        .iter()
        .enumerate()
        .map(|(i, book)| SearchResultItem {
            title: &book.title,
            author: &book.author,
            latest_chapter: (!book.category.is_empty()).then_some(book.category.as_str()),
            source_meta: (!metas[i].is_empty()).then_some(metas[i].as_str()),
            cover: app.covers.get_loaded(&book.id),
            on_tap: Action::OpenBookDetail(book.id.clone()),
        })
        .collect();

    let (jump_lbls, jump_idxs) = build_jump_entries(total_pages, page, Action::SetSearchPage);
    let jump_entries: Vec<JumpPageEntry<'_, Action>> = jump_lbls
        .iter()
        .zip(jump_idxs.iter())
        .map(|(lbl, &idx)| JumpPageEntry {
            page: idx + 1,
            range_label: lbl.as_str(),
            on_select: Action::SetSearchPage(idx),
        })
        .collect();

    let results_summary = strings.search.results_head(results.len(), 1);
    let body = if query_empty && results.is_empty() {
        SearchBodyState::Idle {
            recent: &recent_tags,
            on_clear_recent: (!recent_tags.is_empty()).then_some(Action::ClearRecentQueries),
            hot: &hot_tags,
        }
    } else if query_empty && !recent_tags.is_empty() && keyboard_open {
        SearchBodyState::Idle {
            recent: &recent_tags,
            on_clear_recent: Some(Action::ClearRecentQueries),
            hot: &hot_tags,
        }
    } else if results.is_empty() {
        SearchBodyState::Empty {
            query: app.search_input.text(),
        }
    } else {
        SearchBodyState::Results {
            summary: Some(&results_summary),
            items: &items,
            current_page: page + 1,
            total_pages,
            on_prev_page: (page > 0).then(|| Action::SetSearchPage(page - 1)),
            on_next_page: (page + 1 < total_pages).then(|| Action::SetSearchPage(page + 1)),
            jump_open: app.search_jump_open,
            on_toggle_jump: (total_pages > 1).then_some(Action::ToggleSearchJump),
            jump_entries: &jump_entries,
            jump_group_page: app.search_jump_group,
            on_jump_prev_group: (app.search_jump_group > 0)
                .then(|| Action::SetSearchJumpGroup(app.search_jump_group - 1)),
            on_jump_next_group: ((app.search_jump_group + 1) * 10 < total_pages)
                .then(|| Action::SetSearchJumpGroup(app.search_jump_group + 1)),
        }
    };

    let comp = (keyboard_open && !app.ime.input.composition.is_empty())
        .then_some(app.ime.input.composition.as_str());
    let model = SearchPageModel {
        status: &app.status_snapshot,
        on_back: Action::SelectNavTab(NavTab::Library),
        input: &app.search_input,
        composition: comp,
        on_focus_input: Action::FocusSearchInput,
        on_clear_input: Action::ClearSearchInput,
        keyboard_open,
        body,
        toast_msg: app.toast.as_deref(),
    };
    let dict = app.dictionary();
    let search_lbl = i18n::text("search");
    render_search_page(ui, &model, strings, |ui| {
        touch_keyboard(
            ui,
            &app.ime,
            dict,
            &strings.ui.keyboard,
            &search_lbl,
            Action::Keyboard,
        );
    });
}

/// 3. Book Detail screen (`KS1-I3-BookDetail` two-column / `KPW6-I3-BookDetail`).
pub fn render_detail_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let strings = i18n::shell_strings();
    let Some(book) = &app.detail_book else {
        let empty_t = i18n::text("no_book_selected");
        let empty_h = i18n::text("select_book_hint");
        let ret_lbl = i18n::text("return_library");
        render_shell_frame(
            ui,
            Some(&app.status_snapshot),
            Some(ShellHeader {
                title: &strings.detail.book_title,
                left: Some((IconId::Back, Action::BackToLibrary)),
                pager: None,
                right: Vec::new(),
            }),
            None,
            app.toast.as_deref(),
            |ui| {
                empty_state(
                    ui,
                    IconId::Book,
                    &empty_t,
                    Some(&empty_h),
                    Some((ret_lbl.as_str(), Action::BackToLibrary)),
                );
            },
        );
        return;
    };

    let per_page = detail_chapters_per_page(&t);
    let read_label = if book.progress > 0.001 {
        strings.detail.continue_reading.as_str()
    } else {
        strings.detail.start_reading.as_str()
    };
    let pct_str = format_book_progress(book.progress, book.finished);
    let current_chapter_idx = app.detail_position.as_ref().map(|p| p.chapter_index);
    let pos_label = current_chapter_idx
        .and_then(|idx| app.detail_chapters.iter().find(|c| c.index == idx))
        .or_else(|| app.detail_chapters.first())
        .map(|c| c.title.clone());

    let status_val = if book.finished {
        i18n::text("read_finished")
    } else if book.progress > 0.001 {
        i18n::text("filter_reading")
    } else {
        i18n::text("filter_unread")
    };
    let ch_count = book.total_chapters.max(app.detail_chapters.len() as u32);
    let chapters_val = i18n::format("weread_meta_chapters_fmt", &[("count", ch_count.to_string())]);
    let source_val = if book.source == "local" {
        i18n::text("filter_local")
    } else {
        i18n::text("weread_meta_source_val")
    };
    let meta_k_status = i18n::text("weread_meta_status");
    let meta_k_chapters = i18n::text("weread_meta_chapters");
    let meta_k_source = i18n::text("weread_meta_source");
    let meta_rows = [
        (meta_k_status.as_str(), status_val.as_str()),
        (meta_k_chapters.as_str(), chapters_val.as_str()),
        (meta_k_source.as_str(), source_val.as_str()),
    ];

    let filters = [
        (
            strings.detail.filter_all.as_str(),
            Action::SetDetailFilter(DetailFilter::All),
        ),
        (
            strings.detail.filter_unread.as_str(),
            Action::SetDetailFilter(DetailFilter::Unread),
        ),
        (
            strings.detail.filter_cached.as_str(),
            Action::SetDetailFilter(DetailFilter::Cached),
        ),
        (
            strings.detail.filter_bookmarks.as_str(),
            Action::SetDetailFilter(DetailFilter::Bookmarks),
        ),
    ];
    let active_filter = match app.detail_filter {
        DetailFilter::All => 0,
        DetailFilter::Unread => 1,
        DetailFilter::Cached => 2,
        DetailFilter::Bookmarks => 3,
    };

    let is_bookmarks = app.detail_filter == DetailFilter::Bookmarks;
    let mut filtered_chapters: Vec<&crate::domain::Chapter> = app
        .detail_chapters
        .iter()
        .filter(|ch| match app.detail_filter {
            DetailFilter::All | DetailFilter::Bookmarks => true,
            DetailFilter::Unread => {
                !book.finished && current_chapter_idx.is_none_or(|cur| ch.index >= cur)
            }
            DetailFilter::Cached => ch.cached,
        })
        .collect();
    if !app.detail_sort_asc {
        filtered_chapters.reverse();
    }

    let total_items = if is_bookmarks {
        app.detail_bookmarks.len()
    } else {
        filtered_chapters.len()
    };
    let total_pages = total_items.div_ceil(per_page).max(1);
    let page = app.detail_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(total_items);

    let cached_lbl = strings.detail.status_cached.as_str();
    let current_lbl = i18n::text_ref("current_chapter");
    let ch_indices: Vec<String> = if is_bookmarks {
        Vec::new()
    } else {
        filtered_chapters[start..end]
            .iter()
            .map(|ch| format!("{}", ch.index + 1))
            .collect()
    };
    let ch_rows: Vec<ChapterRowModel<'_, Action>> = if is_bookmarks {
        Vec::new()
    } else {
        filtered_chapters[start..end]
            .iter()
            .enumerate()
            .map(|(i, ch)| {
                let is_current = current_chapter_idx == Some(ch.index);
                let is_read =
                    book.finished || current_chapter_idx.is_some_and(|cur| ch.index < cur);
                let has_bookmark = app
                    .detail_bookmarks
                    .iter()
                    .any(|bm| bm.chapter_index == ch.index);
                let prog_lbl = is_current.then_some(current_lbl);
                ChapterRowModel {
                    index_label: ch_indices[i].as_str(),
                    title: &ch.title,
                    progress_label: prog_lbl,
                    is_current,
                    is_read,
                    has_bookmark,
                    trailing: if ch.cached {
                        ChapterTrailing::Text(cached_lbl)
                    } else {
                        ChapterTrailing::None
                    },
                    batch_selected: None,
                    enabled: true,
                    row_height: Some(t.detail_chapter_row_height),
                    on_tap: Some(Action::OpenReaderForBook {
                        book_id: book.id.clone(),
                        chapter_index: Some(ch.index),
                    }),
                }
            })
            .collect()
    };

    let bm_locs: Vec<String> = if is_bookmarks {
        app.detail_bookmarks[start..end]
            .iter()
            .map(|bm| {
                i18n::format(
                    "chapter_label",
                    &[("index", (bm.chapter_index + 1).to_string())],
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    let bm_rows: Vec<DetailBookmarkItem<'_, Action>> = if is_bookmarks {
        app.detail_bookmarks[start..end]
            .iter()
            .enumerate()
            .map(|(i, bm)| DetailBookmarkItem {
                excerpt: if bm.label.is_empty() {
                    bm_locs[i].as_str()
                } else {
                    bm.label.as_str()
                },
                location_meta: bm_locs[i].as_str(),
                deleted: false,
                on_jump: Some(Action::OpenReaderForBook {
                    book_id: book.id.clone(),
                    chapter_index: Some(bm.chapter_index),
                }),
                on_delete: Some(Action::DeleteDetailBookmark(bm.id.clone())),
                on_restore: None,
            })
            .collect()
    } else {
        Vec::new()
    };

    let catalog = if is_bookmarks {
        DetailCatalogContent::Bookmarks(&bm_rows)
    } else {
        DetailCatalogContent::Chapters(&ch_rows)
    };

    let (jump_lbls, jump_idxs) = build_jump_entries(total_pages, page, Action::SetDetailPage);
    let jump_entries: Vec<JumpPageEntry<'_, Action>> = jump_lbls
        .iter()
        .zip(jump_idxs.iter())
        .map(|(lbl, &idx)| JumpPageEntry {
            page: idx + 1,
            range_label: lbl.as_str(),
            on_select: Action::SetDetailPage(idx),
        })
        .collect();

    let no_intro = i18n::text("no_introduction");
    let intro = if book.intro.trim().is_empty() {
        no_intro.as_str()
    } else {
        book.intro.as_str()
    };

    let model = WorkDetailModel {
        kind: AppKind::Text,
        status: &app.status_snapshot,
        on_back: Action::BackToLibrary,
        on_open_more: None,
        more_open: false,
        cover: app.covers.get_loaded(&book.id),
        title: &book.title,
        author: &book.author,
        position_label: pos_label.as_deref(),
        position_pct: Some(pct_str.as_str()),
        position_progress: Some((book.progress * 100.0).round().clamp(0.0, 100.0) as u8),
        primary_label: read_label,
        on_primary: Action::OpenReaderForBook {
            book_id: book.id.clone(),
            chapter_index: None,
        },
        in_shelf: book.on_shelf,
        on_toggle_shelf: Action::ToggleDetailShelf,
        on_enter_cache: None,
        synopsis_preview: intro,
        on_open_synopsis: Action::ToggleDetailSynopsisModal,
        synopsis_modal_text: app.detail_synopsis_open.then_some(intro),
        on_close_synopsis: Some(Action::ToggleDetailSynopsisModal),
        meta_rows: &meta_rows,
        filters: &filters,
        active_filter,
        sort: (!is_bookmarks).then_some((app.detail_sort_asc, Action::ToggleDetailSort)),
        batch_bar: None,
        catalog,
        current_page: page + 1,
        total_pages,
        on_prev_page: (page > 0).then(|| Action::SetDetailPage(page - 1)),
        on_next_page: (page + 1 < total_pages).then(|| Action::SetDetailPage(page + 1)),
        jump_open: app.detail_jump_open,
        on_toggle_jump: (total_pages > 1).then_some(Action::ToggleDetailJump),
        jump_entries: &jump_entries,
        jump_group_page: app.detail_jump_group,
        on_jump_prev_group: (app.detail_jump_group > 0)
            .then(|| Action::SetDetailJumpGroup(app.detail_jump_group - 1)),
        on_jump_next_group: ((app.detail_jump_group + 1) * 10 < total_pages)
            .then(|| Action::SetDetailJumpGroup(app.detail_jump_group + 1)),
        toast_msg: app.toast.as_deref(),
    };
    render_work_detail_page(ui, &model, strings);
}

/// 4. Auth / QR Login screen (`340/250`, `24/16` white-backed QR, 4-digit OTP keypad).
pub fn render_auth_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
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

    let mut buttons = Vec::with_capacity(3);
    if app.auth_need_otp {
        buttons.push(QrActionButton {
            label: submit_lbl.as_str(),
            icon: None,
            primary: true,
            enabled: app.auth_otp_digits.len() == 4 && !app.auth_otp_submitting,
            action: Some(Action::AuthOtpSubmit),
        });
    }
    buttons.push(QrActionButton {
        label: refresh_lbl.as_str(),
        icon: Some(IconId::Refresh),
        primary: false,
        enabled: true,
        action: Some(Action::RefreshQrCode),
    });
    if app.backend.is_authenticated() {
        buttons.push(QrActionButton {
            label: logout_lbl.as_str(),
            icon: Some(IconId::Close),
            primary: false,
            enabled: true,
            action: Some(Action::SignOut),
        });
    } else {
        buttons.push(QrActionButton {
            label: demo_lbl.as_str(),
            icon: Some(IconId::Book),
            primary: !app.auth_need_otp,
            enabled: true,
            action: Some(Action::EnableOfflineDemo),
        });
    }

    render_shell_frame(
        ui,
        Some(&app.status_snapshot),
        Some(ShellHeader {
            title: title.as_str(),
            left: Some((IconId::Back, Action::BackToLibrary)),
            pager: None,
            right: vec![HeaderAction::Icon {
                icon: IconId::Refresh,
                active: false,
                inverted: false,
                action: Action::RefreshQrCode,
            }],
        }),
        None,
        app.toast.as_deref(),
        |ui| {
            let model = QrActionCardModel {
                heading: if app.auth_need_otp { scan_lbl.as_str() } else { "" },
                qr_image: app.auth_qr_image.clone(),
                placeholder_icon: IconId::Lock,
                status: if app.auth_status.is_empty() {
                    scan_lbl.as_str()
                } else {
                    app.auth_status.as_str()
                },
                substatus: (!app.account_label.is_empty()).then_some(app.account_label.as_str()),
                compact_inline: false,
                buttons: &buttons,
            };
            if app.auth_need_otp {
                let mut otp_slot = |ui: &mut Ui<'_, Action>| {
                    render_otp_entry_widget(ui, app);
                };
                render_qr_action_card(ui, model, Some(&mut otp_slot));
            } else {
                render_qr_action_card(ui, model, None);
            }
        },
    );
}

fn render_otp_entry_widget(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let slot_side = if t.scribe { 68 } else { 56 };
    let key_w = if t.scribe { 96 } else { 78 };
    let key_h = t.touch;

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

/// 5. Notes & Statistics screen (2 sub-tabs: Notes | Statistics, upgraded to List Kit + B1 status bar).
pub fn render_auxiliary_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let nav_tabs = build_nav_tabs();
    let active_tab_idx = match app.aux_tab {
        AuxTab::Notes => 0,
        AuxTab::Statistics => 1,
    };

    let header_title = match app.aux_tab {
        AuxTab::Notes => i18n::text("my_notes"),
        AuxTab::Statistics => i18n::text("reading_statistics"),
    };
    let tab_notes = i18n::text("notes");
    let tab_stats = i18n::text("statistics");

    let t = *ui.theme();
    let notes_per_page = if t.scribe { 8 } else { 6 };
    let notes_total_pages = app.all_notes.len().div_ceil(notes_per_page).max(1);
    let notes_page = app.notes_page.min(notes_total_pages - 1);
    let header_pager = (app.aux_tab == AuxTab::Notes && notes_total_pages > 1).then(|| HeaderPager {
        current_page: notes_page + 1,
        total_pages: notes_total_pages,
        jump_open: false,
        on_prev: (notes_page > 0).then(|| Action::SetNotesPage(notes_page - 1)),
        on_open_jump: None,
        on_next: (notes_page + 1 < notes_total_pages)
            .then(|| Action::SetNotesPage(notes_page + 1)),
    });

    render_shell_frame(
        ui,
        Some(&app.status_snapshot),
        Some(ShellHeader {
            title: &header_title,
            left: None,
            pager: header_pager,
            right: vec![HeaderAction::Icon {
                icon: IconId::Refresh,
                active: false,
                inverted: false,
                action: Action::SyncStatistics,
            }],
        }),
        Some((&nav_tabs, 2)),
        app.toast.as_deref(),
        |ui| {
            tab_strip_styled(
                ui,
                &[
                    (tab_notes.as_str(), Action::SelectAuxTab(AuxTab::Notes)),
                    (tab_stats.as_str(), Action::SelectAuxTab(AuxTab::Statistics)),
                ],
                active_tab_idx,
                true,
                None,
            );

            match app.aux_tab {
                AuxTab::Notes => render_notes_tab(ui, app),
                AuxTab::Statistics => render_statistics_tab(ui, app),
            }
        },
    );
}

fn render_notes_tab(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let per_page = if t.scribe { 8 } else { 6 };
    let total_pages = app.all_notes.len().div_ceil(per_page).max(1);
    let page = app.notes_page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(app.all_notes.len());

    ui.vstack(
        LayoutStyle::fill().with_padding(Edges::vh(t.gap_sm, t.margin)),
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
                let snippets: Vec<SnippetJumpItem<'_, Action>> = app.all_notes[start..end]
                    .iter()
                    .map(|note| SnippetJumpItem {
                        heading: &note.book_title,
                        meta: Some(note.location.as_str()),
                        excerpt: &note.excerpt,
                        on_tap: Action::OpenReaderForBook {
                            book_id: note.book_id.clone(),
                            chapter_index: Some(note.chapter_index),
                        },
                    })
                    .collect();
                render_snippet_list(ui, &snippets);
            }
        },
    );
}

fn render_statistics_tab(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let kpi_cols = if t.scribe { 4 } else { 2 };
    let bar_count = 7;
    let bar_row_h = if t.scribe { 26 } else { 22 };
    let bar_gap = if t.scribe { t.gap_sm } else { 6 };
    let rank_count = if t.scribe { 5 } else { 3 };
    let panel_pad = if t.scribe { t.gap_md } else { t.gap_sm };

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
            .with_padding(Edges::vh(t.gap_md, t.margin))
            .with_gap(t.gap_md),
        |ui| {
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
                        let mins =
                            i18n::format("minutes", &[("count", (bar.seconds / 60).to_string())]);
                        ui.hstack(
                            LayoutStyle::fill_width()
                                .with_height(Size::Fixed(bar_row_h))
                                .with_align(Align::Center)
                                .with_gap(t.gap_sm),
                            |ui| {
                                ui.text_with_layout(
                                    &bar.label,
                                    TextStyle::new(t.meta_size, t.palette.secondary),
                                    LayoutStyle::fixed(if t.scribe { 84 } else { 64 }, bar_row_h),
                                );
                                ui.progress_bar(
                                    ratio,
                                    LayoutStyle::fill_width().with_height(Size::Fixed(10)),
                                    t.palette.ink,
                                    t.palette.paper,
                                    Some(t.palette.line),
                                );
                                ui.text_with_layout(
                                    &mins,
                                    TextStyle::new(t.meta_size, t.palette.muted)
                                        .with_align(TextAlign::Right),
                                    LayoutStyle::fixed(if t.scribe { 84 } else { 68 }, bar_row_h),
                                );
                            },
                        );
                    }
                },
            );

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
    let pad = if t.scribe { t.gap_md } else { t.gap_sm };
    // P2/P14: no gray fill as state — clean paper surface with 1px line border.
    ui.panel(
        LayoutStyle::fill_width()
            .with_padding(Edges::all(pad))
            .with_gap(4),
        BoxStyle::bordered(Some(t.palette.paper), t.palette.line, t.rule_width),
        |ui| {
            ui.text(label, TextStyle::new(t.meta_size, t.palette.muted));
            ui.text(
                value,
                TextStyle::new(t.heading_size, t.palette.ink).with_bold(true),
            );
        },
    );
}

/// 6. Canonical Settings screen (`KS1-P2-Settings` two panes / `KPW6-P2-Settings` two levels).
pub fn render_settings_screen(ui: &mut Ui<'_, Action>, app: &WereadEinkApp) {
    let t = *ui.theme();
    let strings = i18n::shell_strings();
    let nav_tabs = build_nav_tabs();

    let acc_group_title = i18n::text("weread_account_group");
    let acc_status_title = i18n::text("weread_account_sub");
    let acc_sync_title = i18n::text("weread_sync_now");
    let acc_sync_sub = i18n::text("weread_sync_sub");
    let acc_logout_title = i18n::text("logout");
    let acc_login_lbl = i18n::text("login_title");

    let mut account_rows = vec![
        SettingRow::Value {
            title: &acc_status_title,
            sub: None,
            value: if app.account_label.is_empty() {
                acc_login_lbl.clone()
            } else {
                app.account_label.clone()
            },
            kind: ValueKind::Open(Action::OpenAuth),
        },
        SettingRow::Value {
            title: &acc_sync_title,
            sub: Some(&acc_sync_sub),
            value: i18n::text("sync"),
            kind: ValueKind::RunNow(Action::SyncBookshelf),
        },
    ];
    if app.backend.is_authenticated() {
        account_rows.push(SettingRow::Value {
            title: &acc_logout_title,
            sub: None,
            value: String::new(),
            kind: ValueKind::Danger(Action::OpenLogoutDialog),
        });
    }

    let tap_zone_label = tap_zone_label_for(app.tap_zone_preset, strings);
    let import_summary = i18n::format(
        "importable_files_count",
        &[("count", app.import_candidates.len().to_string())],
    );
    let cache_kib = app.storage_summary.body_bytes / 1024;
    let cache_label_owned = (cache_kib > 0).then(|| {
        if cache_kib >= 1024 {
            format!("{:.1} MB", (cache_kib as f64) / 1024.0)
        } else {
            format!("{cache_kib} KB")
        }
    });
    let device_label = format!(
        "{} ({}×{})",
        t.profile.name(),
        t.logical_width,
        t.logical_height
    );
    let font_dir_summary = Some((
        i18n::format(
            "weread_fonts_count_fmt",
            &[("count", app.discovered_fonts.len().to_string())],
        ),
        Action::RefreshDiscoveredFonts,
    ));
    let shared_fonts_label = i18n::format(
        "weread_shared_fonts_summary_fmt",
        &[("count", app.discovered_fonts.len().to_string())],
    );

    let shared_state = SharedSettingsState {
        kind: AppKind::Text,
        is_scribe: t.scribe,
        supports_frontlight: app.frontlight.capabilities().brightness,
        supports_warmth: app.frontlight.capabilities().warmth,
        use_tap_zones: true,
        dark_mode: app.preferences.dark_mode,
        on_toggle_dark: Action::ToggleDarkMode,
        brightness: app.frontlight.brightness(),
        on_set_brightness: Action::SetBrightness,
        warmth: app.frontlight.warmth(),
        on_set_warmth: Action::SetWarmth,
        refresh_preset: app.refresh_preset,
        on_select_refresh: Action::SelectRefreshPresetIndex,
        full_refresh_every: app.full_refresh_every,
        on_select_full_refresh: Action::SelectFullRefreshIndex,
        nav_full_refresh: app.preferences.flash_on_navigation,
        on_toggle_nav_full_refresh: Action::TogglePreference("flash_on_navigation"),
        rotated_180: app.reader.unified.panel.display.is_rotated_180(),
        on_toggle_rotate_180: Action::TogglePortrait180,
        tap_zone_label,
        on_open_tap_zones: Action::OpenTapZonesDialog,
        tap_cover_open_reader: app.preferences.tap_cover_open_reader,
        on_toggle_tap_cover_open_reader: Action::TogglePreference("tap_cover_open_reader"),
        font_dir_summary,
        comic_smart_crop: false,
        on_toggle_comic_smart_crop: Action::ClearToast,
        comic_split_spread: false,
        comic_split_spread_disabled: true,
        on_toggle_comic_split_spread: Action::ClearToast,
        sleep_cover: app.preferences.sleep_cover,
        on_toggle_sleep_cover: Action::TogglePreference("sleep_cover"),
        keep_awake: app.preferences.keep_awake,
        on_toggle_keep_awake: Action::TogglePreference("keep_awake"),
        local_import_summary: import_summary,
        on_import_local: Action::ImportLocalFiles,
        cache_size_label: cache_label_owned.as_deref(),
        on_open_clear_cache: Action::OpenClearCacheDialog,
        device_label,
        shared_fonts_label,
        app_version: format!("v{}", env!("CARGO_PKG_VERSION")),
    };

    let mut groups = Vec::with_capacity(6);
    groups.push(SettingsGroup {
        title: &acc_group_title,
        summary: None,
        rows: account_rows,
    });
    groups.extend(build_shared_settings_groups(&shared_state, strings));

    let model = SettingsPageModel {
        status: &app.status_snapshot,
        nav_tabs: &nav_tabs,
        settings_nav_idx: 3,
        groups: &groups,
        active_group: app.settings_active_group,
        on_select_group: Action::SelectSettingsGroup,
        on_back_to_index: Action::CloseSettingsGroup,
        on_request_exit: Action::OpenExitDialog,
        toast_msg: app.toast.as_deref(),
    };

    let any_dialog = app.show_tap_zones_dialog
        || app.show_clear_cache_dialog
        || app.show_logout_dialog
        || app.show_exit_dialog;

    if !any_dialog {
        render_settings_page(ui, &model, strings);
        return;
    }

    ui.zstack(LayoutStyle::fill(), |ui| {
        render_settings_page(ui, &model, strings);

        if app.show_tap_zones_dialog {
            render_tap_zone_dialog(
                ui,
                app.tap_zone_preset,
                Action::SelectTapZonePreset,
                Action::CloseSettingsDialogs,
                strings,
            );
        } else if app.show_clear_cache_dialog {
            let body = strings
                .settings
                .clear_cache_body(false, cache_label_owned.as_deref().unwrap_or("0 KB"));
            render_confirm_dialog(
                ui,
                ConfirmDialogModel {
                    title: &strings.settings.clear_cache_title,
                    body: &body,
                    cancel_label: Some(&strings.common.cancel),
                    confirm_label: &strings.settings.clear_cache,
                    on_cancel: Some(Action::CloseSettingsDialogs),
                    on_confirm: Action::ConfirmClearCache,
                    on_backdrop: Action::CloseSettingsDialogs,
                },
            );
        } else if app.show_logout_dialog {
            let logout_body = i18n::text("weread_logout_body");
            render_confirm_dialog(
                ui,
                ConfirmDialogModel {
                    title: &strings.settings.logout_title,
                    body: &logout_body,
                    cancel_label: Some(&strings.common.cancel),
                    confirm_label: &strings.settings.logout_confirm,
                    on_cancel: Some(Action::CloseSettingsDialogs),
                    on_confirm: Action::SignOut,
                    on_backdrop: Action::CloseSettingsDialogs,
                },
            );
        } else if app.show_exit_dialog {
            render_confirm_dialog(
                ui,
                ConfirmDialogModel {
                    title: &strings.settings.exit_title,
                    body: &strings.settings.exit_body,
                    cancel_label: Some(&strings.common.cancel),
                    confirm_label: &strings.common.exit,
                    on_cancel: Some(Action::CloseSettingsDialogs),
                    on_confirm: Action::Quit,
                    on_backdrop: Action::CloseSettingsDialogs,
                },
            );
        }
    });
}

fn tap_zone_label_for(preset: TapZonePreset, strings: &kindle_app_shell::ShellStrings) -> String {
    let tz = &strings.tap_zone;
    match preset {
        TapZonePreset::StandardThreeZone => tz.std_three.clone(),
        TapZonePreset::AsymmetricRightHanded => tz.right_asym.clone(),
        TapZonePreset::FullScreenAdvance => tz.full_next.clone(),
        TapZonePreset::LShaped => tz.l_shaped.clone(),
        TapZonePreset::SwipeOnly => tz.swipe_only.clone(),
    }
}

/// 7. Full-screen Sleep Cover (`KS1-P3-Sleep` / `KPW6-P3-Sleep`).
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

    render_sleep_cover(
        ui,
        SleepCoverModel {
            title: &title,
            subtitle: Some(&subtitle),
            cover,
        },
        i18n::shell_strings(),
    );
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
