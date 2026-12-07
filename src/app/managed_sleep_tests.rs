use super::*;
use crate::platform::NativePortraitCalibration;
use std::cell::{Cell, RefCell};
use std::path::Path;

struct FakeHost {
    supported: bool,
    closing: bool,
    state: Cell<ManagedSleepState>,
    cover_enabled: bool,
    cover_tokens: u64,
    presented_token: Option<u64>,
    cover_visible: bool,
    fail_present_cover: bool,
    fail_hide_cover: bool,
    fail_prepare: bool,
    fail_resume: bool,
    native_base: Option<bool>,
    observes_native_output_on_resume: bool,
    fail_set_native_base: bool,
    events: RefCell<Vec<String>>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            supported: true,
            closing: false,
            state: Cell::new(ManagedSleepState::Running),
            cover_enabled: false,
            cover_tokens: 0,
            presented_token: None,
            cover_visible: false,
            fail_present_cover: false,
            fail_hide_cover: false,
            fail_prepare: false,
            fail_resume: false,
            native_base: None,
            observes_native_output_on_resume: false,
            fail_set_native_base: false,
            events: RefCell::new(Vec::new()),
        }
    }
}

impl ManagedSleepHost for FakeHost {
    fn supported(&self) -> bool {
        self.supported
    }

    fn closing(&self) -> bool {
        self.closing
    }

    fn render_state(&self) -> Result<ManagedSleepState> {
        Ok(self.state.get())
    }

    fn set_sleeping(&self, sleeping: bool) -> Result<()> {
        self.events.borrow_mut().push(if sleeping {
            "sleep:true".into()
        } else {
            "sleep:false".into()
        });
        self.state.set(if sleeping {
            ManagedSleepState::Suspending
        } else {
            ManagedSleepState::Resuming
        });
        Ok(())
    }

    fn cover_enabled(&self) -> bool {
        self.cover_enabled
    }

    fn present_cover(&mut self) -> Result<u64> {
        if self.fail_present_cover {
            bail!("fixture cover presentation failed");
        }
        self.cover_tokens += 1;
        self.cover_visible = true;
        self.events
            .borrow_mut()
            .push(format!("present-cover:{}", self.cover_tokens));
        Ok(self.cover_tokens)
    }

    fn cover_presented(&self, token: u64) -> Result<bool> {
        Ok(self.presented_token == Some(token))
    }

    fn hide_cover(&mut self) -> Result<()> {
        if self.fail_hide_cover {
            bail!("fixture cover hide failed");
        }
        self.cover_visible = false;
        self.events.borrow_mut().push("hide-cover".into());
        Ok(())
    }

    fn native_base(&self) -> Option<bool> {
        self.native_base
    }

    fn observes_native_output_on_resume(&self) -> bool {
        self.observes_native_output_on_resume
    }

    fn set_native_base(&mut self, inverted: bool) -> Result<()> {
        if self.fail_set_native_base {
            bail!("fixture native base update failed");
        }
        self.native_base = Some(inverted);
        self.events
            .borrow_mut()
            .push(format!("native-base:{inverted}"));
        Ok(())
    }

    fn prepare(&mut self) -> Result<()> {
        self.events.borrow_mut().push("prepare".into());
        if self.fail_prepare {
            bail!("fixture prepare failed");
        }
        Ok(())
    }

    fn prepare_native_portrait_resume(
        &self,
        calibration: NativePortraitCalibration,
    ) -> Result<()> {
        self.events.borrow_mut().push(format!(
            "portrait:{:?}:{}",
            calibration.direction, calibration.framebuffer_rotation
        ));
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        self.events.borrow_mut().push("resume".into());
        if self.fail_resume {
            bail!("fixture resume failed");
        }
        Ok(())
    }
}

struct Fixture {
    directory: tempfile::TempDir,
    sleep: ManagedSleep,
    host: FakeHost,
    now: Instant,
}

