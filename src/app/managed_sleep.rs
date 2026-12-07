//! Nonce-bound cooperative handoff to the launcher's resident sleep supervisor.

use super::session_restore::LauncherContext;
use super::*;
use crate::platform::ManagedSleepState;
use anyhow::{bail, ensure};
#[cfg(test)]
use kindle_hw::sleep_runtime::{
    DEFAULT_RESUME_TIMEOUT as RESUME_TIMEOUT, DEFAULT_SUSPEND_TIMEOUT as SUSPEND_TIMEOUT,
};
use kindle_hw::sleep_runtime::{ManagedSleepCoordinator, SleepPhase};

#[cfg(test)]
const PRESENTATION_TIMEOUT: Duration = SUSPEND_TIMEOUT;

#[derive(Default)]
pub(super) struct ManagedSleep {
    initialized: bool,
    context: Option<LauncherContext>,
    advertised: bool,
    coordinator: ManagedSleepCoordinator,
    failed: bool,
}

/// Keeps the protocol testable without a framebuffer, signals, or an account.
trait ManagedSleepHost {
    fn supported(&self) -> bool;
    fn closing(&self) -> bool;
    fn render_state(&self) -> Result<ManagedSleepState>;
    fn set_sleeping(&self, sleeping: bool) -> Result<()>;
    fn cover_enabled(&self) -> bool {
        false
    }
    fn present_cover(&mut self) -> Result<u64> {
        bail!("The resident renderer cannot present a sleep cover")
    }
    fn cover_presented(&self, _: u64) -> Result<bool> {
        bail!("The resident renderer cannot confirm a sleep cover")
    }
    fn hide_cover(&mut self) -> Result<()> {
        Ok(())
    }
    fn restore_image_processing(&mut self) -> Result<()> {
        Ok(())
    }
    fn native_base(&self) -> Option<bool> {
        None
    }
    fn observes_native_output_on_resume(&self) -> bool {
        false
    }
    fn set_native_base(&mut self, _: bool) -> Result<()> {
        bail!("The resident renderer cannot compensate a native output mode")
    }
    fn prepare_native_portrait_resume(
        &self,
        _: crate::platform::NativePortraitCalibration,
    ) -> Result<()> {
        Ok(())
    }
    fn prepare(&mut self) -> Result<()>;
    fn resume(&mut self) -> Result<()>;
}

impl ManagedSleepHost for App {
    fn supported(&self) -> bool {
        self.platform.managed_sleep_supported()
    }

    fn closing(&self) -> bool {
        self.closing.get()
    }

    fn render_state(&self) -> Result<ManagedSleepState> {
        Ok(self.platform.managed_sleep_state()?)
    }

    fn set_sleeping(&self, sleeping: bool) -> Result<()> {
        Ok(self.platform.set_managed_sleep(sleeping)?)
    }

    fn cover_enabled(&self) -> bool {
        self.sleep_cover_enabled()
    }

    fn present_cover(&mut self) -> Result<u64> {
        // The prepared image is already decoded. Returning to the event loop
        // lets it reach the panel before synchronous persistence can begin.
        self.managed_sleep_blocked = true;
        self.show_sleep_screen()?;
        Ok(self.platform.request_sleep_presentation()?)
    }

    fn cover_presented(&self, token: u64) -> Result<bool> {
        Ok(self.platform.sleep_presentation_completed(token)?)
    }

    fn hide_cover(&mut self) -> Result<()> {
        self.hide_sleep_screen()
    }

    fn restore_image_processing(&mut self) -> Result<()> {
        self.restore_image_processing_after_sleep()
    }

    fn native_base(&self) -> Option<bool> {
        self.platform.native_output_inverted()
    }

    fn observes_native_output_on_resume(&self) -> bool {
        self.platform.observes_native_output_on_resume()
    }

    fn set_native_base(&mut self, inverted: bool) -> Result<()> {
        self.synchronize_native_output_base(inverted)
    }
    fn prepare_native_portrait_resume(
        &self,
        observation: crate::platform::NativePortraitCalibration,
    ) -> Result<()> {
        Ok(self.platform.prepare_native_portrait_resume(observation)?)
    }

    fn prepare(&mut self) -> Result<()> {
        self.prepare_resident_sleep()
    }

    fn resume(&mut self) -> Result<()> {
        self.resume_resident_sleep()
    }
}

