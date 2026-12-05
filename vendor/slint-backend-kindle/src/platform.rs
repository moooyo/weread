use std::cell::{Cell, RefCell};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::Rgb8Pixel;
use slint::platform::software_renderer::{
    LineBufferProvider, MinimalSoftwareWindow, PremultipliedRgbaColor, RenderingRotation,
    RepaintBufferType, TargetPixel,
};
use slint::platform::{
    Clipboard, EventLoopProxy, Platform, PlatformError, WindowAdapter, WindowEvent,
};

use crate::clipboard::{ClipboardKind, ClipboardStore};
use crate::dithering::{
    DitheringControl, DitheringSnapshot, PhysicalImageRegion, physical_image_regions,
};
use crate::framebuffer::Framebuffer;
use crate::gyro::GyroObserver;
use crate::managed_sleep::ManagedSleepControl;
#[cfg(feature = "startup-orientation-reuse")]
use crate::orientation::PortraitMapping;
use crate::orientation::{
    NativeOrientationHandle, NativePortraitOrientation, OrientationRequest, PortraitController,
};
use crate::power::{arm_wakealarm, find_wakealarm, suspend_to_mem};
use crate::refresh::{
    PendingRefresh, PhysicalRect, RefreshHandle, RefreshWaveform, ResolvedRefresh,
};
use crate::render_control::{
    FrameRenderSpec, GrayMode, GrayRenderer, NightModeConfig, NightModeControl,
    PreRenderedGrayFrame, RenderHandle,
};
use crate::sleep_presentation::SleepPresentationControl;
use crate::touch::{TouchInput, TransitionDrain, has_accelerometer};
use crate::wakeup::{self, KindleEventLoopProxy, Queue, Wakeup};
use crate::{StartupFrameObserver, StartupFrameReadiness, UiCallbacks, WakeSchedule};

// Animations get redrawn at most ~30 fps. E-ink can't keep up with anything
// faster, so quicker wakes would just waste battery.
const ANIMATION_FRAME: Duration = Duration::from_millis(33);
const ORIENTATION_TIMEOUT: Duration = Duration::from_millis(500);
const ORIENTATION_POLL: Duration = Duration::from_millis(10);

thread_local! {
    static OFFSCREEN_WINDOW: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
}

/// 8-bit grayscale `TargetPixel` so Slint's software renderer rasterizes clean
/// full-screen and offscreen frames directly in 1 byte/pixel luminance without
/// an intermediate RGB8 scanline buffer or RGB-to-Gray conversion pass.
#[repr(transparent)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct DirectGray8(u8);

#[inline(always)]
fn luma_rgb(r: u8, g: u8, b: u8) -> u8 {
    ((77 * u32::from(r) + 150 * u32::from(g) + 29 * u32::from(b)) >> 8) as u8
}

impl TargetPixel for DirectGray8 {
    #[inline(always)]
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        let a = u16::from(u8::MAX - color.alpha);
        let src = luma_rgb(color.red, color.green, color.blue);
        self.0 = ((u16::from(self.0) * a / 255) as u8).saturating_add(src);
    }

    #[inline(always)]
    fn blend_slice(slice: &mut [Self], color: PremultipliedRgbaColor) {
        let src = luma_rgb(color.red, color.green, color.blue);
        if color.alpha == u8::MAX {
            slice.fill(Self(src));
        } else {
            let a = u16::from(u8::MAX - color.alpha);
            for px in slice {
                px.0 = ((u16::from(px.0) * a / 255) as u8).saturating_add(src);
            }
        }
    }

    #[inline(always)]
    fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self(luma_rgb(r, g, b))
    }
}

#[inline(always)]
fn direct_gray8_as_bytes_mut(slice: &mut [DirectGray8]) -> &mut [u8] {
    // SAFETY: `DirectGray8` is `#[repr(transparent)]` over `u8`.
    unsafe { std::slice::from_raw_parts_mut(slice.as_mut_ptr().cast::<u8>(), slice.len()) }
}

#[inline(always)]
fn bytes_as_direct_gray8_mut(slice: &mut [u8]) -> &mut [DirectGray8] {
    // SAFETY: `DirectGray8` is `#[repr(transparent)]` over `u8`.
    unsafe { std::slice::from_raw_parts_mut(slice.as_mut_ptr().cast::<DirectGray8>(), slice.len()) }
}

#[inline]
fn apply_gray_mode_in_place(pixels: &mut [u8], invert: bool, black_and_white: bool) {
    match (invert, black_and_white) {
        (false, false) => {}
        (true, false) => {
            for px in pixels {
                *px = !*px;
            }
        }
        (false, true) => {
            for px in pixels {
                *px = ((*px as i8) >> 7) as u8;
            }
        }
        (true, true) => {
            for px in pixels {
                *px = !(((*px as i8) >> 7) as u8);
            }
        }
    }
}

#[cfg(test)]
mod direct_gray_tests {
    use super::*;
    use crate::render_control::convert_rgb_scanline_to_gray;

    #[test]
    fn direct_gray8_matches_rgb8_scanline_conversion() {
        for invert in [false, true] {
            for black_and_white in [false, true] {
                let mut rgb_row = [Rgb8Pixel::new(255, 255, 255); 32];
                let mut direct_row = [DirectGray8::from_rgb(255, 255, 255); 32];
                for i in 0..32usize {
                    let shade = ((i * 8) as u8).min(255);
                    let alpha = ((i * 7 + 19) % 256) as u8;
                    let pre = ((u16::from(shade) * u16::from(alpha)) / 255) as u8;
                    let color = PremultipliedRgbaColor {
                        alpha,
                        red: pre,
                        green: pre,
                        blue: pre,
                    };
                    rgb_row[i].blend(color);
                    direct_row[i].blend(color);
                }
                let mut expected = [0u8; 32];
                convert_rgb_scanline_to_gray(&rgb_row, &mut expected, invert, black_and_white);
                let mut actual = [0u8; 32];
                actual.copy_from_slice(direct_gray8_as_bytes_mut(&mut direct_row));
                apply_gray_mode_in_place(&mut actual, invert, black_and_white);
                assert_eq!(actual, expected, "mismatch for invert={invert} bw={black_and_white}");
            }
        }
    }
}

struct DirectFbLineProvider<'a> {
    width: usize,
    stride: usize,
    // Keep the 1-byte/pixel scanline in L1-cached RAM so alpha blending never
    // reads from uncached or write-combining `/dev/fb0` mappings.
    gray_line: &'a mut [DirectGray8],
    fb_slice: &'a mut [u8],
    invert: bool,
    black_and_white: bool,
    mark_first_line: bool,
}

impl LineBufferProvider for DirectFbLineProvider<'_> {
    type TargetPixel = DirectGray8;

    fn process_line(
        &mut self,
        line: usize,
        range: std::ops::Range<usize>,
        render_fn: impl FnOnce(&mut [Self::TargetPixel]),
    ) {
        if self.mark_first_line {
            self.mark_first_line = false;
            crate::startup_timing::mark("first_application_frame_first_line");
        }
        let end = range.end.min(self.width);
        let start = range.start.min(end);
        if start == end {
            return;
        }
        let row = &mut self.gray_line[start..end];
        render_fn(row);
        let bytes = direct_gray8_as_bytes_mut(row);
        if self.invert || self.black_and_white {
            apply_gray_mode_in_place(bytes, self.invert, self.black_and_white);
        }
        let dst_start = line * self.stride + start;
        self.fb_slice[dst_start..dst_start + (end - start)].copy_from_slice(bytes);
    }
}

struct GrayLineProvider<'a> {
    width: usize,
    gray: &'a mut [u8],
    invert: bool,
    black_and_white: bool,
}

impl LineBufferProvider for GrayLineProvider<'_> {
    type TargetPixel = DirectGray8;

    fn process_line(
        &mut self,
        line: usize,
        range: core::ops::Range<usize>,
        render_fn: impl FnOnce(&mut [Self::TargetPixel]),
    ) {
        let row_start = line * self.width;
        let dst = &mut self.gray[row_start + range.start..row_start + range.end];
        render_fn(bytes_as_direct_gray8_mut(dst));
        if self.invert || self.black_and_white {
            apply_gray_mode_in_place(dst, self.invert, self.black_and_white);
        }
    }
}

/// Render the most recently created offscreen Slint window directly into a
/// tightly packed 8-bit grayscale frame matching `spec`.
pub fn render_offscreen_window_to_gray(
    spec: FrameRenderSpec,
    scale_factor: f32,
) -> Option<PreRenderedGrayFrame> {
    let adapter = OFFSCREEN_WINDOW.with(|slot| slot.borrow().clone())?;
    let width = spec.width as usize;
    let height = spec.height as usize;
    let total = width.checked_mul(height)?;
    if total == 0 {
        return None;
    }
    let rotation = match spec.rotation % 360 {
        90 => RenderingRotation::Rotate90,
        180 => RenderingRotation::Rotate180,
        270 => RenderingRotation::Rotate270,
        _ => RenderingRotation::NoRotation,
    };
    adapter.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
    adapter.set_size(portrait_window_size(spec.width, spec.height, spec.rotation));
    adapter.request_redraw();
    let paper_gray = if spec.invert { 0x00 } else { 0xff };
    let mut pixels = vec![paper_gray; total];
    let mut drawn = false;
    adapter.draw_if_needed(|renderer| {
        renderer.set_rendering_rotation(rotation);
        renderer.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
        let provider = GrayLineProvider {
            width,
            gray: &mut pixels,
            invert: spec.invert,
            black_and_white: spec.black_and_white,
        };
        renderer.render_by_line(provider);
        drawn = true;
    });
    drawn.then(|| PreRenderedGrayFrame {
        spec,
        pixels: Arc::from(pixels),
        paper_gray: kindle_hw::GrayMode {
            dark_mode: spec.invert,
            black_and_white: spec.black_and_white,
        }
        .paper(),
    })
}

pub(crate) struct KindlePlatform {
    pub(crate) window: Rc<MinimalSoftwareWindow>,
    primary_window_taken: Cell<bool>,
    default_font_data: Option<&'static [u8]>,
    start: Instant,
    queue: Queue,
    wakeup: Wakeup,
    quit_flag: Arc<AtomicBool>,
    pub(crate) wake_schedule: Arc<Mutex<Option<WakeSchedule>>>,
    callbacks: Rc<RefCell<UiCallbacks>>,
    black_and_white: Arc<AtomicBool>,
    night_mode: Arc<NightModeControl>,
    managed_sleep: Arc<ManagedSleepControl>,
    sleep_presentation: Arc<SleepPresentationControl>,
    dithering: Arc<DitheringControl>,
    frame_spec: Arc<Mutex<Option<FrameRenderSpec>>>,
    prerendered_frame: Arc<Mutex<Option<Arc<PreRenderedGrayFrame>>>>,
    touch_pending: Arc<AtomicBool>,
    dithering_identity_supported: bool,
    rotation: Arc<AtomicU32>,
    native_orientation: Arc<Mutex<OrientationRequest>>,
    startup_framebuffer: Arc<Mutex<Option<Framebuffer>>>,
    startup_portrait_sensor: Arc<Mutex<Option<GyroObserver>>>,
    initialized: Arc<AtomicBool>,
    refresh_pending: Arc<Mutex<PendingRefresh>>,
    clipboard: RefCell<ClipboardStore>,
}

impl KindlePlatform {
    pub(crate) fn new(
        wake_schedule: Arc<Mutex<Option<WakeSchedule>>>,
        callbacks: Rc<RefCell<UiCallbacks>>,
        black_and_white: Arc<AtomicBool>,
        rotation: Arc<AtomicU32>,
    ) -> std::io::Result<Self> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        let wakeup = wakeup::make_wakeup()?;
        let dithering_identity_supported = native_hardware_y4_eligible();
        Ok(Self {
            window,
            primary_window_taken: Cell::new(false),
            default_font_data: None,
            start: Instant::now(),
            queue: Arc::new(Mutex::new(Vec::new())),
            wakeup,
            quit_flag: Arc::new(AtomicBool::new(false)),
            wake_schedule,
            callbacks,
            black_and_white,
            night_mode: Arc::new(NightModeControl::default()),
            managed_sleep: Arc::new(ManagedSleepControl::default()),
            sleep_presentation: Arc::new(SleepPresentationControl::default()),
            dithering: Arc::new(DitheringControl::new(dithering_identity_supported)),
            frame_spec: Arc::new(Mutex::new(None)),
            prerendered_frame: Arc::new(Mutex::new(None)),
            touch_pending: Arc::new(AtomicBool::new(false)),
            dithering_identity_supported,
            rotation,
            native_orientation: Arc::new(Mutex::new(OrientationRequest::default())),
            startup_framebuffer: Arc::new(Mutex::new(None)),
            startup_portrait_sensor: Arc::new(Mutex::new(None)),
            initialized: Arc::new(AtomicBool::new(false)),
            refresh_pending: Arc::new(Mutex::new(PendingRefresh::default())),
            clipboard: RefCell::new(ClipboardStore::default()),
        })
    }

    pub(crate) fn startup_framebuffer_slot(&self) -> Arc<Mutex<Option<Framebuffer>>> {
        self.startup_framebuffer.clone()
    }

    pub(crate) fn startup_portrait_sensor_slot(&self) -> Arc<Mutex<Option<GyroObserver>>> {
        self.startup_portrait_sensor.clone()
    }

    pub(crate) fn with_default_font(mut self, data: &'static [u8]) -> Self {
        self.default_font_data = Some(data);
        self
    }

    pub(crate) fn refresh_handle(&self) -> RefreshHandle {
        RefreshHandle {
            pending: self.refresh_pending.clone(),
            wake: self.wakeup.write.clone(),
            quit: self.quit_flag.clone(),
        }
    }

    pub(crate) fn render_handle(&self) -> RenderHandle {
        RenderHandle {
            night_mode: self.night_mode.clone(),
            managed_sleep: self.managed_sleep.clone(),
            sleep_presentation: self.sleep_presentation.clone(),
            dithering: self.dithering.clone(),
            frame_spec: self.frame_spec.clone(),
            prerendered_frame: self.prerendered_frame.clone(),
            touch_pending: self.touch_pending.clone(),
            wake: self.wakeup.write.clone(),
            quit: self.quit_flag.clone(),
        }
    }

    pub(crate) fn native_orientation_handle(&self) -> NativeOrientationHandle {
        NativeOrientationHandle {
            request: self.native_orientation.clone(),
            initialized: self.initialized.clone(),
            managed_sleep: self.managed_sleep.clone(),
            wake: self.wakeup.write.clone(),
            quit: self.quit_flag.clone(),
        }
    }

    fn output_mode(&self, software_inverse: bool) -> GrayMode {
        GrayMode {
            dark_mode: software_inverse,
            black_and_white: self.black_and_white.load(Ordering::Relaxed),
        }
    }

    fn pending_sleep_presentation(&self) -> Result<Option<u64>, PlatformError> {
        self.sleep_presentation
            .pending()
            .map_err(|error| PlatformError::Other(format!("sleep presentation failed: {error}")))
    }

    fn synchronize_dithering_eligibility(&self, framebuffer: &Framebuffer) {
        self.dithering.set_available(
            self.dithering_identity_supported
                && !self.black_and_white.load(Ordering::Relaxed)
                && framebuffer.hardware_y4_supported(),
        );
    }

    /// Suspend the device to RAM once it's been idle for `stay_awake` with no
    /// pending work, then arm the wakealarm to bring it back. Returns `true`
    /// if a suspend cycle ran (the caller should restart the event loop).
    fn suspend_if_idle(
        &self,
        frame_buffer: &Framebuffer,
        wakealarm: Option<&Path>,
        last_interaction: &mut Instant,
        applied_mode: GrayMode,
        before_suspend: impl FnOnce(),
    ) -> bool {
        let (Some(schedule), Some(wakealarm_path)) = (
            *self.wake_schedule.lock().expect("wake schedule poisoned"),
            wakealarm,
        ) else {
            return false;
        };

        // Pending Slint timers don't block suspend: they'll just fire on
        // resume (a 1 Hz clock timer would otherwise pin the device awake).
        let nothing_pending = !self.window.has_active_animations()
            && self
                .queue
                .lock()
                .expect("event loop closure queue poisoned")
                .is_empty();
        let nothing_pending = nothing_pending
            && self
                .refresh_pending
                .lock()
                .expect("refresh queue poisoned")
                .is_empty();
        let nothing_pending = nothing_pending
            && frame_buffer.applied_night_mode() == Some(self.night_mode.desired())
            && self.black_and_white.load(Ordering::Relaxed) == applied_mode.black_and_white;
        if last_interaction.elapsed() < schedule.stay_awake || !nothing_pending {
            return false;
        }

        frame_buffer.wait_for_update_complete();

        // If arming fails we still suspend, sleeping to save battery is better than
        // staying awake.
        if let Err(e) = arm_wakealarm(wakealarm_path, schedule.wake_interval) {
            log::error!(
                "failed to arm RTC wakealarm: {e}; device may only wake on user input this cycle"
            );
        }
        before_suspend();
        if let Err(e) = suspend_to_mem() {
            log::error!("suspend-to-RAM failed: {e}");
        }

        // Start a fresh stay_awake window so the consumer's app
        // gets at least that long to react.
        *last_interaction = Instant::now();
        // Fire the consumer's on-wake callback (if any) before any rendering
        // this cycle, so e.g. an HTTP poll runs before the next draw shows
        // stale data.
        if let Some(callback) = self.callbacks.borrow_mut().wake.as_mut() {
            callback();
        }
        true
    }
}

