//! Public Source style gates stay resource typed.

use super::*;
use crate::article::{StyleTestLimits, style_budget_tests::ObservationScope};

#[test]
fn source_style_quota_precedes_plan() {
    let html = "<p style='color:Blue'>A</p><img src='https://fixture.invalid/figure.png'>";
    for limits in [
        StyleTestLimits {
            work_bytes: 0,
            ..StyleTestLimits::default()
        },
        StyleTestLimits {
            metadata_bytes: 0,
            ..StyleTestLimits::default()
        },
    ] {
        let scope = ObservationScope::start(limits);
        let error = make_plan("style-book", "style-chapter", html, None).unwrap_err();
        assert!(matches!(error, SourceError::ResponseTooLarge));
        assert!(!error.requires_login() && !error.retryable());
        assert_eq!(scope.stats().usage.style_scans, 0);
        assert_eq!(scope.stats().usage.lowered_chars, 0);
        assert_eq!(scope.stats().usage.normalized_bytes, 0);
    }
}

#[test]
fn source_style_gate_preserves_original_reference_visibility() {
    let html = concat!(
        "<div style='D I S P L A Y : N O N E'>",
        "<img src='https://fixture.invalid/figure.png'></div><p>A</p>"
    );
    let plan = make_plan("book", "chapter", html, None).unwrap();
    // The preflight does not turn Source planning into a visibility filter.
    // The strict anchor consumer still makes its original suppression choice.
    assert_eq!(plan.references.len(), 1);
    assert_eq!(plan.remote_images.len(), 1);
    let scope = ObservationScope::start(StyleTestLimits::default());
    assert!(crate::article::image_anchors(html, "A").unwrap().is_empty());
    assert_eq!(scope.stats().usage.style_scans, 1);
}
