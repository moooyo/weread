//! Whole-string Unicode lowercase semantics and search query bounds.

use super::*;
use std::cell::Cell;

thread_local! { static TRANSFORMS: Cell<usize> = const { Cell::new(0) }; }
pub(super) fn observe_transform(_: usize) {
    TRANSFORMS.with(|slot| slot.set(slot.get() + 1));
}
fn reset() {
    TRANSFORMS.with(|slot| slot.set(0));
}

fn fixture() -> Result<Store> {
    let store = Store::open(":memory:")?;
    store.upsert_book(&Book {
        title: "\u{130} \u{391}\u{3a3}".into(),
        author: "Author".into(),
        category: "Category".into(),
        intro: "Keep intro".into(),
        source: "local".into(),
        ..Book::new("book", "")
    })?;
    reset();
    Ok(store)
}

#[test]
fn search_retains_contextual_sigma_and_expanding_unicode_lowercase() -> Result<()> {
    let store = fixture()?;
    assert_eq!(store.search_book_metadata("\u{3b1}\u{3c2}", true)?.len(), 1);
    assert_eq!(TRANSFORMS.with(Cell::get), 1);
    reset();
    assert_eq!(store.search_book_metadata("i\u{307}", true)?.len(), 1);
    assert_eq!(TRANSFORMS.with(Cell::get), 1);
    assert_eq!(store.book_read_stats().intro_copies, 0);
    Ok(())
}

#[test]
fn empty_search_and_title_short_circuit_do_not_transform_other_fields() -> Result<()> {
    let store = fixture()?;
    assert_eq!(store.search_book_metadata("  ", true)?.len(), 1);
    assert_eq!(TRANSFORMS.with(Cell::get), 0);
    assert_eq!(store.search_book_metadata("author", true)?.len(), 1);
    assert_eq!(TRANSFORMS.with(Cell::get), 2);
    Ok(())
}

#[test]
fn oversized_search_query_is_rejected_without_reading_books() -> Result<()> {
    let store = fixture()?;
    let oversized = "q".repeat(32 * 1024 + 1);
    let error = store.search_book_metadata(&oversized, true).unwrap_err();
    assert!(error.downcast_ref::<StoreInventoryLimit>().is_some());
    assert_eq!(TRANSFORMS.with(Cell::get), 0);
    assert_eq!(store.book_read_stats().metadata_rows, 0);
    assert_eq!(store.book("book")?.unwrap().intro, "Keep intro");
    Ok(())
}
