//! Refresh scheduling delegated to `kindle_hw::refresh_policy`.

use std::time::Duration;

pub use kindle_hw::refresh_policy::{
    LogicalRect as RefreshRect, RefreshKind, RefreshPlan, RefreshPolicyConfig, RefreshReason,
};

/// Policy is separate from the backend's ability to execute a waveform.
///
/// A sink may enqueue these plans for post-render execution. Queue acceptance
/// must not be reported as a completed hardware update by the caller.
#[derive(Debug)]
pub struct RefreshScheduler {
    inner: kindle_hw::refresh_policy::RefreshScheduler,
}

impl Default for RefreshScheduler {
    fn default() -> Self {
        Self {
            inner: kindle_hw::refresh_policy::RefreshScheduler::new(
                RefreshPolicyConfig::text_default(),
            ),
        }
    }
}

impl RefreshScheduler {
    pub fn set_reader_interval(&mut self, pages: u32) -> Result<(), &'static str> {
        if !matches!(pages, 0 | 1 | 6 | 12) {
            return Err("reader refresh interval must be 0, 1, 6, or 12");
        }
        self.inner.set_reader_full_every(pages);
        Ok(())
    }

    pub fn set_flash_on_navigation(&mut self, enabled: bool) {
        self.inner.set_flash_on_navigation(enabled);
    }

    pub fn plan(&mut self, reason: RefreshReason, now: Duration) -> Option<RefreshPlan> {
        self.inner.plan(reason, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_content_updates_require_a_full_refresh() {
        let mut scheduler = RefreshScheduler::default();
        for _ in 0..5 {
            assert_eq!(
                scheduler
                    .plan(RefreshReason::Content, Duration::ZERO)
                    .unwrap()
                    .kind,
                RefreshKind::Ui
            );
        }
        assert_eq!(
            scheduler
                .plan(RefreshReason::Content, Duration::ZERO)
                .unwrap()
                .kind,
            RefreshKind::Full
        );
        assert_eq!(
            scheduler
                .plan(RefreshReason::Content, Duration::ZERO)
                .unwrap()
                .kind,
            RefreshKind::Ui
        );
    }

    #[test]
    fn progress_is_rate_limited_without_delaying_other_interactions() {
        let mut scheduler = RefreshScheduler::default();
        assert!(
            scheduler
                .plan(RefreshReason::Progress, Duration::ZERO)
                .is_some()
        );
        assert!(
            scheduler
                .plan(RefreshReason::Progress, Duration::from_millis(999))
                .is_none()
        );
        assert_eq!(
            scheduler
                .plan(RefreshReason::Press, Duration::from_millis(999))
                .unwrap()
                .kind,
            RefreshKind::Fast
        );
        assert_eq!(
            scheduler
                .plan(RefreshReason::Progress, Duration::from_secs(1))
                .unwrap()
                .kind,
            RefreshKind::Fast
        );
    }

    #[test]
    fn reader_turns_follow_configured_interval_and_covers_skip_budget() {
        let mut scheduler = RefreshScheduler::default();
        assert!(scheduler.set_reader_interval(3).is_err());
        scheduler.set_reader_interval(6).unwrap();
        for _ in 0..5 {
            assert_eq!(
                scheduler
                    .plan(RefreshReason::ReaderTurn, Duration::ZERO)
                    .unwrap()
                    .kind,
                RefreshKind::Partial
            );
        }
        assert_eq!(
            scheduler
                .plan(RefreshReason::CoversLoaded, Duration::ZERO)
                .unwrap()
                .kind,
            RefreshKind::Ui
        );
        assert_eq!(
            scheduler
                .plan(RefreshReason::ReaderTurn, Duration::ZERO)
                .unwrap()
                .kind,
            RefreshKind::Full
        );
        scheduler.set_flash_on_navigation(false);
        assert_eq!(
            scheduler
                .plan(RefreshReason::EnterScreen, Duration::ZERO)
                .unwrap()
                .kind,
            RefreshKind::Ui
        );
    }
}
