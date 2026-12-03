//! Slint platform backend for Kindles.
//!
//! # Usage
//!
//! ```no_run
//! slint::include_modules!();
//!
//! static DEFAULT_FONT: &[u8] = include_bytes!("../ui/MyFont.ttf");
//! static SERIF_FONT: &[u8] = include_bytes!("../ui/MySerif.ttf");
//!
//! fn main() {
//!     let backend = slint_backend_kindle::install(DEFAULT_FONT)
//!         .expect("failed to install Kindle backend");
//!     let app = AppWindow::new().expect("failed to create window");
//!     backend.register_font_from_memory(SERIF_FONT).expect("failed to register font");
//!     app.run().expect("event loop error");
//! }
//! ```

mod clipboard;
mod dithering;
mod framebuffer;
mod gyro;
mod input_discovery;
mod managed_sleep;
mod orientation;
mod platform;
mod power;
mod refresh;
mod render_control;
mod sleep_presentation;
mod splash;
mod startup_timing;
mod touch;
mod wakeup;

pub use dithering::RawImageRegion;
pub use managed_sleep::ManagedSleepState;
pub use orientation::{NativeOrientationError, NativeOrientationHandle, NativePortraitOrientation};
pub use refresh::{
    PhysicalRect, RefreshArea, RefreshError, RefreshHandle, RefreshRequest, RefreshWaveform,
};
pub use platform::render_offscreen_window_to_gray;
pub use render_control::{
    FrameRenderSpec, NightModeConfig, PreRenderedGrayFrame, RenderError, RenderHandle,
    convert_rgb_scanline_to_gray,
};
pub use splash::{
    StartupFramebuffer, StartupHandoff, StartupImage, StartupImages, StartupPortraitSensor,
    StartupSplash,
};
pub use startup_timing::{STARTUP_DRAW_TRACE_POLICY, mark as record_startup_stage};

use platform::KindlePlatform;
use slint::platform::WindowAdapter;
use slint::platform::software_renderer::MinimalSoftwareWindow;
use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub enum StartupFrameReadiness {
    Waiting,
    Cancelled,
    Ready,
}

pub trait StartupFrameObserver {
    fn prepare(&mut self) -> StartupFrameReadiness;
    fn confirm_draw(&self) -> bool;
    fn submitted(self: Box<Self>);
}

#[derive(Default)]
struct UiCallbacks {
    wake: Option<Box<dyn FnMut()>>,
    startup_frame: Option<Box<dyn StartupFrameObserver>>,
    first_frame_completed: Option<Box<dyn FnOnce()>>,
    fast_frame_presented: Option<Box<dyn FnMut(bool)>>,
    frame_presented: Option<Box<dyn FnMut()>>,
}

/// How often to wake from suspend-to-RAM and how long to stay awake afterwards.
///
/// Pass to [`KindleBackend::set_wake_schedule`] to opt in. Without it, the
/// backend never suspends the SoC — the event loop just blocks in `poll(2)`,
/// which is fine for plugged-in use but burns battery.
///
/// Touch activity during the awake window resets `stay_awake`, exactly like
/// the device's normal idle timer.
#[derive(Debug, Clone, Copy)]
pub struct WakeSchedule {
    /// Time between scheduled wakes from suspend.
    pub wake_interval: Duration,
    /// How long to stay awake after a wake or the last touch.
    pub stay_awake: Duration,
}

/// Typestate markers
pub struct NoSchedule;
pub struct Scheduled;

/// Returned by [`install`]. Use it to add more fonts and configure power.
///
/// A new backend is [`NoSchedule`]. Calling
/// [`set_wake_schedule`](KindleBackend::set_wake_schedule) turns it into a
/// [`Scheduled`] one, and only that form has
/// [`on_wake`](KindleBackend::on_wake) — so you can't set a wake callback
/// without first setting up a wake schedule.
pub struct KindleBackend<State = NoSchedule> {
    window: Rc<MinimalSoftwareWindow>,
    wake_schedule: Arc<Mutex<Option<WakeSchedule>>>,
    callbacks: Rc<RefCell<UiCallbacks>>,
    black_and_white: Arc<AtomicBool>,
    rotation: Arc<AtomicU32>,
    refresh_handle: RefreshHandle,
    render_handle: RenderHandle,
    native_orientation_handle: NativeOrientationHandle,
    startup_framebuffer: Arc<Mutex<Option<framebuffer::Framebuffer>>>,
    startup_portrait_sensor: Arc<Mutex<Option<gyro::GyroObserver>>>,
    _state: PhantomData<State>,
}

