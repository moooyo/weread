//! Public Source image preparation refuses image capacity before planning copies.

use super::*;
use crate::article::{ImageTestLimits, image_budget_tests::ObservationScope};

#[test]
fn source_article_image_quota_is_resource_typed_before_plan_copy() {
    let html = "<p>A</p><img src='https://fixture.invalid/figure.png'>";
    for limits in [
        ImageTestLimits {
            raw_url_bytes: 8,
            ..ImageTestLimits::default()
        },
        ImageTestLimits {
            work_bytes: 0,
            ..ImageTestLimits::default()
        },
        ImageTestLimits {
            metadata_bytes: 0,
            ..ImageTestLimits::default()
        },
    ] {
        let scope = ObservationScope::start(limits);
        let error = make_plan("book", "chapter", html, None).unwrap_err();
        assert!(matches!(error, SourceError::ResponseTooLarge));
        assert!(!error.requires_login() && !error.retryable());
        assert_eq!(scope.stats().usage.url_parse_calls, 0);
        assert_eq!(scope.stats().usage.url_input_copies, 0);
        assert_eq!(scope.stats().usage.url_hashes, 0);
    }
}
