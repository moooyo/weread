//! Read startup display compensation and display-ready barrier state from the
//! unified `kindle_hw::SupervisorContext`.

#[cfg(target_os = "linux")]
use super::{NativePortraitCalibration, NativePortraitDirection};

#[cfg(target_os = "linux")]
pub(crate) fn calibration_from_snapshot(
    portrait: kindle_hw::SnapshotPortrait,
    fb_rotate: u32,
) -> Option<NativePortraitCalibration> {
    let direction = match portrait {
        kindle_hw::SnapshotPortrait::Direction(kindle_hw::NativePortraitOrientation::Up) => {
            NativePortraitDirection::Up
        }
        kindle_hw::SnapshotPortrait::Direction(kindle_hw::NativePortraitOrientation::Down) => {
            NativePortraitDirection::Down
        }
        kindle_hw::SnapshotPortrait::None
        | kindle_hw::SnapshotPortrait::Fixed
        | kindle_hw::SnapshotPortrait::Calibrated => return None,
    };
    (fb_rotate <= 3).then_some(NativePortraitCalibration {
        direction,
        framebuffer_rotation: fb_rotate,
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn inverted_from_epdc(epdc: kindle_hw::SnapshotEpdc) -> Option<bool> {
    match epdc {
        kindle_hw::SnapshotEpdc::Y8 => Some(false),
        kindle_hw::SnapshotEpdc::Y8Inv => Some(true),
        kindle_hw::SnapshotEpdc::None | kindle_hw::SnapshotEpdc::Framebuffer => None,
    }
}

#[cfg(target_os = "linux")]
pub(super) fn startup_native_portrait_calibration() -> Option<NativePortraitCalibration> {
    let ctx = kindle_hw::SupervisorContext::from_env().ok().flatten()?;
    let snap = ctx.read_native_snapshot().ok().flatten()?;
    calibration_from_snapshot(snap.portrait, snap.fb_rotate)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn startup_native_portrait_calibration() -> Option<super::NativePortraitCalibration> {
    None
}

#[cfg(all(feature = "kindle", target_os = "linux"))]
pub(super) fn startup_native_output_inverted() -> Option<bool> {
    let ctx = kindle_hw::SupervisorContext::from_env().ok().flatten()?;
    let snap = ctx.read_native_snapshot().ok().flatten()?;
    inverted_from_epdc(snap.epdc)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn startup_native_output_inverted() -> Option<bool> {
    None
}

#[cfg(target_os = "linux")]
pub(super) fn wait_for_startup_display_ready(
    stop_requested: &std::sync::atomic::AtomicBool,
) -> bool {
    let Ok(Some(ctx)) = kindle_hw::SupervisorContext::from_env() else {
        return false;
    };
    wait_for_display_ready_with_context(&ctx, stop_requested, std::time::Duration::from_secs(15))
}

#[cfg(target_os = "linux")]
fn wait_for_display_ready_with_context(
    ctx: &kindle_hw::SupervisorContext,
    stop_requested: &std::sync::atomic::AtomicBool,
    timeout: std::time::Duration,
) -> bool {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + timeout;
    loop {
        if stop_requested.load(Ordering::Acquire) || kindle_hw::SignalBridge::peek_pending().terminate
        {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return ctx.wait_for_display_ready(Duration::ZERO).unwrap_or(false);
        }
        let slice = remaining.min(Duration::from_millis(50));
        match ctx.wait_for_display_ready(slice) {
            Ok(true) => return true,
            Ok(false) => continue,
            Err(_) => return false,
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn wait_for_startup_display_ready(
    _stop_requested: &std::sync::atomic::AtomicBool,
) -> bool {
    true
}

#[cfg(target_os = "linux")]
pub(super) fn owns_ordinary_first_generation() -> bool {
    kindle_hw::SupervisorContext::from_env()
        .ok()
        .flatten()
        .is_some_and(|ctx| ctx.generation() == 1 && ctx.mode() == kindle_hw::LaunchMode::Normal)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use kindle_hw::supervisor_protocol as sup;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    const NONCE: &str = "0123456789abcdef0123456789abcdef";

    fn write_private(path: &std::path::Path, content: &str) {
        std::fs::write(path, content).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn make_context(dir: &std::path::Path) -> kindle_hw::SupervisorContext {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        write_private(&dir.join(sup::REC_PID), &format!("{}\n", std::process::id()));
        write_private(&dir.join(sup::REC_NONCE), &format!("{NONCE}\n"));
        write_private(&dir.join(sup::REC_GENERATION), &format!("1 {NONCE}\n"));
        kindle_hw::SupervisorContext::open(
            dir,
            1,
            NONCE,
            kindle_hw::LaunchMode::Normal,
            true,
            false,
        )
        .unwrap()
    }

    #[test]
    fn snapshot_mapping_handles_epdc_and_portrait_calibration() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_context(dir.path());
        write_private(
            &dir.path().join(sup::REC_NATIVE_SNAPSHOT),
            &format!("1 {NONCE} Y8INV D 2\n"),
        );
        let snap = ctx.read_native_snapshot().unwrap().expect("snapshot");
        assert_eq!(inverted_from_epdc(snap.epdc), Some(true));
        assert_eq!(
            calibration_from_snapshot(snap.portrait, snap.fb_rotate),
            Some(NativePortraitCalibration {
                direction: NativePortraitDirection::Down,
                framebuffer_rotation: 2,
            })
        );

        write_private(
            &dir.path().join(sup::REC_NATIVE_SNAPSHOT),
            &format!("1 {NONCE} Y8 FIXED 0\n"),
        );
        let snap = ctx.read_native_snapshot().unwrap().expect("snapshot");
        assert_eq!(inverted_from_epdc(snap.epdc), Some(false));
        assert_eq!(calibration_from_snapshot(snap.portrait, snap.fb_rotate), None);
    }

    #[test]
    fn display_ready_barrier_observes_grant_and_stop_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_context(dir.path());
        let stop = AtomicBool::new(true);
        assert!(!wait_for_display_ready_with_context(
            &ctx,
            &stop,
            Duration::from_millis(200),
        ));

        let stop = AtomicBool::new(false);
        write_private(
            &dir.path().join(sup::REC_DISPLAY_READY),
            &format!("1 {NONCE}\n"),
        );
        assert!(wait_for_display_ready_with_context(
            &ctx,
            &stop,
            Duration::from_millis(200),
        ));
    }
}