impl<State> KindleBackend<State> {
    pub fn observe_startup_frame(&self, observer: impl StartupFrameObserver + 'static) {
        self.callbacks.borrow_mut().startup_frame = Some(Box::new(observer));
    }

    /// Run a one-shot callback immediately after the initial application frame
    /// has been rendered and presented to the panel.
    pub fn on_first_frame_completed(&self, callback: impl FnOnce() + 'static) {
        self.callbacks.borrow_mut().first_frame_completed = Some(Box::new(callback));
    }

    /// Run a callback immediately after a queued pre-rendered grayscale frame
    /// is either presented to the EPDC (`true`) or rejected due to a concurrent
    /// mode/geometry change (`false`, before Slint falls back to rendering).
    pub fn on_fast_frame_presented(&self, callback: impl FnMut(bool) + 'static) {
        self.callbacks.borrow_mut().fast_frame_presented = Some(Box::new(callback));
    }

    /// Run a callback immediately after a normal Slint-rendered frame submits
    /// its refresh update to the EPDC, so deferred work (such as persisting
    /// reading position or pre-rendering the next page) overlaps with the
    /// physical panel refresh window.
    pub fn on_frame_presented(&self, callback: impl FnMut() + 'static) {
        self.callbacks.borrow_mut().frame_presented = Some(Box::new(callback));
    }

    /// Hand off startup resources (opened framebuffer and verified portrait
    /// sensor descriptor) for one-shot reuse when the event loop starts.
    pub fn attach_startup_handoff(&self, handoff: StartupHandoff) {
        if let Some(framebuffer) = handoff.framebuffer
            && let Ok(mut slot) = self.startup_framebuffer.lock()
        {
            *slot = Some(framebuffer.0);
        }
        if let Some(sensor) = handoff.portrait_sensor
            && let Ok(mut slot) = self.startup_portrait_sensor.lock()
        {
            *slot = Some(sensor.0);
        }
    }

    /// Queue display requests for execution after the current frame is drawn.
    pub fn refresh_handle(&self) -> RefreshHandle {
        self.refresh_handle.clone()
    }

    /// Control renderer-owned night appearance without changing system preferences.
    pub fn render_handle(&self) -> RenderHandle {
        self.render_handle.clone()
    }

    /// Supply the native owner's same-launch portrait calibration before I/O.
    pub fn native_orientation_handle(&self) -> NativeOrientationHandle {
        self.native_orientation_handle.clone()
    }

    /// Add an extra font (TTF/OTF) from bytes.
    ///
    /// Call this **after** you've created your window (e.g. `AppWindow::new()`).
    /// Fonts can't be added before then because Slint hasn't set up its font
    /// system yet.
    pub fn register_font_from_memory(
        &self,
        data: &'static [u8],
    ) -> Result<(), slint::PlatformError> {
        self.window
            .renderer()
            .register_font_from_memory(data)
            .map_err(|e| slint::PlatformError::Other(format!("{e}")))
    }

    /// Render in **pure black and white** (bilevel) mode: force every pixel to
    /// pure black or white, with no grey levels at all. Useful on devices where
    /// greyscale rendering causes a flicker through black to be displayed.
    ///
    /// Off by default. A change takes effect on the next render, so set it
    /// before your first window draw, toggling it later only affects pixels
    /// redrawn after that.
    pub fn set_black_and_white(&self, enabled: bool) {
        self.black_and_white.store(enabled, Ordering::Relaxed);
    }

    /// Rotate the UI by 0, 90, 180 or 270 degrees relative to the starting orientation.
    pub fn set_rotation(&self, degrees: u32) {
        assert!(
            degrees.is_multiple_of(90),
            "rotation must be a multiple of 90 degrees, got {degrees}"
        );
        self.rotation.store(degrees % 360, Ordering::Relaxed);
    }

    /// Switch state, keeping the same internals.
    fn into_state<Next>(self) -> KindleBackend<Next> {
        KindleBackend {
            window: self.window,
            wake_schedule: self.wake_schedule,
            callbacks: self.callbacks,
            black_and_white: self.black_and_white,
            rotation: self.rotation,
            refresh_handle: self.refresh_handle,
            render_handle: self.render_handle,
            native_orientation_handle: self.native_orientation_handle,
            startup_framebuffer: self.startup_framebuffer,
            startup_portrait_sensor: self.startup_portrait_sensor,
            _state: PhantomData,
        }
    }
}