impl Platform for KindlePlatform {
    fn default_font_data(&self) -> Option<&'static [u8]> {
        self.default_font_data
    }

    fn set_clipboard_text(&self, text: &str, clipboard: Clipboard) {
        let kind = match clipboard {
            Clipboard::DefaultClipboard => ClipboardKind::Default,
            Clipboard::SelectionClipboard => ClipboardKind::Selection,
            _ => return,
        };
        self.clipboard.borrow_mut().set(kind, text);
    }

    fn clipboard_text(&self, clipboard: Clipboard) -> Option<String> {
        let kind = match clipboard {
            Clipboard::DefaultClipboard => ClipboardKind::Default,
            Clipboard::SelectionClipboard => ClipboardKind::Selection,
            _ => return None,
        };
        self.clipboard.borrow().text(kind)
    }

    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        if !self.primary_window_taken.replace(true) {
            return Ok(self.window.clone());
        }
        let offscreen = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        OFFSCREEN_WINDOW.with(|slot| {
            *slot.borrow_mut() = Some(offscreen.clone());
        });
        Ok(offscreen)
    }

    fn duration_since_start(&self) -> Duration {
        self.start.elapsed()
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(KindleEventLoopProxy {
            queue: self.queue.clone(),
            write_fd: self.wakeup.write.clone(),
            quit_flag: self.quit_flag.clone(),
        }))
    }

    fn run_event_loop(&self) -> Result<(), PlatformError> {
        struct QuitOnExit(
            Arc<AtomicBool>,
            Arc<ManagedSleepControl>,
            Arc<SleepPresentationControl>,
        );
        impl Drop for QuitOnExit {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
                self.1.terminate();
                self.2.terminate();
            }
        }
        let _quit_on_exit = QuitOnExit(
            self.quit_flag.clone(),
            self.managed_sleep.clone(),
            self.sleep_presentation.clone(),
        );
        self.initialized.store(true, Ordering::Release);
        crate::startup_timing::mark("backend_event_loop_enter");
        let night_mode_config = self.night_mode.lock_configuration();
        let hardware_inversion = night_mode_config == NightModeConfig::HardwareIfSupported;
        let handed_off_fb = self
            .startup_framebuffer
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .filter(|fb| fb.matches_hardware_inversion(hardware_inversion));
        let mut frame_buffer = match handed_off_fb {
            Some(fb) => fb,
            None => Framebuffer::open_with_hardware_inversion(hardware_inversion)
                .map_err(|e| PlatformError::Other(format!("failed to open /dev/fb0: {e}")))?,
        };
        self.night_mode
            .observe_native_baseline(frame_buffer.native_output_inverted());

        let mut touch_input = Some(
            TouchInput::open(frame_buffer.width, frame_buffer.height)
                .map_err(|e| PlatformError::Other(format!("failed to open touch input: {e}")))?,
        );
        crate::startup_timing::mark("touch_opened");

        let initial_night_mode = frame_buffer
            .apply_night_mode(self.night_mode.desired())
            .map_err(|error| {
                PlatformError::Other(format!("failed to apply initial night mode: {error}"))
            })?;
        let initial_mode = self.output_mode(initial_night_mode.software_inverse);
        // Keep the startup artwork visible until a complete application frame
        // can carry the initial FULL update. Do not submit a blank paper frame.
        let mut initial_scene_pending = true;
        let mut startup_frame = self.callbacks.borrow_mut().startup_frame.take();
        let mut first_frame_completed = self.callbacks.borrow_mut().first_frame_completed.take();
        self.synchronize_dithering_eligibility(&frame_buffer);

        let width = frame_buffer.width as usize;
        // Defer allocating the 13.8 MB RGB888 buffer until a raw-image or
        // non-8bpp frame actually needs it; clean 8bpp frames (both full-screen
        // and partial ReusedBuffer redraws) render line-by-line straight into
        // `/dev/fb0` via a 1.8 KB L1-hot DirectGray8 scratch line.
        let mut rgb_buffer: Vec<Rgb8Pixel> = Vec::new();
        let mut direct_gray_line: Vec<DirectGray8> = Vec::new();
        let mut gray_renderer = GrayRenderer::new(width, initial_mode);
        let mut rendered_image_scene = RenderedImageScene::default();

        let (panel_width, panel_height) = (frame_buffer.width, frame_buffer.height);
        let startup_sensor = self
            .startup_portrait_sensor
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        let mut portrait =
            PortraitRuntime::at_launch(&self.native_orientation, &frame_buffer, startup_sensor);
        let mut input_generation = 1u64;
        portrait.ensure_active(&self.native_orientation, &frame_buffer)?;
        crate::startup_timing::mark("portrait_opened");
        let mut applied_rotation = self.rotation.load(Ordering::Relaxed);
        self.window.set_size(portrait_window_size(
            panel_width,
            panel_height,
            (applied_rotation + portrait.controller.render_offset()) % 360,
        ));
        let wakeup_read_fd = self.wakeup.read.as_raw_fd();
        let wakealarm = find_wakealarm().ok();
        let mut last_interaction = Instant::now();
        let mut restore_full_frame = false;
        let mut presentation_barrier = true;
        let mut post_frame_input = PostFrameInputGate::default();
        let mut slint_needs_new_buffer = false;
        let mut direct_fb_active = false;
        let mut fast_frame_presented = self.callbacks.borrow_mut().fast_frame_presented.take();
        let mut frame_presented = self.callbacks.borrow_mut().frame_presented.take();

        loop {
            if self.quit_flag.load(Ordering::SeqCst) {
                break;
            }
            if pause_native_inputs(
                &self.managed_sleep,
                &mut touch_input,
                &mut portrait,
                &mut input_generation,
                &self.window,
                || {
                    prepare_native_display(
                        &mut frame_buffer,
                        &mut gray_renderer,
                        &rgb_buffer,
                        &rendered_image_scene.regions,
                        initial_scene_pending,
                    )
                },
            )? {
                startup_frame = None;
                restore_full_frame = false;
                presentation_barrier = false;
                post_frame_input.clear();
            } else {
                if resume_native_input(
                    &self.managed_sleep,
                    &mut touch_input,
                    &mut input_generation,
                    panel_width,
                    panel_height,
                )? {
                    observe_native_display(&mut frame_buffer, &self.night_mode)?;
                    restore_full_frame = true;
                    presentation_barrier = true;
                }
                if portrait.ensure_active(&self.native_orientation, &frame_buffer)? {
                    begin_presentation_transition(
                        &mut touch_input,
                        &mut input_generation,
                        &self.window,
                    )?;
                    presentation_barrier = true;
                }
            }
            if !self.managed_sleep.requested()
                && !self.managed_sleep.suspended()
                && !restore_full_frame
                && !presentation_barrier
                && !post_frame_input.waiting
                && self.pending_sleep_presentation()?.is_none()
                && self.suspend_if_idle(
                    &frame_buffer,
                    wakealarm.as_deref(),
                    &mut last_interaction,
                    gray_renderer.mode(),
                    || portrait.pause(),
                )
            {
                startup_frame = None;
                restore_full_frame = true;
                presentation_barrier = true;
                begin_presentation_transition(
                    &mut touch_input,
                    &mut input_generation,
                    &self.window,
                )?;
                continue;
            }

            let timeout_ms: libc::c_int = if (initial_scene_pending
                || restore_full_frame
                || presentation_barrier
                || self.pending_sleep_presentation()?.is_some())
                && !portrait.input_gated()
                && !self.managed_sleep.requested()
            {
                1
            } else {
                match (
                    self.window.has_active_animations(),
                    slint::platform::duration_until_next_timer_update(),
                ) {
                    (true, Some(d)) => duration_to_ms(d.min(ANIMATION_FRAME)),
                    (true, None) => duration_to_ms(ANIMATION_FRAME),
                    (false, Some(d)) => duration_to_ms(d),
                    (false, None) => -1,
                }
            };
            let polled_input_generation = input_generation;
            let polled_portrait_generation = portrait.generation;
            let mut file_descriptors = [
                libc::pollfd {
                    fd: touch_input.as_ref().map_or(-1, TouchInput::fd),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wakeup_read_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: portrait.observer.as_ref().map_or(-1, GyroObserver::fd),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: The three descriptors and their backing owners remain live
            // while poll runs. A retired descriptor is checked by generation.
            if unsafe {
                libc::poll(
                    file_descriptors.as_mut_ptr(),
                    file_descriptors.len() as libc::nfds_t,
                    timeout_ms,
                )
            } < 0
            {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(PlatformError::Other(format!("poll failed: {error}")));
            }
            let err_bits = libc::POLLERR | libc::POLLHUP | libc::POLLNVAL;
            if file_descriptors[1].revents & err_bits != 0 {
                return Err(PlatformError::Other(format!(
                    "poll: control fd died (revents={:#x})",
                    file_descriptors[1].revents,
                )));
            }
            if file_descriptors[1].revents & libc::POLLIN != 0 {
                wakeup::drain(&self.wakeup.read);
                let pending: Vec<_> = self
                    .queue
                    .lock()
                    .expect("event loop closure queue poisoned")
                    .drain(..)
                    .collect();
                for callback in pending {
                    if self.quit_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    callback();
                }
            }
            // Control and managed-sleep timers precede both direction and touch,
            // while exposing readable touch state so optional periodic maintenance
            // can yield to queued user input on the same loop iteration.
            self.touch_pending.store(
                (file_descriptors[0].revents & libc::POLLIN) != 0,
                Ordering::Relaxed,
            );
            slint::platform::update_timers_and_animations();
            self.touch_pending.store(false, Ordering::Relaxed);
            if self.quit_flag.load(Ordering::SeqCst) {
                break;
            }
            if pause_native_inputs(
                &self.managed_sleep,
                &mut touch_input,
                &mut portrait,
                &mut input_generation,
                &self.window,
                || {
                    prepare_native_display(
                        &mut frame_buffer,
                        &mut gray_renderer,
                        &rgb_buffer,
                        &rendered_image_scene.regions,
                        initial_scene_pending,
                    )
                },
            )? {
                startup_frame = None;
                restore_full_frame = false;
                presentation_barrier = false;
                post_frame_input.clear();
                continue;
            }
            if resume_native_input(
                &self.managed_sleep,
                &mut touch_input,
                &mut input_generation,
                panel_width,
                panel_height,
            )? {
                observe_native_display(&mut frame_buffer, &self.night_mode)?;
                restore_full_frame = true;
                presentation_barrier = true;
            }
            if portrait.ensure_active(&self.native_orientation, &frame_buffer)? {
                begin_presentation_transition(
                    &mut touch_input,
                    &mut input_generation,
                    &self.window,
                )?;
                presentation_barrier = true;
            }
            if polled_portrait_generation == portrait.generation {
                if file_descriptors[2].revents & err_bits != 0 {
                    portrait.retire_observer();
                } else if file_descriptors[2].revents & libc::POLLIN != 0
                    && portrait.poll(&frame_buffer)?
                {
                    begin_presentation_transition(
                        &mut touch_input,
                        &mut input_generation,
                        &self.window,
                    )?;
                    presentation_barrier = true;
                    last_interaction = Instant::now();
                }
            }
            let app_rotation = self.rotation.load(Ordering::Relaxed);
            let rotation_changed = app_rotation != applied_rotation;
            if rotation_changed {
                applied_rotation = app_rotation;
                begin_presentation_transition(
                    &mut touch_input,
                    &mut input_generation,
                    &self.window,
                )?;
                presentation_barrier = true;
            }
            if polled_input_generation == input_generation
                && file_descriptors[0].revents & err_bits != 0
            {
                return Err(PlatformError::Other(format!(
                    "poll: touch fd died (revents={:#x})",
                    file_descriptors[0].revents,
                )));
            }
            if post_frame_input.waiting
                && !presentation_barrier
                && !restore_full_frame
                && polled_input_generation == input_generation
                && (file_descriptors[0].revents | file_descriptors[1].revents) & libc::POLLIN != 0
            {
                let drain = match touch_input.as_mut() {
                    Some(input) => input.continue_presentation_transition().map_err(|error| {
                        PlatformError::Other(format!(
                            "failed to synchronize cancelled input: {error}"
                        ))
                    })?,
                    None => TransitionDrain::Ready,
                };
                post_frame_input.retry(drain, &self.managed_sleep);
                if !post_frame_input.waiting {
                    last_interaction = Instant::now();
                }
            }
            if !presentation_barrier
                && !restore_full_frame
                && !post_frame_input.waiting
                && !portrait.input_gated()
                && !self.managed_sleep.requested()
                && self.pending_sleep_presentation()?.is_none()
                && polled_input_generation == input_generation
                && file_descriptors[0].revents & libc::POLLIN != 0
            {
                last_interaction = Instant::now();
                if let Some(input) = touch_input.as_mut() {
                    startup_frame = None;
                    input
                        .poll(
                            &self.window,
                            (applied_rotation + portrait.controller.touch_offset()) % 360,
                        )
                        .map_err(|error| {
                            PlatformError::Other(format!("failed to read touch input: {error}"))
                        })?;
                }
            }
            // An input callback can request sleep synchronously.
            if pause_native_inputs(
                &self.managed_sleep,
                &mut touch_input,
                &mut portrait,
                &mut input_generation,
                &self.window,
                || {
                    prepare_native_display(
                        &mut frame_buffer,
                        &mut gray_renderer,
                        &rgb_buffer,
                        &rendered_image_scene.regions,
                        initial_scene_pending,
                    )
                },
            )? {
                startup_frame = None;
                restore_full_frame = false;
                presentation_barrier = false;
                post_frame_input.clear();
                continue;
            }
            if portrait.input_gated() {
                continue;
            }
            // Capture after application callbacks, before this draw. A request
            // made while rendering cannot be acknowledged by the older frame.
            let sleep_presentation_token = self.pending_sleep_presentation()?;
            if sleep_presentation_token.is_some() && !presentation_barrier {
                begin_presentation_transition(
                    &mut touch_input,
                    &mut input_generation,
                    &self.window,
                )?;
                presentation_barrier = true;
            }
            let night_mode = frame_buffer
                .apply_night_mode(self.night_mode.desired())
                .map_err(|error| {
                    PlatformError::Other(format!("failed to apply night mode: {error}"))
                })?;
            let output_mode = self.output_mode(night_mode.software_inverse);
            frame_buffer
                .require_known_dithering_delivery()
                .map_err(y4_platform_error)?;
            self.synchronize_dithering_eligibility(&frame_buffer);
            let image_snapshot = self.dithering.snapshot().map_err(|error| {
                PlatformError::Other(format!("frame dithering state failed: {error}"))
            })?;
            let image_scene_changed = image_snapshot.revision != rendered_image_scene.revision;
            // Hardware inversion can change while the software transform stays
            // identical. It still needs a complete framebuffer rewrite and FULL.
            let mode_changed = night_mode.changed || output_mode != gray_renderer.mode();
            let force_full = initial_scene_pending
                || restore_full_frame
                || presentation_barrier
                || sleep_presentation_token.is_some()
                || image_scene_changed
                || (post_frame_input.waiting && mode_changed);
            let render_rotation = (applied_rotation + portrait.controller.render_offset()) % 360;
            let current_spec = FrameRenderSpec {
                width: panel_width,
                height: panel_height,
                rotation: render_rotation,
                invert: output_mode.dark_mode,
                black_and_white: output_mode.black_and_white,
            };
            if let Ok(mut spec_slot) = self.frame_spec.lock() {
                *spec_slot = Some(current_spec);
            }
            let pending = self
                .refresh_pending
                .lock()
                .expect("refresh queue poisoned")
                .take();
            let fast_frame = self
                .prerendered_frame
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some(frame) = fast_frame {
                let exiting_raw_images =
                    image_snapshot.regions.is_empty() && !rendered_image_scene.regions.is_empty();
                let eligible = !initial_scene_pending
                    && !restore_full_frame
                    && !presentation_barrier
                    && sleep_presentation_token.is_none()
                    && !mode_changed
                    && !night_mode.changed
                    && image_snapshot.regions.is_empty()
                    && (!image_scene_changed || exiting_raw_images)
                    && frame.spec == current_spec
                    && frame.pixels.len() == (panel_width as usize) * (panel_height as usize);
                if eligible {
                    if exiting_raw_images {
                        frame_buffer
                            .wait_for_raw_update_complete_checked()
                            .map_err(y4_platform_error)?;
                    }
                    let copied = frame_buffer.with_8bpp_rows(
                        0..panel_height as usize,
                        |fb_slice, stride| {
                            let row_width = panel_width as usize;
                            for (row, src) in frame.pixels.chunks_exact(row_width).enumerate() {
                                let dst_start = row * stride;
                                fb_slice[dst_start..dst_start + row_width].copy_from_slice(src);
                            }
                        },
                    );
                    if copied {
                        let panel_rect = PhysicalRect {
                            x: 0,
                            y: 0,
                            width: panel_width,
                            height: panel_height,
                        };
                        if let Some(refresh) = crate::refresh::resolve(
                            pending,
                            Some(panel_rect),
                            panel_width,
                            panel_height,
                            render_rotation,
                        ) {
                            frame_buffer.refresh_planned(refresh);
                        }
                        if image_scene_changed {
                            rendered_image_scene = RenderedImageScene::capture(
                                &image_snapshot,
                                (panel_width, panel_height),
                                render_rotation,
                            );
                        }
                        slint_needs_new_buffer = true;
                        direct_fb_active = false;
                        if !rgb_buffer.is_empty() {
                            rgb_buffer.clear();
                        }
                        last_interaction = Instant::now();
                        if let Some(callback) = fast_frame_presented.as_mut() {
                            self.touch_pending.store(
                                touch_fd_readable(touch_input.as_ref()),
                                Ordering::Relaxed,
                            );
                            callback(true);
                            self.touch_pending.store(false, Ordering::Relaxed);
                        }
                        continue;
                    }
                }
                if let Some(callback) = fast_frame_presented.as_mut() {
                    self.touch_pending.store(
                        touch_fd_readable(touch_input.as_ref()),
                        Ordering::Relaxed,
                    );
                    callback(false);
                    self.touch_pending.store(false, Ordering::Relaxed);
                }
                slint_needs_new_buffer = true;
                direct_fb_active = false;
                self.window.request_redraw();
            }
            if force_full {
                self.window.set_size(portrait_window_size(
                    panel_width,
                    panel_height,
                    render_rotation,
                ));
            }
            if mode_changed || force_full {
                self.window.request_redraw();
            }
            if !pending.is_empty() {
                self.window.request_redraw();
            }
            let mut dirty_region = None;
            let mut did_render = false;
            let mut wrote_fb_directly = false;
            let mut observed_frame = None;
            let mut draw_start = None;
            let previous_raw_images = !rendered_image_scene.regions.is_empty();
            self.window.draw_if_needed(|renderer| {
                did_render = true;
                observed_frame = prepare_startup_frame(&mut startup_frame, || {
                    !restore_full_frame
                        && sleep_presentation_token.is_none()
                        && image_snapshot.regions.is_empty()
                });
                let rotation = match render_rotation {
                    90 => RenderingRotation::Rotate90,
                    180 => RenderingRotation::Rotate180,
                    270 => RenderingRotation::Rotate270,
                    _ => RenderingRotation::NoRotation,
                };
                renderer.set_rendering_rotation(rotation);
                let use_direct_gray = !previous_raw_images
                    && image_snapshot.regions.is_empty()
                    && sleep_presentation_token.is_none()
                    && frame_buffer.is_8bpp_direct();
                let force_direct_full = force_full || observed_frame.is_some() || mode_changed;
                draw_start = crate::startup_timing::FirstDraw::begin(
                    initial_scene_pending
                        && !restore_full_frame
                        && sleep_presentation_token.is_none()
                        && image_snapshot.regions.is_empty(),
                    applied_rotation,
                    rotation,
                );
                if use_direct_gray {
                    let use_new_buffer =
                        force_direct_full || slint_needs_new_buffer || !direct_fb_active;
                    renderer.set_repaint_buffer_type(if use_new_buffer {
                        RepaintBufferType::NewBuffer
                    } else {
                        RepaintBufferType::ReusedBuffer
                    });
                    if direct_gray_line.len() < width {
                        direct_gray_line.resize(width, DirectGray8::default());
                    }
                    let mut direct_dirty = None;
                    let drawn = frame_buffer.with_8bpp_rows(
                        0..panel_height as usize,
                        |fb_slice, stride| {
                            let provider = DirectFbLineProvider {
                                width,
                                stride,
                                gray_line: &mut direct_gray_line[..width],
                                fb_slice,
                                invert: output_mode.dark_mode,
                                black_and_white: output_mode.black_and_white,
                                mark_first_line: draw_start.is_some(),
                            };
                            direct_dirty = Some(renderer.render_by_line(provider));
                        },
                    );
                    if draw_start.is_some() {
                        crate::startup_timing::mark("first_application_frame_render_done");
                    }
                    if drawn {
                        wrote_fb_directly = true;
                        gray_renderer.set_applied_mode(output_mode);
                        if use_new_buffer {
                            renderer.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
                        }
                        slint_needs_new_buffer = false;
                        direct_fb_active = true;
                        if !rgb_buffer.is_empty() {
                            rgb_buffer.clear();
                        }
                        dirty_region = if force_direct_full {
                            Some(PhysicalRect {
                                x: 0,
                                y: 0,
                                width: panel_width,
                                height: panel_height,
                            })
                        } else {
                            direct_dirty.and_then(|dirty| {
                                let origin = dirty.bounding_box_origin();
                                let size = dirty.bounding_box_size();
                                (size.width > 0 && size.height > 0).then_some(PhysicalRect {
                                    x: origin.x,
                                    y: origin.y,
                                    width: size.width,
                                    height: size.height,
                                })
                            })
                        };
                        return;
                    }
                }
                let use_new_buffer = force_full
                    || observed_frame.is_some()
                    || slint_needs_new_buffer
                    || direct_fb_active
                    || rgb_buffer.is_empty();
                if use_new_buffer {
                    renderer.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
                }
                if rgb_buffer.is_empty() {
                    rgb_buffer.resize(width * panel_height as usize, Rgb8Pixel::default());
                }
                let dirty = renderer.render(&mut rgb_buffer, width);
                if draw_start.is_some() {
                    crate::startup_timing::mark("first_application_frame_render_done");
                }
                if use_new_buffer {
                    renderer.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
                    slint_needs_new_buffer = false;
                }
                direct_fb_active = false;
                let origin = dirty.bounding_box_origin();
                let size = dirty.bounding_box_size();
                dirty_region = Some(PhysicalRect {
                    x: origin.x,
                    y: origin.y,
                    width: size.width,
                    height: size.height,
                });
            });
            if initial_scene_pending && !did_render {
                // A skipped draw cannot consume the first-scene request or
                // release the existing full-frame/input presentation barrier.
                continue;
            }
            if (sleep_presentation_token.is_some() || image_scene_changed) && !did_render {
                return Err(PlatformError::Other(
                    "the requested image-processing scene did not render a complete Slint frame"
                        .into(),
                ));
            }
            if did_render {
                crate::startup_timing::arm_first_application_frame();
                rendered_image_scene = RenderedImageScene::capture(
                    &image_snapshot,
                    (panel_width, panel_height),
                    render_rotation,
                );
            }
            let has_raw_images = !rendered_image_scene.regions.is_empty();
            let hardware_y4 = has_raw_images
                && image_snapshot.hardware_available
                && !output_mode.black_and_white
                && frame_buffer.hardware_y4_supported();
            let framebuffer_write_pending = force_full || mode_changed || dirty_region.is_some();
            if framebuffer_write_pending && (previous_raw_images || has_raw_images) {
                frame_buffer
                    .wait_for_raw_update_complete_checked()
                    .map_err(y4_platform_error)?;
            } else if sleep_presentation_token.is_some() {
                frame_buffer
                    .wait_for_pending_update_complete_checked()
                    .map_err(|error| {
                        PlatformError::Other(format!(
                            "failed to complete the preceding update before sleep: {error}"
                        ))
                    })?;
            }
            let software_regions = if has_raw_images && !hardware_y4 {
                rendered_image_scene.regions.as_slice()
            } else {
                &[]
            };
            let written = if wrote_fb_directly || !framebuffer_write_pending {
                crate::render_control::FrameWrite {
                    region: dirty_region,
                    mode_changed,
                }
            } else {
                if rgb_buffer.is_empty() {
                    rgb_buffer.resize(width * panel_height as usize, Rgb8Pixel::default());
                }
                gray_renderer.write_frame_to_framebuffer(
                    &mut frame_buffer,
                    &rgb_buffer,
                    dirty_region,
                    output_mode,
                    force_full || mode_changed || observed_frame.is_some(),
                    software_regions,
                )
            };
            if draw_start.is_some() {
                crate::startup_timing::mark("first_application_frame_fb_write_done");
            }
            if force_full || observed_frame.is_some() {
                if has_raw_images {
                    submit_raw_frame(
                        &mut frame_buffer,
                        &mut gray_renderer,
                        &rgb_buffer,
                        output_mode,
                        &rendered_image_scene.regions,
                        &self.dithering,
                        full_image_refresh(panel_width, panel_height),
                        hardware_y4,
                    )?;
                    if let Some(token) = sleep_presentation_token {
                        finish_sleep_presentation(
                            &self.sleep_presentation,
                            token,
                            did_render,
                            || Ok(()),
                            || frame_buffer.wait_for_raw_update_complete_checked(),
                        )?;
                    } else {
                        frame_buffer
                            .wait_for_raw_update_complete_checked()
                            .map_err(y4_platform_error)?;
                    }
                } else if let Some(token) = sleep_presentation_token {
                    finish_sleep_presentation(
                        &self.sleep_presentation,
                        token,
                        did_render,
                        || frame_buffer.refresh_full_checked(),
                        || frame_buffer.wait_for_update_complete_checked(),
                    )?;
                } else {
                    let complete = || {
                        let panel = Some(PhysicalRect {
                            x: 0,
                            y: 0,
                            width: panel_width,
                            height: panel_height,
                        });
                        did_render && dirty_region == panel && written.region == panel
                    };
                    let draw_start = draw_start.filter(|_| complete());
                    submit_startup_frame(observed_frame, complete, || {
                        frame_buffer.refresh_full_with_draw(draw_start)
                    })
                    .map_err(|error| {
                        PlatformError::Other(format!(
                            "failed to restore the presentation frame: {error}"
                        ))
                    })?;
                    frame_buffer.wait_for_update_complete();
                }
                if !force_full {
                    continue;
                }
                let drain = match touch_input.as_mut() {
                    Some(input) => input.finish_presentation_transition().map_err(|error| {
                        PlatformError::Other(format!(
                            "failed to drain the previous presentation input: {error}"
                        ))
                    })?,
                    None => TransitionDrain::Ready,
                };
                presentation_barrier = false;
                let was_initial = initial_scene_pending;
                initial_scene_pending = false;
                post_frame_input.finish_frame(drain, restore_full_frame, &self.managed_sleep);
                restore_full_frame = false;
                last_interaction = Instant::now();
                if was_initial && let Some(callback) = first_frame_completed.take() {
                    callback();
                }
            } else if night_mode.changed || written.mode_changed {
                if has_raw_images {
                    submit_raw_frame(
                        &mut frame_buffer,
                        &mut gray_renderer,
                        &rgb_buffer,
                        output_mode,
                        &rendered_image_scene.regions,
                        &self.dithering,
                        full_image_refresh(panel_width, panel_height),
                        hardware_y4,
                    )?;
                } else {
                    frame_buffer.refresh_full_checked().map_err(|error| {
                        PlatformError::Other(format!(
                            "failed to refresh night-mode output: {error}"
                        ))
                    })?;
                }
            } else if let Some(refresh) = crate::refresh::resolve(
                pending,
                written.region,
                panel_width,
                panel_height,
                render_rotation,
            ) {
                if has_raw_images
                    && raw_images_intersect_refresh(refresh.region, &rendered_image_scene.regions)
                {
                    submit_raw_frame(
                        &mut frame_buffer,
                        &mut gray_renderer,
                        &rgb_buffer,
                        output_mode,
                        &rendered_image_scene.regions,
                        &self.dithering,
                        refresh,
                        hardware_y4,
                    )?;
                } else if has_raw_images {
                    // This update contains only ordinary UI pixels. Keep its
                    // normal waveform and bounds even while a raw image remains
                    // elsewhere in the retained scene, but still fail closed
                    // if the driver's delivery outcome becomes uncertain.
                    frame_buffer
                        .refresh_planned_checked(refresh)
                        .map_err(y4_platform_error)?;
                } else {
                    frame_buffer.refresh_planned(refresh);
                }
                if did_render && let Some(callback) = frame_presented.as_mut() {
                    self.touch_pending.store(
                        touch_fd_readable(touch_input.as_ref()),
                        Ordering::Relaxed,
                    );
                    callback();
                    self.touch_pending.store(false, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }
}

fn touch_fd_readable(touch_input: Option<&TouchInput>) -> bool {
    let Some(touch) = touch_input else {
        return false;
    };
    let mut pfd = libc::pollfd {
        fd: touch.fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` points to one valid `pollfd` struct with a live touch fd.
    unsafe { libc::poll(&mut pfd, 1, 0) > 0 && (pfd.revents & libc::POLLIN) != 0 }
}

fn prepare_startup_frame(
    observer: &mut Option<Box<dyn StartupFrameObserver>>,
    ordinary: impl FnOnce() -> bool,
) -> Option<Box<dyn StartupFrameObserver>> {
    let active = observer.as_mut()?;
    if !ordinary() {
        *observer = None;
        return None;
    }
    match active.prepare() {
        StartupFrameReadiness::Waiting => None,
        StartupFrameReadiness::Cancelled => {
            *observer = None;
            None
        }
        StartupFrameReadiness::Ready => observer.take(),
    }
}

fn submit_startup_frame<E>(
    observer: Option<Box<dyn StartupFrameObserver>>,
    complete: impl FnOnce() -> bool,
    send: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    let receipt = observer.filter(|observer| complete() && observer.confirm_draw());
    send()?;
    if let Some(receipt) = receipt {
        receipt.submitted();
    }
    Ok(())
}

#[derive(Default)]
struct RenderedImageScene {
    revision: u64,
    regions: Vec<PhysicalImageRegion>,
}

impl RenderedImageScene {
    fn capture(snapshot: &DitheringSnapshot, panel: (u32, u32), rotation: u32) -> Self {
        Self {
            revision: snapshot.revision,
            regions: physical_image_regions(&snapshot.regions, panel, rotation),
        }
    }
}

fn native_hardware_y4_eligible() -> bool {
    #[cfg(not(test))]
    {
        std::fs::File::open("/proc/usid")
            .and_then(crate::dithering::read_supported_scribe)
            .unwrap_or(false)
            && crate::framebuffer::probe_hardware_y4_metadata().unwrap_or(false)
    }
    #[cfg(test)]
    {
        // Host unit tests must never inspect a workstation's hardware identity.
        false
    }
}

fn y4_platform_error(error: io::Error) -> PlatformError {
    PlatformError::Other(format!("raw-image presentation failed: {error}"))
}

fn full_image_refresh(width: u32, height: u32) -> ResolvedRefresh {
    ResolvedRefresh {
        region: PhysicalRect {
            x: 0,
            y: 0,
            width,
            height,
        },
        waveform: RefreshWaveform::Gc16,
        flashing: true,
    }
}

fn raw_images_intersect_refresh(region: PhysicalRect, images: &[PhysicalImageRegion]) -> bool {
    if region.width == 0 || region.height == 0 {
        return false;
    }
    let left = i64::from(region.x);
    let top = i64::from(region.y);
    let right = left + i64::from(region.width);
    let bottom = top + i64::from(region.height);
    images.iter().any(|image| {
        let image = image.region;
        image.width > 0
            && image.height > 0
            && left < i64::from(image.x) + i64::from(image.width)
            && i64::from(image.x) < right
            && top < i64::from(image.y) + i64::from(image.height)
            && i64::from(image.y) < bottom
    })
}

/// A definite driver rejection is the only permission to replace Raw pixels.
/// The retained canonical frame supplies exactly the current image regions;
/// this fallback is completed here without waiting for an application timer.
fn submit_raw_frame(
    framebuffer: &mut Framebuffer,
    renderer: &mut GrayRenderer,
    rgb: &[Rgb8Pixel],
    mode: GrayMode,
    regions: &[PhysicalImageRegion],
    dithering: &DitheringControl,
    refresh: ResolvedRefresh,
    hardware_y4: bool,
) -> Result<(), PlatformError> {
    framebuffer
        .require_known_dithering_delivery()
        .map_err(y4_platform_error)?;
    let result = framebuffer
        .refresh_raw_checked(refresh, hardware_y4)
        .map_err(y4_platform_error)?;
    if result.accepted {
        log::debug!(
            "Y4 frame requested=true available={} submitted={} software_fallback={} marker={:?}",
            dithering.hardware_y4_available(),
            result.hardware_y4_submitted,
            !hardware_y4,
            result.marker,
        );
        return Ok(());
    }
    if !hardware_y4 {
        return Err(PlatformError::Other(format!(
            "the driver rejected the software raw-image update: {:?}",
            result.last_errno,
        )));
    }
    // The failed Y4 marker was not committed. Settle the preceding successful
    // marker before changing any byte that its DMA operation may still read.
    framebuffer
        .wait_for_raw_update_complete_checked()
        .map_err(y4_platform_error)?;
    dithering.reject_hardware();
    let panel = (framebuffer.width, framebuffer.height);
    renderer.rewrite_image_regions(rgb, panel, regions, mode, |row, columns, pixels| {
        framebuffer.write_line(row, columns, pixels);
    });
    framebuffer.reset_raw_abi_after_rejection(result.last_errno);
    let fallback = framebuffer
        .refresh_raw_checked(full_image_refresh(panel.0, panel.1), false)
        .map_err(y4_platform_error)?;
    if !fallback.accepted {
        return Err(PlatformError::Other(format!(
            "the driver rejected the image-only software fallback: {:?}",
            fallback.last_errno,
        )));
    }
    log::info!(
        "Y4 frame requested=true available=false submitted=false software_fallback=true marker={:?}",
        fallback.marker,
    );
    Ok(())
}

/// A pending sleep frame needs stronger completion evidence than an ordinary
/// best-effort repaint. A queued or unmapped Slint window cannot acknowledge it.
fn finish_sleep_presentation(
    control: &SleepPresentationControl,
    token: u64,
    did_render: bool,
    refresh: impl FnOnce() -> io::Result<()>,
    wait: impl FnOnce() -> io::Result<()>,
) -> Result<(), PlatformError> {
    if !did_render {
        return Err(PlatformError::Other(
            "the sleep presentation did not render a complete Slint frame".into(),
        ));
    }
    refresh().map_err(|error| {
        PlatformError::Other(format!("failed to submit the sleep presentation: {error}"))
    })?;
    wait().map_err(|error| {
        PlatformError::Other(format!(
            "failed to complete the sleep presentation: {error}"
        ))
    })?;
    control.acknowledge(token).map_err(|error| {
        PlatformError::Other(format!(
            "failed to acknowledge the sleep presentation: {error}"
        ))
    })
}

/// A written presentation is retained while its cancelled input stream settles.
/// Waiting does not request another redraw or release the existing input owner.
#[derive(Default)]
struct PostFrameInputGate {
    waiting: bool,
    resume_pending: bool,
}

impl PostFrameInputGate {
    fn clear(&mut self) {
        self.waiting = false;
        self.resume_pending = false;
    }

    fn finish_frame(
        &mut self,
        drain: TransitionDrain,
        resuming: bool,
        control: &ManagedSleepControl,
    ) {
        self.resume_pending |= resuming;
        self.retry(drain, control);
    }

    fn retry(&mut self, drain: TransitionDrain, control: &ManagedSleepControl) {
        self.waiting = matches!(drain, TransitionDrain::Waiting);
        if !self.waiting && self.resume_pending {
            self.resume_pending = false;
            control.acknowledge_running();
        }
    }
}

struct PortraitRuntime {
    controller: PortraitController,
    observer: Option<GyroObserver>,
    attempted: bool,
    snapshot_pending: bool,
    seen_request: u64,
    generation: u64,
}

impl PortraitRuntime {
    fn at_launch(
        request: &Mutex<OrientationRequest>,
        framebuffer: &Framebuffer,
        startup_sensor: Option<GyroObserver>,
    ) -> Self {
        #[cfg(feature = "startup-orientation-reuse")]
        let reuse = || {
            let mut handed_off = startup_sensor;
            let current = || Some(*request.lock().ok()?);
            let launch = current()?;
            let (controller, observer, path) = confirmed_event_loop_launch(
                launch,
                current,
                || framebuffer.portrait_rotation(),
                || {
                    let mut observer = acquire_launch_observer(
                        handed_off.take(),
                        |observer| observer.is_still_unique_trusted_sensor(),
                        || GyroObserver::open().ok().flatten(),
                    )?;
                    let pose = observer.snapshot().ok()??;
                    Some((pose.into(), observer))
                },
                #[cfg(feature = "startup-orientation-reconcile")]
                |observer| observer.quiet_pose().map(Into::into),
                #[cfg(not(feature = "startup-orientation-reconcile"))]
                |_| None,
            )?;
            Some((
                Self::from_launch(controller, observer, launch.sequence),
                path,
            ))
        };
        #[cfg(not(feature = "startup-orientation-reuse"))]
        let reuse = || {
            let _ = (request, framebuffer, startup_sensor);
            None
        };
        resolve_launch_orientation_path("event_loop", reuse, legacy_render_offset, Self::new)
    }

    #[cfg(feature = "startup-orientation-reuse")]
    fn from_launch(controller: PortraitController, observer: GyroObserver, sequence: u64) -> Self {
        Self {
            controller,
            observer: Some(observer),
            attempted: true,
            snapshot_pending: false,
            seen_request: sequence,
            generation: 1,
        }
    }

    fn new(legacy_render_offset: u32) -> Self {
        Self {
            controller: PortraitController::new(legacy_render_offset),
            observer: None,
            attempted: false,
            snapshot_pending: false,
            seen_request: 0,
            generation: 0,
        }
    }

    fn retire_observer(&mut self) {
        if self.observer.take().is_some() {
            self.generation = self.generation.wrapping_add(1);
        }
        self.snapshot_pending = false;
        self.attempted = true;
    }

    fn pause(&mut self) {
        self.retire_observer();
        self.attempted = false;
    }

    fn input_gated(&self) -> bool {
        self.snapshot_pending
            || self
                .observer
                .as_ref()
                .is_some_and(|observer| observer.has_backlog() || !observer.is_synchronized())
    }

    fn ensure_active(
        &mut self,
        shared_request: &Mutex<OrientationRequest>,
        framebuffer: &Framebuffer,
    ) -> Result<bool, PlatformError> {
        let request = *shared_request.lock().map_err(|_| {
            PlatformError::Other("the native orientation request is unavailable".into())
        })?;
        let mut changed = self.apply_new_request(request, || framebuffer.portrait_rotation());
        if self.controller.calibrated() && !self.attempted {
            self.attempted = true;
            match GyroObserver::open() {
                Ok(Some(observer)) => {
                    self.observer = Some(observer);
                    self.generation = self.generation.wrapping_add(1);
                    self.snapshot_pending = true;
                }
                Ok(None) => {}
                Err(error) => log::warn!("native portrait observer is unavailable: {error}"),
            }
        }
        if self.snapshot_pending {
            changed |= self.refresh_snapshot(framebuffer)?;
        }
        Ok(changed)
    }

    fn apply_new_request(
        &mut self,
        request: OrientationRequest,
        rotation: impl FnOnce() -> io::Result<u32>,
    ) -> bool {
        if request.sequence == self.seen_request {
            return false;
        }
        self.seen_request = request.sequence;
        match rotation().and_then(|rotation| {
            self.controller
                .apply_request(request, rotation)
                .map_err(io::Error::other)
        }) {
            Ok(applied) => {
                self.pause();
                applied
            }
            Err(error) => {
                log::warn!("native portrait calibration was not applied: {error}");
                false
            }
        }
    }

    fn refresh_snapshot(&mut self, framebuffer: &Framebuffer) -> Result<bool, PlatformError> {
        let Some(observer) = self.observer.as_mut() else {
            self.snapshot_pending = false;
            return Ok(false);
        };
        let pose = match observer.snapshot() {
            Ok(pose) => {
                self.snapshot_pending = false;
                pose
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => {
                log::warn!("native portrait snapshot is unavailable: {error}");
                self.retire_observer();
                return Ok(false);
            }
        };
        self.observe_pose(pose, framebuffer)
    }

    fn poll(&mut self, framebuffer: &Framebuffer) -> Result<bool, PlatformError> {
        if self.snapshot_pending {
            return self.refresh_snapshot(framebuffer);
        }
        let Some(observer) = self.observer.as_mut() else {
            return Ok(false);
        };
        let pose = match observer.poll() {
            Ok(pose) => pose,
            Err(error) => {
                log::warn!("native portrait event observer was retired: {error}");
                self.retire_observer();
                return Ok(false);
            }
        };
        self.observe_pose(pose, framebuffer)
    }

    fn observe_pose(
        &mut self,
        pose: Option<crate::gyro::NativePortrait>,
        framebuffer: &Framebuffer,
    ) -> Result<bool, PlatformError> {
        self.observe_pose_with(pose, || framebuffer.portrait_rotation())
    }

    fn observe_pose_with(
        &mut self,
        pose: Option<crate::gyro::NativePortrait>,
        rotation: impl FnOnce() -> io::Result<u32>,
    ) -> Result<bool, PlatformError> {
        let Some(pose) = pose else { return Ok(false) };
        let raw_rotation = match rotation() {
            Ok(rotation) => rotation,
            Err(error) => {
                log::warn!("optional native portrait scanout is unavailable: {error}");
                self.retire_observer();
                return Ok(false);
            }
        };
        match self.controller.observe(pose.into(), raw_rotation) {
            Ok(changed) => Ok(changed),
            Err(error) => {
                log::warn!("optional native portrait observation was ignored: {error}");
                self.retire_observer();
                Ok(false)
            }
        }
    }
}

fn portrait_window_size(width: u32, height: u32, render_rotation: u32) -> slint::PhysicalSize {
    if render_rotation.is_multiple_of(180) {
        slint::PhysicalSize::new(width, height)
    } else {
        slint::PhysicalSize::new(height, width)
    }
}

fn begin_presentation_transition(
    input: &mut Option<TouchInput>,
    generation: &mut u64,
    window: &MinimalSoftwareWindow,
) -> Result<(), PlatformError> {
    if let Some(input) = input.as_mut() {
        let _ = input.cancel_and_drain(window).map_err(|error| {
            PlatformError::Other(format!(
                "failed to cancel the previous presentation input: {error}"
            ))
        })?;
    }
    *generation = generation.wrapping_add(1);
    Ok(())
}

fn pause_native_inputs(
    control: &ManagedSleepControl,
    input: &mut Option<TouchInput>,
    portrait: &mut PortraitRuntime,
    generation: &mut u64,
    window: &MinimalSoftwareWindow,
    prepare_display: impl FnOnce() -> Result<(), PlatformError>,
) -> Result<bool, PlatformError> {
    let had_input = input.is_some();
    if control.requested() {
        // Close the observer before the input-release acknowledgement can escape.
        portrait.pause();
    }
    let paused = pause_managed_input(
        control,
        input,
        |input| input.cancel(window),
        prepare_display,
    )?;
    if had_input && input.is_none() {
        *generation = generation.wrapping_add(1);
    }
    Ok(paused)
}

fn prepare_native_display(
    framebuffer: &mut Framebuffer,
    renderer: &mut GrayRenderer,
    rgb: &[Rgb8Pixel],
    raw_image_regions: &[PhysicalImageRegion],
    initial_scene_pending: bool,
) -> Result<(), PlatformError> {
    framebuffer
        .require_known_dithering_delivery()
        .map_err(y4_platform_error)?;
    if raw_image_regions.is_empty() {
        framebuffer.wait_for_update_complete();
    } else {
        framebuffer
            .wait_for_raw_update_complete_checked()
            .map_err(y4_platform_error)?;
    }
    let software_inverse = framebuffer.prepare_native_snapshot().map_err(|error| {
        PlatformError::Other(format!(
            "failed to restore native framebuffer mode for sleep: {error}"
        ))
    })?;
    let mode = GrayMode {
        dark_mode: software_inverse,
        ..renderer.mode()
    };
    if initial_scene_pending {
        framebuffer.fill(mode.paper());
        renderer.set_applied_mode(mode);
    } else if rgb.is_empty() {
        // The last frame was rendered line-by-line straight into `/dev/fb0`.
        // Only invert the existing 8bpp pixels in place if the native sleep
        // snapshot flipped dark-mode polarity.
        if mode.dark_mode != renderer.mode().dark_mode {
            let panel_width = framebuffer.width as usize;
            let panel_height = framebuffer.height as usize;
            let _ = framebuffer.with_8bpp_rows(0..panel_height, |fb_slice, stride| {
                for row in 0..panel_height {
                    let start = row * stride;
                    for pixel in &mut fb_slice[start..start + panel_width] {
                        *pixel = !*pixel;
                    }
                }
            });
        }
        renderer.set_applied_mode(mode);
    } else {
        renderer.write_frame_to_framebuffer(
            framebuffer,
            rgb,
            None,
            mode,
            true,
            raw_image_regions,
        );
    }
    framebuffer.yield_native_display();
    // Baseline metadata and raw pixels now describe the same physical frame.
    // The guard captures after Suspended; no extra panel refresh is necessary.
    Ok(())
}

fn observe_native_display(
    framebuffer: &mut Framebuffer,
    control: &NightModeControl,
) -> Result<(), PlatformError> {
    framebuffer.observe_native_night_mode().map_err(|error| {
        PlatformError::Other(format!(
            "failed to observe native framebuffer mode on wake: {error}"
        ))
    })?;
    control.observe_native_baseline(framebuffer.native_output_inverted());
    Ok(())
}

fn resume_native_input(
    control: &ManagedSleepControl,
    input: &mut Option<TouchInput>,
    generation: &mut u64,
    width: u32,
    height: u32,
) -> Result<bool, PlatformError> {
    let resumed = begin_managed_resume(control, input, || TouchInput::open(width, height))
        .map_err(|error| PlatformError::Other(format!("failed to restore touch input: {error}")))?;
    if resumed {
        *generation = generation.wrapping_add(1);
    }
    Ok(resumed)
}

/// A completed pause must never retain an input owner. This gate is repeated
/// after callbacks because the main timer can request suspension mid-iteration.
fn pause_managed_input<T, E>(
    control: &ManagedSleepControl,
    input: &mut Option<T>,
    cancel: impl FnOnce(&mut T),
    prepare_display: impl FnOnce() -> Result<(), E>,
) -> Result<bool, E> {
    if !control.requested() {
        return Ok(false);
    }
    if input.is_some() || !control.suspended() {
        control.begin_transition();
        if !control.requested() {
            if input.is_some() {
                control.acknowledge_running();
            } else {
                control.acknowledge_suspended();
            }
            return Ok(false);
        }
        // Once display preparation starts, a reversed request must still drop
        // input and finish this handoff. Resume then uses the full-frame ACK.
        if let Err(error) = prepare_display() {
            if let Some(mut contact) = input.take() {
                cancel(&mut contact);
                drop(contact);
            }
            control.terminate();
            return Err(error);
        }
        if let Some(mut contact) = input.take() {
            cancel(&mut contact);
            drop(contact);
        }
        control.acknowledge_suspended();
    }
    Ok(true)
}

/// Keep Resuming observable while input is open but its retained RGB has not
/// yet replaced the native screen. A failed open terminates the handoff.
fn begin_managed_resume<T, E>(
    control: &ManagedSleepControl,
    input: &mut Option<T>,
    open: impl FnOnce() -> Result<T, E>,
) -> Result<bool, E> {
    if control.requested() || !control.suspended() || input.is_some() {
        return Ok(false);
    }
    control.begin_transition();
    if control.requested() {
        control.acknowledge_suspended();
        return Ok(false);
    }
    match open() {
        Ok(contact) => {
            *input = Some(contact);
            Ok(true)
        }
        Err(error) => {
            control.terminate();
            Err(error)
        }
    }
}

fn duration_to_ms(d: Duration) -> libc::c_int {
    // Round up to at least 1 ms. A timeout of 0 makes poll skip the wait
    // entirely, which would spin the CPU if a tiny timer kept re-firing.
    d.as_millis().clamp(1, libc::c_int::MAX as u128) as libc::c_int
}

impl Drop for KindlePlatform {
    fn drop(&mut self) {
        self.quit_flag.store(true, Ordering::SeqCst);
    }
}

pub(crate) fn splash_render_offset(
    framebuffer: &Framebuffer,
    launch: Option<(NativePortraitOrientation, u32)>,
) -> (u32, Option<GyroObserver>) {
    #[cfg(feature = "startup-orientation-reuse")]
    let reuse = || {
        let (mapping, observer, path) = confirmed_launch_mapping(
            launch,
            || framebuffer.portrait_rotation(),
            || {
                let observer = GyroObserver::open().ok()??;
                let pose = observer.current_pose().ok()??;
                Some((pose.into(), observer))
            },
            #[cfg(feature = "startup-orientation-reconcile")]
            |observer| observer.current_pose().ok().flatten().map(Into::into),
            #[cfg(not(feature = "startup-orientation-reconcile"))]
            |_| None,
        )?;
        Some(((mapping.render_offset(), Some(observer)), path))
    };
    #[cfg(not(feature = "startup-orientation-reuse"))]
    let reuse = || {
        let _ = (framebuffer, launch);
        None
    };
    resolve_launch_orientation_path("splash", reuse, legacy_render_offset, |offset| {
        (offset, None)
    })
}

#[cfg(feature = "startup-orientation-reuse")]
fn acquire_launch_observer<Observer>(
    handed_off: Option<Observer>,
    still_valid: impl FnOnce(&Observer) -> bool,
    open_fresh: impl FnOnce() -> Option<Observer>,
) -> Option<Observer> {
    if let Some(observer) = handed_off {
        if still_valid(&observer) {
            return Some(observer);
        }
        drop(observer);
    }
    open_fresh()
}

#[cfg(feature = "startup-orientation-reuse")]
fn confirmed_launch_mapping<Resource>(
    launch: Option<(NativePortraitOrientation, u32)>,
    mut rotation: impl FnMut() -> io::Result<u32>,
    snapshot: impl FnOnce() -> Option<(NativePortraitOrientation, Resource)>,
    confirm: impl FnOnce(&Resource) -> Option<NativePortraitOrientation>,
) -> Option<(PortraitMapping, Resource, LaunchOrientationPath)> {
    let (scanout, expected_rotation) = launch?;
    if expected_rotation > 3 || rotation().ok()? != expected_rotation {
        return None;
    }
    let (holding, resource) = snapshot()?;
    let path = if holding == scanout {
        LaunchOrientationPath::Reused
    } else {
        #[cfg(feature = "startup-orientation-reconcile")]
        {
            if rotation().ok()? != expected_rotation || confirm(&resource)? != holding {
                return None;
            }
            LaunchOrientationPath::Reconciled
        }
        #[cfg(not(feature = "startup-orientation-reconcile"))]
        {
            let _ = confirm;
            return None;
        }
    };
    if rotation().ok()? != expected_rotation {
        return None;
    }
    Some((PortraitMapping { holding, scanout }, resource, path))
}

#[cfg(feature = "startup-orientation-reuse")]
fn confirmed_event_loop_launch<Observer>(
    launch: OrientationRequest,
    current: impl FnOnce() -> Option<OrientationRequest>,
    mut rotation: impl FnMut() -> io::Result<u32>,
    snapshot: impl FnOnce() -> Option<(NativePortraitOrientation, Observer)>,
    confirm: impl FnOnce(&Observer) -> Option<NativePortraitOrientation>,
) -> Option<(PortraitController, Observer, LaunchOrientationPath)> {
    let calibration = launch.calibration?;
    let anchor = calibration.raw_rotation;
    if launch.sequence != 1
        || calibration.holding != calibration.scanout
        || anchor > 3
        || rotation().ok()? != anchor
    {
        return None;
    }
    let (holding, observer) = snapshot()?;
    let path = if holding == calibration.holding {
        LaunchOrientationPath::Reused
    } else {
        #[cfg(feature = "startup-orientation-reconcile")]
        {
            if rotation().ok()? != anchor || confirm(&observer)? != holding {
                return None;
            }
            LaunchOrientationPath::Reconciled
        }
        #[cfg(not(feature = "startup-orientation-reconcile"))]
        {
            let _ = confirm;
            return None;
        }
    };
    if rotation().ok()? != anchor {
        return None;
    }
    if current()? != launch {
        return None;
    }
    let mut controller = PortraitController::new(0);
    controller
        .apply_request(launch, anchor)
        .ok()?
        .then_some(())?;
    #[cfg(feature = "startup-orientation-reconcile")]
    if path == LaunchOrientationPath::Reconciled {
        controller.observe(holding, anchor).ok()?.then_some(())?;
    }
    Some((controller, observer, path))
}

fn legacy_render_offset() -> Result<u32, OrientationQueryError> {
    if !has_accelerometer() {
        return Err(OrientationQueryError::Unavailable);
    }
    // Under the managed launcher, awesome (which hosts com.lab126.winmgr) is
    // already SIGSTOP'd before the application starts; querying it over LIPC
    // can only hang until ORIENTATION_TIMEOUT (500 ms).
    if std::env::var_os("WEREAD_LAUNCH_CONTEXT_DIR").is_some() {
        return Err(OrientationQueryError::Unavailable);
    }
    let mut command = Command::new("lipc-get-prop");
    command.args(["com.lab126.winmgr", "accelerometer"]);
    query_render_offset(&mut command, ORIENTATION_TIMEOUT)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OrientationQueryError {
    Unavailable,
    TimedOut,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LaunchOrientationPath {
    Reused,
    #[cfg(feature = "startup-orientation-reconcile")]
    Reconciled,
}

impl LaunchOrientationPath {
    fn phase(self) -> &'static str {
        match self {
            Self::Reused => "reused",
            #[cfg(feature = "startup-orientation-reconcile")]
            Self::Reconciled => "reconciled",
        }
    }
}

fn resolve_launch_orientation<Value>(
    site: &'static str,
    reuse: impl FnOnce() -> Option<Value>,
    query: impl FnOnce() -> Result<u32, OrientationQueryError>,
    from_legacy: impl FnOnce(u32) -> Value,
) -> Value {
    resolve_launch_orientation_path(
        site,
        || reuse().map(|value| (value, LaunchOrientationPath::Reused)),
        query,
        from_legacy,
    )
}

fn resolve_launch_orientation_path<Value>(
    site: &'static str,
    reuse: impl FnOnce() -> Option<(Value, LaunchOrientationPath)>,
    query: impl FnOnce() -> Result<u32, OrientationQueryError>,
    from_legacy: impl FnOnce(u32) -> Value,
) -> Value {
    crate::startup_timing::mark_orientation(site, "begin");
    if let Some((value, path)) = reuse() {
        crate::startup_timing::mark_orientation(site, path.phase());
        return value;
    }
    let result = query();
    let outcome = match result {
        Ok(_) => "success",
        Err(OrientationQueryError::Unavailable) => "unavailable",
        Err(OrientationQueryError::TimedOut) => "timeout",
        Err(OrientationQueryError::Failed) => "failed",
    };
    crate::startup_timing::mark_orientation(site, outcome);
    from_legacy(result.unwrap_or(0))
}

fn parse_render_offset(output: &[u8]) -> Option<u32> {
    match output.trim_ascii() {
        b"U" => Some(0),
        b"D" => Some(180),
        _ => None,
    }
}

fn query_render_offset(
    command: &mut Command,
    timeout: Duration,
) -> Result<u32, OrientationQueryError> {
    // This bounds normal userspace protocol polling; it is not a hard deadline
    // on kernel process operations such as spawn, kill, or child reaping.
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(OrientationQueryError::Failed)?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => OrientationQueryError::Unavailable,
            _ => OrientationQueryError::Failed,
        })?;
    let result = read_render_offset(&mut child, deadline);
    retire_orientation_child(child);
    result
}

fn read_render_offset(child: &mut Child, deadline: Instant) -> Result<u32, OrientationQueryError> {
    let mut stdout = child.stdout.take().ok_or(OrientationQueryError::Failed)?;
    set_orientation_pipe_nonblocking(stdout.as_raw_fd())
        .map_err(|_| OrientationQueryError::Failed)?;
    // Reserve one extra byte so an overlong, truncated reply cannot be accepted.
    let mut bytes = [0u8; 17];
    let mut length = 0;
    let mut eof = false;
    loop {
        if Instant::now() >= deadline {
            return Err(OrientationQueryError::TimedOut);
        }
        if !eof {
            match stdout.read(&mut bytes[length..]) {
                Ok(0) => eof = true,
                Ok(count) => {
                    length += count;
                    if length == bytes.len() {
                        return Err(OrientationQueryError::Failed);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(OrientationQueryError::Failed),
            }
        }
        if let Some(status) = child
            .try_wait()
            .map_err(|_| OrientationQueryError::Failed)?
        {
            if !status.success() {
                return Err(OrientationQueryError::Failed);
            }
            // A descendant can inherit stdout after the direct child exits.
            // Require EOF under the same deadline rather than a blocking read.
            if eof {
                return parse_render_offset(&bytes[..length]).ok_or(OrientationQueryError::Failed);
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining.min(ORIENTATION_POLL));
    }
}

fn set_orientation_pipe_nonblocking(descriptor: RawFd) -> io::Result<()> {
    // SAFETY: descriptor is the owned child stdout pipe and both fcntl requests
    // use integer flags, with no pointer arguments or change in fd ownership.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn retire_orientation_child(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod initial_frame_tests {
    use super::*;
    use crate::startup_timing::FirstDraw;

    struct Observer {
        waiting: bool,
        qualifies: bool,
        events: Rc<RefCell<Vec<&'static str>>>,
    }

    impl StartupFrameObserver for Observer {
        fn prepare(&mut self) -> StartupFrameReadiness {
            self.events.borrow_mut().push("prepare");
            if std::mem::take(&mut self.waiting) {
                StartupFrameReadiness::Waiting
            } else {
                StartupFrameReadiness::Ready
            }
        }

        fn confirm_draw(&self) -> bool {
            self.events.borrow_mut().push("confirm");
            self.qualifies
        }

        fn submitted(self: Box<Self>) {
            self.events.borrow_mut().push("submitted");
        }
    }

    #[test]
    fn library_frame_checks_only_the_complete_draw_and_emits_only_after_accepted_send() {
        for (complete, qualifies, accepted, expected) in [
            (false, true, true, vec!["prepare", "prepare", "send"]),
            (
                true,
                false,
                true,
                vec!["prepare", "prepare", "confirm", "send"],
            ),
            (
                true,
                true,
                false,
                vec!["prepare", "prepare", "confirm", "send"],
            ),
            (
                true,
                true,
                true,
                vec!["prepare", "prepare", "confirm", "send", "submitted"],
            ),
        ] {
            let events = Rc::new(RefCell::new(Vec::new()));
            let mut observer: Option<Box<dyn StartupFrameObserver>> = Some(Box::new(Observer {
                waiting: true,
                qualifies,
                events: events.clone(),
            }));
            assert!(prepare_startup_frame(&mut observer, || true).is_none());
            let target = prepare_startup_frame(&mut observer, || true);
            assert!(observer.is_none());
            let result = submit_startup_frame(
                target,
                || complete,
                || {
                    events.borrow_mut().push("send");
                    accepted.then_some(()).ok_or(())
                },
            );
            assert_eq!(result.is_ok(), accepted);
            assert_eq!(*events.borrow(), expected);
            assert!(
                prepare_startup_frame(&mut observer, || panic!("a later frame was inspected"))
                    .is_none()
            );
            submit_startup_frame(
                observer,
                || panic!("there is no remaining request"),
                || Ok::<_, ()>(()),
            )
            .unwrap();
            assert_eq!(*events.borrow(), expected);
        }
    }

    #[test]
    fn library_frame_skipped_draw_keeps_the_request_for_the_first_complete_natural_frame() {
        std::thread::spawn(|| {
            use slint::ComponentHandle;

            slint::slint! {
                export component FrameFixture inherits Window {
                    in property <bool> ready;
                    background: ready ? black : white;
                }
            }
            struct TestPlatform(Rc<MinimalSoftwareWindow>);
            impl Platform for TestPlatform {
                fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                    Ok(self.0.clone())
                }
            }
            let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
            slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();
            let events = Rc::new(RefCell::new(Vec::new()));
            let mut observer: Option<Box<dyn StartupFrameObserver>> = Some(Box::new(Observer {
                waiting: true,
                qualifies: true,
                events: events.clone(),
            }));
            assert!(!window.draw_if_needed(|_| panic!("a skipped draw must not inspect a model")));
            let ui = FrameFixture::new().unwrap();
            window.set_size(slint::PhysicalSize::new(64, 64));
            ui.show().unwrap();
            let mut pixels = vec![Rgb8Pixel::default(); 64 * 64];
            assert!(window.draw_if_needed(|renderer| {
                assert!(prepare_startup_frame(&mut observer, || true).is_none());
                renderer.render(&mut pixels, 64);
            }));
            assert!(observer.is_some());
            ui.set_ready(true);
            let mut receipt = None;
            assert!(window.draw_if_needed(|renderer| {
                receipt = prepare_startup_frame(&mut observer, || true);
                assert!(receipt.is_some());
                renderer.set_repaint_buffer_type(RepaintBufferType::NewBuffer);
                let dirty = renderer.render(&mut pixels, 64);
                assert_eq!(dirty.bounding_box_size(), slint::PhysicalSize::new(64, 64));
                renderer.set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
            }));
            submit_startup_frame(
                receipt,
                || ui.get_ready(),
                || {
                    events.borrow_mut().push("send");
                    Ok::<_, ()>(())
                },
            )
            .unwrap();
            assert_eq!(
                *events.borrow(),
                ["prepare", "prepare", "confirm", "send", "submitted"]
            );
        })
        .join()
        .unwrap();
    }

    #[test]
    fn first_draw_trace_pairs_a_real_rotated_slint_draw_with_its_accepted_submission() {
        use slint::ComponentHandle;

        const CHILD: &str = "WEREAD_TEST_REAL_DRAW_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let thread = std::thread::current();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", thread.name().unwrap(), "--nocapture"])
                .env(CHILD, "1")
                .env("WEREAD_STARTUP_TIMING", "1")
                .output()
                .unwrap();
            let errors = String::from_utf8(output.stderr).unwrap();
            assert!(output.status.success(), "{errors}");
            let marks: Vec<_> = errors
                .lines()
                .filter(|line| line.starts_with("WEREAD_STARTUP "))
                .map(|line| {
                    let (time, stage) = line
                        .strip_prefix("WEREAD_STARTUP ")
                        .unwrap()
                        .split_once(' ')
                        .unwrap();
                    let (seconds, nanos) = time.split_once('.').unwrap();
                    assert_eq!(nanos.len(), 9);
                    (
                        (
                            seconds.parse::<u64>().unwrap(),
                            nanos.parse::<u32>().unwrap(),
                        ),
                        stage,
                    )
                })
                .collect();
            assert_eq!(marks.len(), 2);
            assert_eq!(marks[0].1, "first_application_frame_draw_begin_rot180");
            assert_eq!(marks[1].1, "first_application_frame_send");
            assert!(marks[0].0 < marks[1].0);
            return;
        }
        slint::slint! {
            export component Scene inherits Window {
                background: black;
                Rectangle { x: 0px; y: 0px; width: 8px; height: 8px; background: white; }
            }
        }
        struct TestPlatform(Rc<MinimalSoftwareWindow>);
        impl Platform for TestPlatform {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(self.0.clone())
            }
        }
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(TestPlatform(window.clone()))).unwrap();
        assert!(!window.draw_if_needed(|_| panic!("no frame is eligible yet")));
        crate::startup_timing::update_submitted(None);
        let ui = Scene::new().unwrap();
        window.set_size(slint::PhysicalSize::new(64, 64));
        ui.show().unwrap();
        let mut pixels = vec![Rgb8Pixel::default(); 64 * 64];
        let mut draw = None;
        assert!(window.draw_if_needed(|renderer| {
            let rotation = RenderingRotation::Rotate180;
            renderer.set_rendering_rotation(rotation);
            draw = FirstDraw::begin(true, 0, rotation);
            let dirty = renderer.render(&mut pixels, 64);
            assert_eq!(dirty.bounding_box_size(), slint::PhysicalSize::new(64, 64));
        }));
        assert_eq!(pixels.first().unwrap().r, 0);
        assert_eq!(pixels.last().unwrap().r, 255);
        crate::startup_timing::arm_first_application_frame();
        let draw = draw.unwrap();
        submit_startup_frame(
            None,
            || true,
            || {
                crate::startup_timing::update_submitted(Some(&draw));
                Ok::<_, ()>(())
            },
        )
        .unwrap();
        crate::startup_timing::update_submitted(None);
    }

    #[test]
    fn library_frame_nonordinary_presentation_drops_the_request_without_sampling() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut observer: Option<Box<dyn StartupFrameObserver>> = Some(Box::new(Observer {
            waiting: false,
            qualifies: true,
            events: events.clone(),
        }));
        assert!(prepare_startup_frame(&mut observer, || false).is_none());
        assert!(prepare_startup_frame(&mut observer, || panic!()).is_none());
        assert!(events.borrow().is_empty());
    }
}

#[cfg(test)]
mod image_scene_tests {
    use super::*;
    use crate::dithering::RawImageRegion;

    #[test]
    fn native_snapshots_keep_the_actual_scene_when_the_next_model_is_only_pending() {
        let control = DitheringControl::new(true);
        let image = RawImageRegion {
            x: 1,
            y: 2,
            width: 3,
            height: 2,
        };
        control.publish(vec![image]).unwrap();
        let actual = RenderedImageScene::capture(&control.snapshot().unwrap(), (8, 6), 180);
        assert_eq!(actual.regions.len(), 1);
        assert_eq!(
            actual.regions[0].region,
            RawImageRegion {
                x: 4,
                y: 2,
                width: 3,
                height: 2,
            }
        );
        assert_eq!(actual.regions[0].image_local(4, 2), Some((2, 1)));
        control.publish(Vec::new()).unwrap();
        let pending_cover = control.snapshot().unwrap();
        assert_ne!(actual.revision, pending_cover.revision);
        assert_eq!(actual.regions[0].source, image);
        let rendered_cover = RenderedImageScene::capture(&pending_cover, (8, 6), 0);
        assert!(rendered_cover.regions.is_empty());
        control.publish(vec![image]).unwrap();
        // A pending wake model cannot change the cover already in canonical RGB.
        assert!(rendered_cover.regions.is_empty());
        let rendered_wake = RenderedImageScene::capture(&control.snapshot().unwrap(), (8, 6), 180);
        assert_eq!(rendered_wake.regions, actual.regions);
    }

    #[test]
    fn image_refresh_routing_keeps_outside_ui_updates_on_their_original_waveform() {
        let control = DitheringControl::new(true);
        control
            .publish(vec![RawImageRegion {
                x: 1,
                y: 2,
                width: 3,
                height: 2,
            }])
            .unwrap();
        let scene = RenderedImageScene::capture(&control.snapshot().unwrap(), (8, 6), 180);
        // The displayed image is x=4..7, y=2..4 after rotation. Its old source
        // coordinates must never route a footer or paragraph through Y4.
        for waveform in [
            RefreshWaveform::Auto,
            RefreshWaveform::Du,
            RefreshWaveform::A2,
        ] {
            for region in [
                PhysicalRect {
                    x: 0,
                    y: 0,
                    width: 8,
                    height: 1,
                },
                PhysicalRect {
                    x: 0,
                    y: 5,
                    width: 8,
                    height: 1,
                },
                PhysicalRect {
                    x: 1,
                    y: 2,
                    width: 2,
                    height: 2,
                },
                PhysicalRect {
                    x: 7,
                    y: 2,
                    width: 1,
                    height: 2,
                },
                PhysicalRect {
                    x: 4,
                    y: 4,
                    width: 3,
                    height: 1,
                },
            ] {
                let refresh = ResolvedRefresh {
                    region,
                    waveform,
                    flashing: false,
                };
                let original = refresh;
                assert!(!raw_images_intersect_refresh(
                    refresh.region,
                    &scene.regions
                ));
                assert_eq!(refresh, original);
            }
        }
    }

    #[test]
    fn crossing_an_image_edge_or_overlapping_image_regions_uses_the_raw_route() {
        let control = DitheringControl::new(true);
        control
            .publish(vec![
                RawImageRegion {
                    x: 1,
                    y: 2,
                    width: 3,
                    height: 2,
                },
                RawImageRegion {
                    x: 2,
                    y: 1,
                    width: 3,
                    height: 3,
                },
            ])
            .unwrap();
        let scene = RenderedImageScene::capture(&control.snapshot().unwrap(), (8, 6), 0);
        for region in [
            PhysicalRect {
                x: 0,
                y: 2,
                width: 2,
                height: 1,
            },
            PhysicalRect {
                x: 3,
                y: 2,
                width: 2,
                height: 1,
            },
            PhysicalRect {
                x: 2,
                y: 0,
                width: 1,
                height: 2,
            },
            PhysicalRect {
                x: 4,
                y: 3,
                width: 2,
                height: 2,
            },
        ] {
            assert!(raw_images_intersect_refresh(region, &scene.regions));
        }
        assert!(!raw_images_intersect_refresh(
            PhysicalRect {
                x: 5,
                y: 1,
                width: 1,
                height: 3
            },
            &scene.regions,
        ));
    }

    #[test]
    fn full_updates_include_raw_images_but_empty_or_absent_regions_do_not() {
        let control = DitheringControl::new(true);
        control
            .publish(vec![RawImageRegion {
                x: 1,
                y: 2,
                width: 3,
                height: 2,
            }])
            .unwrap();
        let scene = RenderedImageScene::capture(&control.snapshot().unwrap(), (8, 6), 180);
        let full = full_image_refresh(8, 6);
        assert!(raw_images_intersect_refresh(full.region, &scene.regions));
        assert_eq!(full.waveform, RefreshWaveform::Gc16);
        assert!(full.flashing);
        assert!(!raw_images_intersect_refresh(full.region, &[]));
        for region in [
            PhysicalRect {
                x: 5,
                y: 3,
                width: 0,
                height: 1,
            },
            PhysicalRect {
                x: 5,
                y: 3,
                width: 1,
                height: 0,
            },
        ] {
            assert!(!raw_images_intersect_refresh(region, &scene.regions));
        }
    }
}

#[cfg(test)]
mod managed_sleep_tests {
    use super::{begin_managed_resume, pause_managed_input as pause_with_display};
    use crate::managed_sleep::{ManagedSleepControl, ManagedSleepState};
    use std::{cell::RefCell, rc::Rc};

    struct InputOwner(Rc<RefCell<Vec<&'static str>>>);
    impl Drop for InputOwner {
        fn drop(&mut self) {
            self.0.borrow_mut().push("release-input");
        }
    }

    fn pause_managed_input<T>(
        control: &ManagedSleepControl,
        input: &mut Option<T>,
        cancel: impl FnOnce(&mut T),
    ) -> bool {
        pause_with_display(control, input, cancel, || Ok::<_, ()>(())).unwrap()
    }

    #[test]
    fn ordinary_night_requests_keep_the_input_owner_and_running_ack() {
        use crate::render_control::{NightModeControl, RenderHandle};
        use std::sync::{Arc, atomic::AtomicBool};
        let control = Arc::new(ManagedSleepControl::default());
        let wake = crate::wakeup::make_wakeup().unwrap();
        let handle = RenderHandle {
            night_mode: Arc::new(NightModeControl::default()),
            managed_sleep: control.clone(),
            sleep_presentation: Arc::new(
                crate::sleep_presentation::SleepPresentationControl::default(),
            ),
            dithering: Arc::new(crate::dithering::DitheringControl::default()),
            frame_spec: Arc::new(std::sync::Mutex::new(None)),
            prerendered_frame: Arc::new(std::sync::Mutex::new(None)),
            touch_pending: Arc::new(AtomicBool::new(false)),
            wake: wake.write,
            quit: Arc::new(AtomicBool::new(false)),
        };
        let observed = Rc::new(RefCell::new(Vec::new()));
        let mut input = Some(InputOwner(observed.clone()));
        for desired in [true, false, true] {
            handle.set_night_mode(desired).unwrap();
            assert!(
                !pause_with_display(
                    &control,
                    &mut input,
                    |_| panic!("An ordinary theme request cannot cancel input"),
                    || -> Result<(), ()> {
                        panic!("An ordinary theme request cannot hand off display")
                    },
                )
                .unwrap()
            );
            assert!(input.is_some());
            assert!(observed.borrow().is_empty());
            assert_eq!(control.state(), ManagedSleepState::Running);
        }
    }

    #[test]
    fn native_display_preparation_precedes_release_and_suspended_ack() {
        let control = ManagedSleepControl::default();
        let observed = Rc::new(RefCell::new(Vec::new()));
        let mut input = Some(InputOwner(observed.clone()));
        control.request(true);
        assert!(
            pause_with_display(
                &control,
                &mut input,
                |_| observed.borrow_mut().push("cancel-pointer"),
                || {
                    assert_eq!(control.state(), ManagedSleepState::Suspending);
                    observed.borrow_mut().push("restore-baseline-and-raw");
                    // A concurrent wake must not skip the full-frame resume path.
                    control.request(false);
                    Ok::<_, ()>(())
                },
            )
            .unwrap()
        );
        assert_eq!(
            &*observed.borrow(),
            &[
                "restore-baseline-and-raw",
                "cancel-pointer",
                "release-input"
            ]
        );
        assert_eq!(control.state(), ManagedSleepState::Resuming);
        assert!(control.suspended());
        assert!(
            begin_managed_resume(&control, &mut input, || Ok::<_, ()>(InputOwner(
                observed.clone()
            )))
            .unwrap()
        );
        assert_eq!(control.state(), ManagedSleepState::Resuming);
        control.acknowledge_running();
        assert_eq!(control.state(), ManagedSleepState::Running);
    }

    #[test]
    fn failed_native_display_preparation_releases_input_without_a_sleep_ack() {
        let control = ManagedSleepControl::default();
        let observed = Rc::new(RefCell::new(Vec::new()));
        let mut input = Some(InputOwner(observed.clone()));
        control.request(true);
        assert_eq!(
            pause_with_display(
                &control,
                &mut input,
                |_| observed.borrow_mut().push("cancel-pointer"),
                || Err("Synthetic native-mode restoration failure"),
            ),
            Err("Synthetic native-mode restoration failure")
        );
        assert!(input.is_none());
        assert!(!control.suspended());
        assert_eq!(control.state(), ManagedSleepState::Terminated);
        assert_eq!(&*observed.borrow(), &["cancel-pointer", "release-input"]);
    }

    #[test]
    fn suspended_input_is_released_before_ack_and_repeated_gates_do_not_draw() {
        let control = ManagedSleepControl::default();
        let observed = Rc::new(RefCell::new(Vec::new()));
        let mut input = Some(InputOwner(observed.clone()));
        control.request(true);
        let paused = pause_managed_input(&control, &mut input, |_| {
            assert_eq!(control.state(), ManagedSleepState::Suspending);
            observed.borrow_mut().push("cancel-pointer");
        });
        assert!(paused);
        assert!(input.is_none());
        assert_eq!(&*observed.borrow(), &["cancel-pointer", "release-input"]);
        assert_eq!(control.state(), ManagedSleepState::Suspended);
        for _ in 0..4 {
            if !pause_managed_input(&control, &mut input, |_| panic!("No contact remains")) {
                observed.borrow_mut().push("draw");
            }
        }
        assert_eq!(&*observed.borrow(), &["cancel-pointer", "release-input"]);
    }

    #[test]
    fn a_reopened_input_waits_for_the_frame_ack_and_can_be_suspended_again() {
        let control = ManagedSleepControl::default();
        let observed = Rc::new(RefCell::new(Vec::new()));
        let mut input = Some(InputOwner(observed.clone()));
        control.request(true);
        pause_managed_input(&control, &mut input, |_| {});
        control.request(false);
        assert!(
            begin_managed_resume(&control, &mut input, || {
                assert_eq!(control.state(), ManagedSleepState::Resuming);
                Ok::<_, ()>(InputOwner(observed.clone()))
            })
            .unwrap()
        );
        assert_eq!(control.state(), ManagedSleepState::Resuming);
        assert!(
            !begin_managed_resume(&control, &mut input, || -> Result<InputOwner, ()> {
                panic!("An input owner must not be opened twice")
            })
            .unwrap()
        );
        // A reversed request cannot claim suspension until the new owner drops.
        control.request(true);
        assert_eq!(control.state(), ManagedSleepState::Suspending);
        pause_managed_input(&control, &mut input, |_| {});
        assert_eq!(control.state(), ManagedSleepState::Suspended);
        assert_eq!(&*observed.borrow(), &["release-input", "release-input"]);
        control.request(false);
        assert!(
            begin_managed_resume(&control, &mut input, || {
                Ok::<_, ()>(InputOwner(observed.clone()))
            })
            .unwrap()
        );
        assert_eq!(control.state(), ManagedSleepState::Resuming);
        control.acknowledge_running();
        assert_eq!(control.state(), ManagedSleepState::Running);
        drop(input);
        assert_eq!(observed.borrow().len(), 3);
    }

    #[test]
    fn input_reacquisition_failure_terminates_without_a_retained_grab() {
        let control = ManagedSleepControl::default();
        let observed = Rc::new(RefCell::new(Vec::new()));
        let mut input = Some(InputOwner(observed.clone()));
        control.request(true);
        pause_managed_input(&control, &mut input, |_| {});
        control.request(false);
        assert_eq!(
            begin_managed_resume(&control, &mut input, || {
                Err::<InputOwner, _>("fixture-grab-failed")
            }),
            Err("fixture-grab-failed")
        );
        assert!(input.is_none());
        assert_eq!(control.state(), ManagedSleepState::Terminated);
        assert_eq!(&*observed.borrow(), &["release-input"]);
        assert!(!control.request(false));
    }
}

#[cfg(test)]
mod sleep_presentation_tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn a_full_sleep_frame_ack_follows_render_update_acceptance_and_completion() {
        let control = SleepPresentationControl::default();
        let token = control.request().unwrap();
        let observed = RefCell::new(Vec::new());
        finish_sleep_presentation(
            &control,
            token,
            true,
            || {
                assert!(!control.completed(token).unwrap());
                observed.borrow_mut().push("submit-full");
                Ok(())
            },
            || {
                assert!(!control.completed(token).unwrap());
                observed.borrow_mut().push("wait-complete");
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(&*observed.borrow(), &["submit-full", "wait-complete"]);
        assert!(control.completed(token).unwrap());
    }

    #[test]
    fn queued_or_failed_sleep_frames_cannot_publish_presentation_success() {
        let control = SleepPresentationControl::default();
        let token = control.request().unwrap();
        assert!(
            finish_sleep_presentation(
                &control,
                token,
                false,
                || panic!("An undrawn frame cannot submit an update"),
                || panic!("An undrawn frame cannot await an update"),
            )
            .is_err()
        );
        assert!(!control.completed(token).unwrap());
        assert!(
            finish_sleep_presentation(
                &control,
                token,
                true,
                || Err(io::Error::other("synthetic EPDC update rejection")),
                || panic!("A rejected update cannot be awaited"),
            )
            .is_err()
        );
        assert!(!control.completed(token).unwrap());
        assert!(
            finish_sleep_presentation(
                &control,
                token,
                true,
                || Ok(()),
                || Err(io::Error::other("synthetic completion failure")),
            )
            .is_err()
        );
        assert!(!control.completed(token).unwrap());
    }

    #[test]
    fn a_request_issued_during_the_update_needs_its_own_later_full_frame() {
        let control = SleepPresentationControl::default();
        let captured = control.request().unwrap();
        let later = RefCell::new(None);
        finish_sleep_presentation(
            &control,
            captured,
            true,
            || {
                *later.borrow_mut() = Some(control.request().unwrap());
                Ok(())
            },
            || Ok(()),
        )
        .unwrap();
        let later = later.into_inner().unwrap();
        assert!(control.completed(captured).unwrap());
        assert!(!control.completed(later).unwrap());
        assert_eq!(control.pending().unwrap(), Some(later));
    }
}

#[cfg(test)]
mod active_orientation_runtime_tests {
    use super::*;
    use crate::gyro::NativePortrait;
    use crate::orientation::{NativePortraitOrientation, PortraitCalibration};

    #[test]
    fn a_written_frame_waits_for_synchronized_input_before_resuming() {
        use crate::managed_sleep::ManagedSleepState;
        let control = ManagedSleepControl::default();
        control.request(true);
        control.acknowledge_suspended();
        control.request(false);
        control.begin_transition();
        let mut gate = PostFrameInputGate::default();
        gate.finish_frame(TransitionDrain::Waiting, true, &control);
        assert!(gate.waiting && gate.resume_pending);
        assert_eq!(control.state(), ManagedSleepState::Resuming);
        gate.retry(TransitionDrain::Waiting, &control);
        assert_eq!(control.state(), ManagedSleepState::Resuming);
        gate.retry(TransitionDrain::Ready, &control);
        assert!(!gate.waiting && !gate.resume_pending);
        assert_eq!(control.state(), ManagedSleepState::Running);
        control.request(true);
        control.acknowledge_suspended();
        control.request(false);
        control.begin_transition();
        gate.finish_frame(TransitionDrain::Waiting, true, &control);
        control.request(true);
        gate.retry(TransitionDrain::Ready, &control);
        assert_eq!(control.state(), ManagedSleepState::Suspending);
        gate.clear();
        assert!(!gate.waiting && !gate.resume_pending);
    }

    #[test]
    fn optional_observation_failure_keeps_the_installed_runtime_mapping() {
        let mut runtime = PortraitRuntime::new(180);
        runtime
            .controller
            .apply_request(
                OrientationRequest {
                    sequence: 1,
                    calibration: Some(PortraitCalibration {
                        holding: NativePortraitOrientation::Up,
                        scanout: NativePortraitOrientation::Up,
                        raw_rotation: 3,
                    }),
                },
                3,
            )
            .unwrap();
        assert!(
            runtime
                .observe_pose_with(Some(NativePortrait::Down), || Ok(1))
                .unwrap()
        );
        let installed = (
            runtime.controller.render_offset(),
            runtime.controller.touch_offset(),
        );
        assert_eq!(installed, (0, 180));
        assert_eq!(
            runtime
                .observe_pose_with(Some(NativePortrait::Up), || {
                    Err(io::Error::other("Synthetic optional GETVAR failure"))
                })
                .unwrap(),
            false
        );
        assert_eq!(
            (
                runtime.controller.render_offset(),
                runtime.controller.touch_offset()
            ),
            installed
        );
        assert!(runtime.attempted);
        assert_eq!(
            runtime
                .observe_pose_with(Some(NativePortrait::Up), || Ok(0))
                .unwrap(),
            false
        );
        assert_eq!(
            (
                runtime.controller.render_offset(),
                runtime.controller.touch_offset()
            ),
            installed
        );
        runtime.pause();
        assert!(!runtime.attempted);
        assert!(
            runtime
                .observe_pose_with(Some(NativePortrait::Up), || Ok(3))
                .unwrap()
        );
        assert_eq!(
            (
                runtime.controller.render_offset(),
                runtime.controller.touch_offset()
            ),
            (0, 0)
        );
        assert!(
            !runtime
                .observe_pose_with(None, || panic!("No report must not query scanout"))
                .unwrap()
        );
    }
}

#[cfg(all(test, feature = "startup-orientation-reuse"))]
#[path = "pose_acceptance_tests.rs"]
mod pose_acceptance_tests;

#[cfg(all(test, feature = "startup-orientation-reuse"))]
mod startup_orientation_reuse_tests {
    use super::*;
    use crate::orientation::NativePortraitOrientation::{Down, Up};
    use crate::orientation::PortraitCalibration;

    fn launch(direction: NativePortraitOrientation, rotation: u32) -> OrientationRequest {
        OrientationRequest {
            sequence: 1,
            calibration: Some(PortraitCalibration {
                holding: direction,
                scanout: direction,
                raw_rotation: rotation,
            }),
        }
    }

    #[test]
    fn both_sites_reuse_confirmed_portraits_and_preserve_independent_touch_mapping() {
        for (direction, opposite) in [(Up, Down), (Down, Up)] {
            for rotation in 0..=3 {
                let request = launch(direction, rotation);
                let mut reads = 0;
                let offset = resolve_launch_orientation(
                    "splash",
                    || {
                        confirmed_launch_mapping(
                            Some((direction, rotation)),
                            || {
                                reads += 1;
                                Ok(rotation)
                            },
                            || Some((direction, ())),
                            |_| None,
                        )
                        .map(|(mapping, (), _)| mapping.render_offset())
                    },
                    || panic!("A confirmed splash does not need winmgr"),
                    std::convert::identity,
                );
                assert_eq!((reads, offset), (2, 0));

                let (mut controller, observer) = resolve_launch_orientation_path(
                    "event_loop",
                    || {
                        confirmed_event_loop_launch(
                            request,
                            || Some(request),
                            || Ok(rotation),
                            || Some((direction, "retained observer")),
                            |_| panic!("stable launches must not read a second pose"),
                        )
                        .map(|(controller, observer, path)| ((controller, observer), path))
                    },
                    || panic!("An applied, observed controller does not need winmgr"),
                    |_| unreachable!(),
                );
                assert_eq!(observer, "retained observer");
                assert_eq!(controller.render_offset(), 0);
                assert_eq!(controller.touch_offset(), direction.offset());
                assert!(controller.observe(opposite, rotation).unwrap());
                assert_eq!(controller.render_offset(), 180);
                assert_eq!(controller.touch_offset(), opposite.offset());

                let wake = OrientationRequest {
                    sequence: 2,
                    ..launch(opposite, (rotation + 2) % 4)
                };
                assert!(controller.apply_request(wake, (rotation + 2) % 4).unwrap());
                assert_eq!(controller.render_offset(), 0);
                assert_eq!(controller.touch_offset(), opposite.offset());
            }
        }
    }

    #[test]
    fn missing_changed_or_unreadable_evidence_runs_the_complete_fallback_once() {
        let anchor = Some((Up, 3));
        for (launch, before, pose, after, required_reads, required_poses) in [
            (None, None, None, None, 0, 0),
            (Some((Up, 4)), Some(4), Some(Up), Some(4), 0, 0),
            (anchor, None, Some(Up), Some(3), 1, 0),
            (anchor, Some(1), Some(Up), Some(1), 1, 0),
            (anchor, Some(3), None, Some(3), 1, 1),
            (
                anchor,
                Some(3),
                Some(Down),
                Some(3),
                if cfg!(feature = "startup-orientation-reconcile") {
                    2
                } else {
                    1
                },
                1,
            ),
            (anchor, Some(3), Some(Up), None, 2, 1),
            (anchor, Some(3), Some(Up), Some(0), 2, 1),
        ] {
            let mut rotations = [before, after].into_iter();
            let mut reads = 0;
            let mut poses = 0;
            let mut queries = 0;
            let offset = resolve_launch_orientation(
                "splash",
                || {
                    confirmed_launch_mapping(
                        launch,
                        || {
                            reads += 1;
                            rotations
                                .next()
                                .unwrap()
                                .ok_or_else(|| io::Error::other("GETVAR"))
                        },
                        || {
                            poses += 1;
                            pose.map(|direction| (direction, ()))
                        },
                        |_| None,
                    )
                    .map(|(mapping, (), _)| mapping.render_offset())
                },
                || {
                    queries += 1;
                    Ok(180)
                },
                std::convert::identity,
            );
            assert_eq!((offset, queries), (180, 1));
            assert_eq!((reads, poses), (required_reads, required_poses));
        }
    }

    #[test]
    fn only_the_unchanged_initial_request_can_seed_the_event_loop() {
        let initial = launch(Up, 3);
        let wake = OrientationRequest {
            sequence: 2,
            ..initial
        };
        let distinct = OrientationRequest {
            calibration: Some(PortraitCalibration {
                holding: Down,
                ..initial.calibration.unwrap()
            }),
            ..initial
        };
        for (request, latest, pose) in [
            (OrientationRequest::default(), Some(initial), Some(Up)),
            (wake, Some(wake), Some(Up)),
            (distinct, Some(distinct), Some(Down)),
            (initial, None, Some(Up)),
            (initial, Some(launch(Down, 3)), Some(Up)),
            (initial, Some(wake), Some(Up)),
            (initial, Some(initial), None),
            (initial, Some(initial), Some(Down)),
        ] {
            let mut queries = 0;
            let controller = resolve_launch_orientation_path(
                "event_loop",
                || {
                    confirmed_event_loop_launch(
                        request,
                        || latest,
                        || Ok(3),
                        || pose.map(|direction| (direction, ())),
                        |_| None,
                    )
                    .map(|(controller, (), path)| (controller, path))
                },
                || {
                    queries += 1;
                    Ok(180)
                },
                PortraitController::new,
            );
            assert_eq!(queries, 1);
            assert!(!controller.calibrated());
            assert_eq!(
                (controller.render_offset(), controller.touch_offset()),
                (180, 0)
            );
        }
    }
}

#[cfg(all(test, feature = "startup-orientation-reconcile"))]
#[path = "startup_reconcile_tests.rs"]
mod startup_reconcile_tests;

#[cfg(test)]
mod orientation_tests {
    use super::{
        OrientationQueryError, parse_render_offset, query_render_offset, read_render_offset,
        resolve_launch_orientation, retire_orientation_child, set_orientation_pipe_nonblocking,
    };
    use std::fs;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    #[derive(Clone, Copy, Debug)]
    struct ProcessIdentity {
        pid: u32,
        parent: u32,
        group: i32,
        birth: u64,
        state: u8,
    }

    fn observe_identity(pid: u32) -> Option<ProcessIdentity> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let fields = stat
            .rsplit_once(')')?
            .1
            .split_whitespace()
            .collect::<Vec<_>>();
        Some(ProcessIdentity {
            pid: stat.split_once(' ')?.0.parse().ok()?,
            parent: fields.get(1)?.parse().ok()?,
            group: fields.get(2)?.parse().ok()?,
            birth: fields.get(19)?.parse().ok()?,
            state: *fields.first()?.as_bytes().first()?,
        })
    }

    fn is_original_live_anchor(identity: ProcessIdentity) -> bool {
        // SAFETY: getpgrp has no arguments or owned resources.
        let parent_group = unsafe { libc::getpgrp() };
        observe_identity(identity.pid).is_some_and(|current| {
            current.pid == identity.pid
                && identity.parent == std::process::id()
                && current.parent == identity.parent
                && current.birth == identity.birth
                && current.group == identity.group
                && Some(current.group) == i32::try_from(current.pid).ok()
                && current.group != parent_group
                && !matches!(current.state, b'Z' | b'X' | b'x')
        })
    }

    /// A separate finite anchor pins the group after the reply shell is reaped.
    /// Cleanup authority never comes from that shell or its mutable numeric PID.
    struct FixtureGroup {
        anchor: Option<Child>,
        identity: Option<ProcessIdentity>,
    }

    impl FixtureGroup {
        fn new() -> Self {
            let anchor = Command::new("/bin/sh")
                .args([
                    "-c",
                    r#"
                        anchor_pid=$$
                        IFS= read -r anchor_stat </proc/self/stat || exit 91
                        anchor_tail=${anchor_stat##*) }
                        set -- $anchor_tail
                        [ "$#" -ge 20 ] && [ "$3" = "$anchor_pid" ] || exit 92
                        shift 19
                        anchor_birth=$1
                        sleep 20
                        IFS= read -r anchor_stat </proc/self/stat || exit 93
                        [ "${anchor_stat%% *}" = "$anchor_pid" ] || exit 94
                        anchor_tail=${anchor_stat##*) }
                        set -- $anchor_tail
                        [ "$#" -ge 20 ] && [ "$3" = "$anchor_pid" ] || exit 95
                        shift 19
                        [ "$1" = "$anchor_birth" ] || exit 96
                        kill -KILL "-$anchor_pid"
                    "#,
                ])
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("Spawn the finite orientation fixture anchor");
            let pid = anchor.id();
            let mut fixture = Self {
                anchor: Some(anchor),
                identity: None,
            };
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                if let Some(identity) = observe_identity(pid) {
                    assert!(is_original_live_anchor(identity));
                    fixture.identity = Some(identity);
                    return fixture;
                }
                assert!(
                    Instant::now() < deadline,
                    "Observe the live orientation anchor"
                );
                thread::sleep(Duration::from_millis(2));
            }
        }

        fn command(&self, script: &str) -> Command {
            let identity = self.identity.expect("The orientation anchor was captured");
            assert!(
                is_original_live_anchor(identity),
                "The orientation anchor expired"
            );
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]).process_group(identity.group);
            command
        }
    }

    impl Drop for FixtureGroup {
        fn drop(&mut self) {
            let Some(mut anchor) = self.anchor.take() else {
                return;
            };
            if let Some(identity) = self.identity {
                if is_original_live_anchor(identity) {
                    // SAFETY: the original same-birth, live direct anchor pins
                    // this private group even after the reply shell is reaped.
                    unsafe { libc::kill(-identity.group, libc::SIGKILL) };
                }
            } else {
                // No helper can join before construction captures the anchor.
                // Child owns only this direct process; no group is authorized.
                let _ = anchor.kill();
            }
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                match anchor.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Ok(None) => break,
                }
            }
        }
    }

    fn fixture(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn only_complete_up_or_down_orientation_tokens_are_accepted() {
        assert_eq!(parse_render_offset(b"U\n"), Some(0));
        assert_eq!(parse_render_offset(b" \tD\r\n"), Some(180));
        for output in [
            &b""[..],
            &b"u"[..],
            &b"DD"[..],
            &b"U D"[..],
            &b"orientation D"[..],
            &b"\xffD"[..],
        ] {
            assert_eq!(parse_render_offset(output), None);
        }
    }

    #[test]
    fn child_fixtures_require_success_and_reject_overlong_replies() {
        for (script, expected) in [
            ("printf 'U\\n'", Ok(0)),
            ("printf 'D\\n'", Ok(180)),
            ("exit 0", Err(OrientationQueryError::Failed)),
            ("printf D; exit 7", Err(OrientationQueryError::Failed)),
            ("printf 'D               '", Ok(180)),
            (
                "printf 'D                '",
                Err(OrientationQueryError::Failed),
            ),
            ("printf 'U D'", Err(OrientationQueryError::Failed)),
        ] {
            assert_eq!(
                query_render_offset(&mut fixture(script), Duration::from_secs(1)),
                expected,
                "{script}",
            );
        }
    }

    #[test]
    fn a_missing_orientation_command_is_unavailable_not_a_timeout() {
        assert_eq!(
            query_render_offset(
                &mut Command::new("/dev/null/not-a-program"),
                Duration::from_secs(1)
            ),
            Err(OrientationQueryError::Failed),
        );
        let mut missing = Command::new("/proc/self/weread-nonexistent-orientation-command");
        assert_eq!(
            query_render_offset(&mut missing, Duration::from_secs(1)),
            Err(OrientationQueryError::Unavailable),
        );
    }

    #[test]
    fn observing_each_query_preserves_its_offset_or_zero_fallback() {
        for site in ["splash", "event_loop"] {
            #[cfg(feature = "startup-orientation-reuse")]
            assert_eq!(
                resolve_launch_orientation(site, || Some(0), || panic!("Not queried"), |_| 180),
                0
            );
            #[cfg(feature = "startup-orientation-reconcile")]
            if site == "event_loop" {
                assert_eq!(
                    super::resolve_launch_orientation_path(
                        site,
                        || Some((180, super::LaunchOrientationPath::Reconciled)),
                        || panic!("a reconciled launch must not query winmgr"),
                        std::convert::identity,
                    ),
                    180
                );
            }
            for (result, expected) in [
                (Ok(0), 0),
                (Ok(180), 180),
                (Err(OrientationQueryError::TimedOut), 0),
                (Err(OrientationQueryError::Unavailable), 0),
                (Err(OrientationQueryError::Failed), 0),
            ] {
                assert_eq!(
                    resolve_launch_orientation(site, || None, || result, std::convert::identity),
                    expected
                );
            }
        }
    }

    #[test]
    fn orientation_markers_report_each_outcome_only_when_opted_in() {
        let test = "platform::orientation_tests::observing_each_query_preserves_its_offset_or_zero_fallback";
        for enabled in [false, true] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", test, "--nocapture"])
                .env_remove("WEREAD_STARTUP_TIMING");
            if enabled {
                command.env("WEREAD_STARTUP_TIMING", "1");
            }
            let output = command.output().unwrap();
            assert!(output.status.success());
            let mut expected = Vec::new();
            if enabled {
                for site in ["splash", "event_loop"] {
                    #[cfg(feature = "startup-orientation-reuse")]
                    {
                        expected.push(format!("{site}_orientation_begin"));
                        expected.push(format!("{site}_orientation_reused"));
                    }
                    #[cfg(feature = "startup-orientation-reconcile")]
                    if site == "event_loop" {
                        expected.push("event_loop_orientation_begin".to_owned());
                        expected.push("event_loop_orientation_reconciled".to_owned());
                    }
                    for outcome in ["success", "success", "timeout", "unavailable", "failed"] {
                        expected.push(format!("{site}_orientation_begin"));
                        expected.push(format!("{site}_orientation_{outcome}"));
                    }
                }
            }
            let stderr = String::from_utf8(output.stderr).unwrap();
            let stages: Vec<_> = stderr
                .lines()
                .map(|line| {
                    let (timestamp, stage) = line
                        .strip_prefix("WEREAD_STARTUP ")
                        .unwrap()
                        .split_once(' ')
                        .unwrap();
                    assert!(timestamp.parse::<f64>().unwrap().is_finite());
                    stage
                })
                .collect();
            assert_eq!(stages, expected);
        }
    }

    #[test]
    fn a_hung_child_is_killed_and_reaped_after_the_poll_deadline() {
        let started = Instant::now();
        assert_eq!(
            query_render_offset(
                &mut fixture("printf D; exec sleep 5"),
                Duration::from_millis(60),
            ),
            Err(OrientationQueryError::TimedOut),
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn inherited_stdout_cannot_hold_the_orientation_query_open() {
        let group = FixtureGroup::new();
        let mut child = group
            .command("sleep 5 & printf D")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let helper = observe_identity(child.id());
        let expected_group = group.identity.unwrap().group;
        let started = Instant::now();
        let result = read_render_offset(&mut child, started + Duration::from_millis(60));
        let shell_exited = matches!(child.try_wait(), Ok(Some(status)) if status.success());
        let pipe_released = child.stdout.is_none();
        retire_orientation_child(child);
        drop(group);
        let helper = helper.expect("Observe the owned reply shell");
        assert_eq!(helper.parent, std::process::id());
        assert_eq!(helper.group, expected_group);
        assert_eq!(result, Err(OrientationQueryError::TimedOut));
        assert!(
            shell_exited,
            "The finite descendant retained stdout after shell exit"
        );
        assert!(pipe_released, "The parent reply pipe was released");
        assert!(observe_identity(helper.pid).is_none_or(|current| current.birth != helper.birth));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn expired_or_mismatched_anchors_cannot_authorize_fixture_group_cleanup() {
        let group = FixtureGroup::new();
        let original = group.identity.unwrap();
        assert!(is_original_live_anchor(original));
        assert!(!is_original_live_anchor(ProcessIdentity {
            birth: original.birth + 1,
            ..original
        }));
        assert!(!is_original_live_anchor(ProcessIdentity {
            parent: original.parent + 1,
            ..original
        }));
        let other = FixtureGroup::new();
        assert!(!is_original_live_anchor(ProcessIdentity {
            group: other.identity.unwrap().group,
            ..original
        }));
        let mut expired = Command::new("/bin/sleep")
            .arg("20")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let expired_identity = observe_identity(expired.id());
        let originally_live = expired_identity.is_some_and(is_original_live_anchor);
        // A scheduler pause can already have exhausted this direct child's TTL.
        // Child still owns the original process; reap it before any assertion.
        let _ = expired.kill();
        expired
            .wait()
            .expect("Reap the owned direct expiry fixture");
        let expired_identity = expired_identity.expect("Capture the direct expiry fixture");
        assert!(originally_live);
        assert!(!is_original_live_anchor(expired_identity));
    }

    #[test]
    fn an_invalid_pipe_descriptor_is_rejected_without_a_read() {
        assert!(set_orientation_pipe_nonblocking(-1).is_err());
    }
}