impl Fixture {
    fn new() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let context = LauncherContext::managed_test_context(directory.path().to_path_buf())?;
        Ok(Self {
            directory,
            sleep: ManagedSleep::with_test_context(context),
            host: FakeHost::default(),
            now: Instant::now(),
        })
    }

    fn context(&self) -> &LauncherContext {
        self.sleep.context.as_ref().expect("test context")
    }

    fn poll(&mut self, sleep: bool, wake: bool) -> Result<bool> {
        self.sleep.poll(&mut self.host, sleep, wake, self.now)
    }

    fn request_sleep(&mut self, cycle: u64, allow_cover: bool) -> Result<()> {
        for name in [
            kindle_hw::supervisor_protocol::REC_SLEEP_ACK,
            kindle_hw::supervisor_protocol::REC_WAKE_REQUEST,
            kindle_hw::supervisor_protocol::REC_WAKE_ACK,
            kindle_hw::supervisor_protocol::REC_WAKE_SNAPSHOT,
        ] {
            let path = self.path(name);
            if path.exists() {
                std::fs::remove_file(path)?;
            }
        }
        self.context().write_test_sleep_request(cycle, allow_cover)
    }

    fn sleep(&mut self, cycle: u64) -> Result<()> {
        self.request_sleep(cycle, false)?;
        assert!(self.poll(true, false)?);
        assert!(self.context().read_test_sleep_ack()?.is_none());
        self.host.state.set(ManagedSleepState::Suspended);
        assert!(self.poll(false, false)?);
        let ack = self.context().read_test_sleep_ack()?.expect("sleep ack");
        assert_eq!(ack.cycle, cycle);
        assert!(!ack.cover_presented);
        assert!(ack.ok);
        Ok(())
    }

    fn request_wake(&mut self, cycle: u64) -> Result<()> {
        self.context().write_test_wake_request(cycle)
    }

    fn wake(&mut self, cycle: u64) -> Result<()> {
        self.request_wake(cycle)?;
        assert!(self.poll(false, true)?);
        assert!(self.context().read_test_wake_ack()?.is_none());
        self.host.state.set(ManagedSleepState::Running);
        assert!(!self.poll(false, false)?);
        let ack = self.context().read_test_wake_ack()?.expect("wake ack");
        assert_eq!(ack.cycle, cycle);
        assert!(ack.ok);
        Ok(())
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.directory.path().join(name)
    }
}

fn write_private(path: &Path, value: &str) -> Result<()> {
    std::fs::write(path, value)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[test]
fn cover_reaches_the_panel_before_persistence_and_closes_before_the_first_wake_frame() -> Result<()>
{
    let mut fixture = Fixture::new()?;
    fixture.host.cover_enabled = true;
    assert!(!fixture.poll(false, false)?);
    assert!(fixture.context().has_lifecycle_ready()?);

    fixture.request_sleep(1, true)?;
    assert!(fixture.poll(true, false)?);
    assert!(fixture.host.cover_visible);
    assert!(fixture.context().read_test_sleep_ack()?.is_none());
    assert_eq!(*fixture.host.events.borrow(), vec!["present-cover:1"]);

    // Persistence must wait until cover_presented(token) returns true.
    assert!(fixture.poll(false, false)?);
    assert_eq!(*fixture.host.events.borrow(), vec!["present-cover:1"]);

    fixture.host.presented_token = Some(1);
    assert!(fixture.poll(false, false)?);
    assert_eq!(
        *fixture.host.events.borrow(),
        vec!["present-cover:1", "prepare", "sleep:true"]
    );
    assert!(fixture.context().read_test_sleep_ack()?.is_none());

    fixture.host.state.set(ManagedSleepState::Suspended);
    assert!(fixture.poll(false, false)?);
    let ack = fixture.context().read_test_sleep_ack()?.expect("sleep ack");
    assert_eq!(ack.cycle, 1);
    assert!(ack.cover_presented);
    assert!(ack.ok);

    fixture.request_wake(1)?;
    assert!(fixture.poll(false, true)?);
    assert!(!fixture.host.cover_visible);
    assert_eq!(
        *fixture.host.events.borrow(),
        vec![
            "present-cover:1",
            "prepare",
            "sleep:true",
            "hide-cover",
            "sleep:false"
        ]
    );
    fixture.host.state.set(ManagedSleepState::Running);
    assert!(!fixture.poll(false, false)?);
    let wake_ack = fixture.context().read_test_wake_ack()?.expect("wake ack");
    assert_eq!(wake_ack.cycle, 1);
    assert!(wake_ack.ok);
    Ok(())
}

#[test]
fn disabled_cover_uses_stock_sleep_protocol() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.host.cover_enabled = false;
    assert!(!fixture.poll(false, false)?);
    fixture.request_sleep(1, true)?;
    assert!(fixture.poll(true, false)?);
    assert!(!fixture.host.cover_visible);
    fixture.host.state.set(ManagedSleepState::Suspended);
    assert!(fixture.poll(false, false)?);
    let ack = fixture.context().read_test_sleep_ack()?.expect("sleep ack");
    assert_eq!(ack.cycle, 1);
    assert!(!ack.cover_presented);
    assert!(ack.ok);
    Ok(())
}