impl KindleBackend<NoSchedule> {
    /// Turn on the wake-from-suspend cycle.
    ///
    /// The device sleeps once your app has been idle for `stay_awake`, then
    /// wakes every `wake_interval` (or earlier, e.g. on a button press) so it
    /// can refresh.
    ///
    /// Returns a [`Scheduled`] backend that lets you set
    /// [`on_wake`](KindleBackend::on_wake).
    pub fn set_wake_schedule(self, schedule: WakeSchedule) -> KindleBackend<Scheduled> {
        *self.wake_schedule.lock().expect("wake schedule poisoned") = Some(schedule);
        self.into_state()
    }
}

impl KindleBackend<Scheduled> {
    /// Change the wake schedule.
    ///
    /// The new schedule takes effect the next time the device is awake (it
    /// can't be reached while asleep).
    pub fn set_wake_schedule(&self, schedule: WakeSchedule) {
        *self.wake_schedule.lock().expect("wake schedule poisoned") = Some(schedule);
    }

    /// Turn the wake cycle back off.
    ///
    /// Forgets the [`on_wake`](KindleBackend::on_wake) callback, since it can't
    /// fire anymore. Takes effect the next time the device is awake.
    pub fn clear_wake_schedule(self) -> KindleBackend<NoSchedule> {
        *self.wake_schedule.lock().expect("wake schedule poisoned") = None;
        self.callbacks.borrow_mut().wake = None;
        self.into_state()
    }

    /// Run `callback` once each time the device wakes from a scheduled suspend.
    ///
    /// Fires on the event-loop (UI) thread, after resume but before the next
    /// render. The right place to refresh state that should be current when
    /// the screen redraws after waking up, like polling an HTTP API, reading a sensor, etc.
    /// Don't rely on a `slint::Timer` to align with `wake_interval`; Slint timers
    /// run on their own schedule and may fire before or after the wake.
    ///
    /// Replaces any previously-set callback. Not invoked on the initial start of the app.
    pub fn on_wake<F: FnMut() + 'static>(&self, callback: F) {
        self.callbacks.borrow_mut().wake = Some(Box::new(callback));
    }
}

/// Set up the Kindle backend and use `font_data` as the default font.
///
/// You **must** pass a font. The Kindle doesn't ship any usable system fonts,
/// so without one Slint will crash the first time it tries to draw text.
/// Slint registers the static bytes directly as its primary font.
///
/// Call this once at startup, before creating any windows. Use the returned
/// [`KindleBackend`] to add more fonts later.
///
/// # Errors
///
/// Fails if the platform cannot be initialized or Slint already has a platform set up.
pub fn install(font_data: &'static [u8]) -> Result<KindleBackend, slint::PlatformError> {
    let wake_schedule = Arc::new(Mutex::new(None));
    let callbacks = Rc::new(RefCell::new(UiCallbacks::default()));
    let black_and_white = Arc::new(AtomicBool::new(false));
    let rotation = Arc::new(AtomicU32::new(0));
    let platform = KindlePlatform::new(
        wake_schedule.clone(),
        callbacks.clone(),
        black_and_white.clone(),
        rotation.clone(),
    )
    .map_err(|e| slint::PlatformError::Other(format!("failed to init Kindle platform: {e}")))?
    .with_default_font(font_data);
    let window = platform.window.clone();
    let refresh_handle = platform.refresh_handle();
    let render_handle = platform.render_handle();
    let native_orientation_handle = platform.native_orientation_handle();
    let startup_framebuffer = platform.startup_framebuffer_slot();
    let startup_portrait_sensor = platform.startup_portrait_sensor_slot();
    slint::platform::set_platform(Box::new(platform))
        .map_err(|e| slint::PlatformError::Other(format!("{e}")))?;
    Ok(KindleBackend {
        window,
        wake_schedule,
        callbacks,
        black_and_white,
        rotation,
        refresh_handle,
        render_handle,
        native_orientation_handle,
        startup_framebuffer,
        startup_portrait_sensor,
        _state: PhantomData,
    })
}

/// Read only the framebuffer rotation and dedicated sensor identity for a
/// protected launcher calibration. No pixels, grabs or event streams are used.
pub fn probe_native_portrait_framebuffer() -> std::io::Result<(bool, u32)> {
    let automatic = gyro::has_trusted_portrait_sensor()?;
    Ok((automatic, framebuffer::probe_framebuffer_rotation()?))
}

/// Read current direction metadata from the unique trusted portrait sensor.
pub fn probe_native_portrait_pose() -> std::io::Result<Option<NativePortraitOrientation>> {
    gyro::read_current_portrait_pose().map(|pose| pose.map(Into::into))
}