impl App {
    /// Return true while ordinary UI actions and application ticks must be held.
    /// The launcher's SIGSTOP freezes all threads only after this protocol has
    /// acknowledged durable state and the renderer's input/display release.
    pub fn poll_managed_sleep(
        &mut self,
        suspend_requested: bool,
        resume_requested: bool,
    ) -> Result<bool> {
        let mut controller = std::mem::take(&mut self.managed_sleep);
        let result = controller.poll(self, suspend_requested, resume_requested, Instant::now());
        self.managed_sleep = controller;
        result
    }
}

impl ManagedSleep {
    #[cfg(test)]
    pub(super) fn with_test_context(context: LauncherContext) -> Self {
        Self {
            initialized: true,
            context: Some(context),
            ..Self::default()
        }
    }

    fn poll(
        &mut self,
        host: &mut impl ManagedSleepHost,
        suspend_requested: bool,
        resume_requested: bool,
        now: Instant,
    ) -> Result<bool> {
        let result = self.poll_inner(host, suspend_requested, resume_requested, now);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn poll_inner(
        &mut self,
        host: &mut impl ManagedSleepHost,
        suspend_requested: bool,
        resume_requested: bool,
        now: Instant,
    ) -> Result<bool> {
        if self.failed || self.coordinator.phase() == SleepPhase::Failed {
            bail!("The resident sleep protocol has already failed");
        }
        if host.closing() {
            return Ok(true);
        }
        if !host.supported() {
            ensure!(
                self.coordinator.phase() == SleepPhase::Running,
                "Managed rendering became unavailable during a sleep handoff"
            );
            return Ok(false);
        }
        if !self.initialized {
            self.context = LauncherContext::from_environment()?;
            self.initialized = true;
        }
        let Some(context) = self.context.as_ref() else {
            // A direct or ordinary desktop launch cannot manufacture a trusted
            // supervisor merely by receiving a process signal.
            return Ok(false);
        };
        if context.has_ordinary_exit()? {
            return Ok(true);
        }

        let state = host.render_state()?;
        ensure!(
            state != ManagedSleepState::Terminated,
            "The resident renderer terminated during a sleep handoff"
        );
        if !self.advertised {
            if state != ManagedSleepState::Running {
                return Ok(false);
            }
            context.publish_lifecycle_ready(true)?;
            self.advertised = true;
        }

        let mut immediate_wake = false;
        if resume_requested {
            if let Some(cycle) = self.coordinator.phase().cycle() {
                // Signals are hints. Only the matching private cycle record can
                // authorize display/input acquisition after native dismissal.
                if context
                    .read_wake_request()?
                    .is_some_and(|req| req.cycle == cycle)
                {
                    if matches!(
                        self.coordinator.phase(),
                        SleepPhase::Presenting { .. } | SleepPhase::Suspending { .. }
                    ) {
                        let _ = self.coordinator.request_wake(now);
                    } else if matches!(self.coordinator.phase(), SleepPhase::Suspended { .. }) {
                        immediate_wake = true;
                    }
                }
            }
        }

        match self.coordinator.phase() {
            SleepPhase::Running => {
                ensure!(
                    state == ManagedSleepState::Running,
                    "The renderer changed ownership without a managed sleep request"
                );
                if !suspend_requested {
                    return Ok(false);
                }
                let Some(req) = context.read_sleep_request()? else {
                    return Ok(false);
                };
                if req.cycle <= self.coordinator.last_cycle() {
                    return Ok(false);
                }
                let cycle = req.cycle;
                if host.cover_enabled() && req.allow_cover {
                    let token = host.present_cover()?;
                    let admitted = self.coordinator.begin_suspend(cycle, Some(token), now);
                    debug_assert!(admitted);
                    return Ok(true);
                }
                let admitted = self.coordinator.begin_suspend(cycle, None, now);
                debug_assert!(admitted);
                host.prepare()?;
                host.set_sleeping(true)?;
                Ok(true)
            }
            SleepPhase::Presenting {
                cycle,
                token,
                started,
            } => {
                ensure!(
                    !self.coordinator.check_timeout(now),
                    "The resident renderer did not present the sleep cover in time"
                );
                ensure!(
                    state == ManagedSleepState::Running
                        && context
                            .read_sleep_request()?
                            .is_some_and(|req| req.cycle == cycle && req.allow_cover),
                    "The sleep cover presentation intent is no longer current"
                );
                if host.cover_presented(token)? {
                    crate::diagnostic!(
                        "Sleep cover presented {} ms after application sleep handling began",
                        now.saturating_duration_since(started).as_millis()
                    );
                    // Persistence and worker joins begin only after checked
                    // panel completion. Their original freeze barrier remains.
                    let advanced = self.coordinator.complete_cover(token, started);
                    debug_assert!(advanced);
                    host.prepare()?;
                    host.set_sleeping(true)?;
                }
                Ok(true)
            }
            SleepPhase::Suspending {
                cycle,
                cover_presented,
                ..
            } => {
                ensure!(
                    !self.coordinator.check_timeout(now),
                    "The resident renderer did not release display and input in time"
                );
                match state {
                    ManagedSleepState::Running | ManagedSleepState::Suspending => {}
                    ManagedSleepState::Suspended => {
                        context.acknowledge_managed_sleep(cycle, cover_presented)?;
                        let confirmed = self.coordinator.confirm_suspended();
                        debug_assert!(confirmed);
                    }
                    ManagedSleepState::Resuming | ManagedSleepState::Terminated => {
                        bail!("The renderer could not complete its managed sleep release");
                    }
                }
                Ok(true)
            }
            SleepPhase::Suspended {
                cycle,
                cover_presented,
            } => {
                ensure!(
                    state == ManagedSleepState::Suspended,
                    "The suspended renderer changed ownership without a wake request"
                );
                if self.coordinator.has_pending_wake() || immediate_wake {
                    ensure!(
                        context
                            .read_wake_request()?
                            .is_some_and(|req| req.cycle == cycle),
                        "The resident wake request is no longer current"
                    );
                    let snapshot = context.managed_wake_snapshot(cycle)?;
                    let native_base = snapshot.as_ref().and_then(|snap| match snap.epdc {
                        kindle_hw::SnapshotEpdc::Y8 => Some(false),
                        kindle_hw::SnapshotEpdc::Y8Inv => Some(true),
                        kindle_hw::SnapshotEpdc::None | kindle_hw::SnapshotEpdc::Framebuffer => None,
                    });
                    // A self-observing backend reads the fresh kernel base as
                    // it resumes. Present launcher records remain validated.
                    ensure!(
                        host.native_base().is_none()
                            || host.observes_native_output_on_resume()
                            || native_base.is_some(),
                        "The native output mode is unavailable for the current wake cycle"
                    );
                    if let Some(inverted) = native_base {
                        // Observe the confirmed native base and reapply the app
                        // preference before the full frame and input restore.
                        host.set_native_base(inverted)?;
                    }
                    if let Some(snap) = snapshot.as_ref() {
                        let direction = match snap.portrait {
                            kindle_hw::SnapshotPortrait::Direction(
                                kindle_hw::NativePortraitOrientation::Up,
                            ) => Some(crate::platform::NativePortraitDirection::Up),
                            kindle_hw::SnapshotPortrait::Direction(
                                kindle_hw::NativePortraitOrientation::Down,
                            ) => Some(crate::platform::NativePortraitDirection::Down),
                            _ => None,
                        };
                        if let Some(direction) = direction
                            && snap.fb_rotate <= 3
                        {
                            host.prepare_native_portrait_resume(
                                crate::platform::NativePortraitCalibration {
                                    direction,
                                    framebuffer_rotation: snap.fb_rotate,
                                },
                            )?;
                        }
                    }
                    if cover_presented {
                        // The backend renders updated Slint state before its
                        // first full wake refresh, so that frame is the Reader.
                        host.hide_cover()?;
                    } else {
                        host.restore_image_processing()?;
                    }
                    host.set_sleeping(false)?;
                    let resuming = self.coordinator.request_wake(now);
                    debug_assert!(resuming);
                }
                Ok(true)
            }
            SleepPhase::Resuming { cycle, .. } => {
                ensure!(
                    !self.coordinator.check_timeout(now),
                    "The resident renderer did not restore display and input in time"
                );
                match state {
                    ManagedSleepState::Suspended | ManagedSleepState::Resuming => Ok(true),
                    ManagedSleepState::Running => {
                        ensure!(
                            context
                                .read_wake_request()?
                                .is_some_and(|req| req.cycle == cycle)
                                && !context.has_ordinary_exit()?,
                            "The resident wake request changed before completion"
                        );
                        host.resume()?;
                        context.write_wake_ack(cycle, true)?;
                        let resumed = self.coordinator.confirm_resumed();
                        debug_assert!(resumed);
                        Ok(false)
                    }
                    ManagedSleepState::Suspending | ManagedSleepState::Terminated => {
                        bail!("The renderer could not complete its managed wake restoration")
                    }
                }
            }
            SleepPhase::Failed => unreachable!("A failed protocol is rejected before polling"),
        }
    }
}

#[cfg(test)]
#[path = "managed_sleep_tests.rs"]
mod tests;