#[test]
fn a_failed_or_timed_out_presentation_never_saves_or_acknowledges_sleep() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.host.cover_enabled = true;
    fixture.host.fail_present_cover = true;
    fixture.request_sleep(1, true)?;
    assert!(fixture.poll(true, false).is_err());
    assert!(fixture.context().read_test_sleep_ack()?.is_none());

    let mut fixture = Fixture::new()?;
    fixture.host.cover_enabled = true;
    fixture.request_sleep(1, true)?;
    assert!(fixture.poll(true, false)?);
    fixture.now += PRESENTATION_TIMEOUT;
    assert!(fixture.poll(false, false).is_err());
    assert!(fixture.context().read_test_sleep_ack()?.is_none());
    Ok(())
}

#[test]
fn replaced_cover_intent_cannot_turn_a_late_frame_into_a_sleep_acknowledgement() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.host.cover_enabled = true;
    fixture.request_sleep(1, true)?;
    assert!(fixture.poll(true, false)?);
    fixture.request_sleep(2, true)?;
    fixture.host.presented_token = Some(1);
    assert!(fixture.poll(false, false).is_err());
    assert!(fixture.context().read_test_sleep_ack()?.is_none());
    Ok(())
}

#[test]
fn a_cover_that_cannot_close_must_not_release_the_wake_frame_gate() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.host.cover_enabled = true;
    fixture.host.fail_hide_cover = true;
    fixture.request_sleep(1, true)?;
    assert!(fixture.poll(true, false)?);
    fixture.host.presented_token = Some(1);
    assert!(fixture.poll(false, false)?);
    fixture.host.state.set(ManagedSleepState::Suspended);
    assert!(fixture.poll(false, false)?);
    fixture.request_wake(1)?;
    assert!(fixture.poll(false, true).is_err());
    assert_eq!(fixture.host.state.get(), ManagedSleepState::Suspended);
    assert!(fixture.context().read_test_wake_ack()?.is_none());
    Ok(())
}

#[test]
fn two_resident_cycles_require_renderer_release_and_restore_before_their_acknowledgements()
-> Result<()> {
    let mut fixture = Fixture::new()?;
    assert!(!fixture.poll(false, false)?);
    assert!(fixture.context().has_lifecycle_ready()?);
    fixture.sleep(1)?;
    fixture.wake(1)?;
    fixture.sleep(2)?;
    fixture.wake(2)?;
    assert_eq!(
        *fixture.host.events.borrow(),
        vec![
            "prepare",
            "sleep:true",
            "sleep:false",
            "resume",
            "prepare",
            "sleep:true",
            "sleep:false",
            "resume",
        ]
    );
    Ok(())
}

#[test]
fn foreign_or_malformed_cycle_requests_cannot_prepare_or_acknowledge_sleep() -> Result<()> {
    let mut fixture = Fixture::new()?;
    assert!(!fixture.poll(false, false)?);
    for bad in [
        "7 ffffffffffffffffffffffffffffffff 1 0\n",
        "8 0123456789abcdef0123456789abcdef 1 0\n",
        "7 0123456789abcdef0123456789abcdef 0 0\n",
        "not-a-record\n",
    ] {
        write_private(&fixture.path(kindle_hw::supervisor_protocol::REC_SLEEP_REQUEST), bad)?;
        assert!(!fixture.poll(true, false)?);
        assert!(fixture.host.events.borrow().is_empty());
        assert!(fixture.context().read_test_sleep_ack()?.is_none());
    }
    Ok(())
}

#[test]
fn unsupported_unmanaged_and_explicit_exit_paths_never_advertise_or_acknowledge_sleep() -> Result<()>
{
    let mut fixture = Fixture::new()?;
    fixture.host.supported = false;
    assert!(!fixture.poll(true, false)?);
    assert!(!fixture.context().has_lifecycle_ready()?);

    let mut fixture = Fixture::new()?;
    fixture.context().mark_explicit_exit()?;
    fixture.request_sleep(1, false)?;
    assert!(fixture.poll(true, false)?);
    assert!(fixture.host.events.borrow().is_empty());
    assert!(fixture.context().read_test_sleep_ack()?.is_none());
    Ok(())
}

#[test]
fn preparation_failure_and_suspend_wake_deadlines_fail_closed() -> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.host.fail_prepare = true;
    fixture.request_sleep(1, false)?;
    assert!(fixture.poll(true, false).is_err());
    assert!(fixture.context().read_test_sleep_ack()?.is_none());

    let mut fixture = Fixture::new()?;
    fixture.request_sleep(1, false)?;
    assert!(fixture.poll(true, false)?);
    fixture.now += SUSPEND_TIMEOUT;
    assert!(fixture.poll(false, false).is_err());
    assert!(fixture.context().read_test_sleep_ack()?.is_none());

    let mut fixture = Fixture::new()?;
    fixture.sleep(1)?;
    fixture.request_wake(1)?;
    assert!(fixture.poll(false, true)?);
    fixture.now += RESUME_TIMEOUT;
    assert!(fixture.poll(false, false).is_err());
    assert!(fixture.context().read_test_wake_ack()?.is_none());
    Ok(())
}

#[test]
fn native_output_snapshot_and_portrait_calibration_are_applied_before_framebuffer_resume()
-> Result<()> {
    let mut fixture = Fixture::new()?;
    fixture.host.native_base = Some(false);
    fixture.sleep(1)?;
    fixture.request_wake(1)?;
    fixture
        .context()
        .write_test_wake_snapshot(1, "Y8INV", "D", 2)?;
    assert!(fixture.poll(false, true)?);
    assert_eq!(fixture.host.native_base, Some(true));
    assert_eq!(
        *fixture.host.events.borrow(),
        vec![
            "prepare",
            "sleep:true",
            "native-base:true",
            "portrait:Down:2",
            "sleep:false",
        ]
    );
    fixture.host.state.set(ManagedSleepState::Running);
    assert!(!fixture.poll(false, false)?);
    assert!(fixture.context().read_test_wake_ack()?.is_some());
    Ok(())
}

#[test]
fn snapshot_reliant_renderer_requires_native_output_while_self_observing_can_skip_it() -> Result<()>
{
    let mut fixture = Fixture::new()?;
    fixture.host.native_base = Some(false);
    fixture.host.observes_native_output_on_resume = false;
    fixture.sleep(1)?;
    fixture.request_wake(1)?;
    assert!(fixture.poll(false, true).is_err());
    assert!(fixture.context().read_test_wake_ack()?.is_none());

    let mut fixture = Fixture::new()?;
    fixture.host.native_base = Some(false);
    fixture.host.observes_native_output_on_resume = true;
    fixture.sleep(1)?;
    fixture.wake(1)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_symlinked_cycle_record_is_rejected_without_touching_its_target() -> Result<()> {
    use std::os::unix::fs::symlink;

    let mut fixture = Fixture::new()?;
    let outside = tempfile::tempdir()?;
    let target = outside.path().join("outside-target");
    std::fs::write(&target, "7 0123456789abcdef0123456789abcdef 1 0\n")?;
    symlink(&target, fixture.path(kindle_hw::supervisor_protocol::REC_SLEEP_REQUEST))?;
    assert!(fixture.poll(true, false).is_err());
    assert!(fixture.context().read_test_sleep_ack()?.is_none());
    Ok(())
}
