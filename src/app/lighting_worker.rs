//! Serialized lighting I/O shared by Reader lighting controls.
//!
//! Delegates worker threading, idempotent `request_stop()`, `Drop` detachment,
//! and mid-query cancellation to `kindle_hw::frontlight::LightWorker`, while
//! preserving WeRead's `PlatformError` / `InvalidValue` / `Unsupported`
//! validation at the thin wrapper boundary.

use crate::platform::{Platform, PlatformError};
pub(super) use kindle_hw::frontlight::LightKind;
use kindle_hw::frontlight::{
    FRONTLIGHT_MAX_LEVEL, LightBackend, LightRequest as HwLightRequest,
    LightResult as HwLightResult, LightWorker as HwLightWorker,
};
use std::{
    io,
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
pub(super) enum LightRequest {
    Query { brightness: bool, warmth: bool },
    Set { kind: LightKind, value: u8 },
}

#[derive(Debug)]
pub(super) struct LightReply {
    pub id: u64,
    pub result: LightResult,
}

#[derive(Debug)]
pub(super) enum LightResult {
    Query {
        brightness: Option<Result<u8, PlatformError>>,
        warmth: Option<Result<u8, PlatformError>>,
    },
    Set {
        kind: LightKind,
        value: u8,
        result: Result<(), PlatformError>,
    },
}

/// Notify lifecycle waiters on normal return and while unwinding a worker panic.
pub(super) struct WorkerCompletion(Sender<()>);

impl WorkerCompletion {
    pub(super) fn new(completed: Sender<()>) -> Self {
        Self(completed)
    }
}

impl Drop for WorkerCompletion {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// Join only after a worker has actually terminated, keeping its handle on timeout.
pub(super) fn join_worker(
    worker_thread: &mut Option<JoinHandle<()>>,
    finished: &Receiver<()>,
    timeout: Duration,
    name: &'static str,
) -> Result<(), PlatformError> {
    let Some(handle) = worker_thread.as_ref() else {
        return Ok(());
    };
    let started = Instant::now();
    if !handle.is_finished() {
        match finished.recv_timeout(timeout) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(shutdown_timeout(name)),
        }
    }
    // Completion is sent before final thread teardown. Never let join wait on I/O.
    while !handle.is_finished() {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(shutdown_timeout(name));
        }
        thread::sleep(remaining.min(Duration::from_millis(1)));
    }
    worker_thread
        .take()
        .expect("The completed worker handle was present")
        .join()
        .map_err(|_| PlatformError::Operation(format!("the {name} panicked")))
}

struct PlatformLightBackend {
    platform: Arc<Platform>,
}

impl LightBackend for PlatformLightBackend {
    fn query(&self, kind: LightKind) -> io::Result<u8> {
        let raw = match kind {
            LightKind::Brightness => self.platform.brightness(),
            LightKind::Warmth => self.platform.warmth(),
        };
        raw.and_then(|value| validate_value(kind, value))
            .map_err(io::Error::other)
    }

    fn set(&self, kind: LightKind, value: u8) -> io::Result<()> {
        let capabilities = self.platform.capabilities();
        let supported = match kind {
            LightKind::Brightness => capabilities.brightness,
            LightKind::Warmth => capabilities.warmth,
        };
        if !supported {
            return Err(io::Error::other(PlatformError::Unsupported(match kind {
                LightKind::Brightness => "brightness",
                LightKind::Warmth => "warmth",
            })));
        }
        validate_value(kind, value)
            .and_then(|validated| match kind {
                LightKind::Brightness => self.platform.set_brightness(validated),
                LightKind::Warmth => self.platform.set_warmth(validated),
            })
            .map_err(io::Error::other)
    }
}

pub(super) struct LightWorker {
    platform: Arc<Platform>,
    inner: HwLightWorker,
}

impl LightWorker {
    pub fn new(platform: Arc<Platform>) -> Result<Self, PlatformError> {
        let backend = Arc::new(PlatformLightBackend {
            platform: platform.clone(),
        });
        let inner = HwLightWorker::spawn(backend, "weread-reader-light")?;
        Ok(Self { platform, inner })
    }

    pub fn send(&self, id: u64, request: LightRequest) -> Result<(), PlatformError> {
        let hw_request = match request {
            LightRequest::Query { brightness, warmth } => {
                let capabilities = self.platform.capabilities();
                HwLightRequest::Query {
                    brightness: brightness && capabilities.brightness,
                    warmth: warmth && capabilities.warmth,
                }
            }
            LightRequest::Set { kind, value } => {
                validate_value(kind, value)?;
                HwLightRequest::Set { kind, value }
            }
        };
        self.inner
            .send(id, hw_request)
            .map_err(|error| PlatformError::Operation(error.to_string()))
    }

    pub fn try_reply(&self) -> Result<Option<LightReply>, PlatformError> {
        let Some(reply) = self
            .inner
            .try_recv_nonblocking()
            .map_err(|error| PlatformError::Operation(error.to_string()))?
        else {
            return Ok(None);
        };
        let result = match reply.result {
            HwLightResult::Query { brightness, warmth } => LightResult::Query {
                brightness: brightness.map(|res| res.map_err(unwrap_platform_error)),
                warmth: warmth.map(|res| res.map_err(unwrap_platform_error)),
            },
            HwLightResult::Set {
                kind,
                value,
                result,
            } => LightResult::Set {
                kind,
                value,
                result: result.map_err(unwrap_platform_error),
            },
        };
        Ok(Some(LightReply {
            id: reply.id,
            result,
        }))
    }

    /// Cancel queued work and wait for an operation already inside DeviceControl.
    /// A timeout keeps the join handle so a later shutdown can finish the join.
    pub fn shutdown(&mut self, timeout: Duration) -> Result<(), PlatformError> {
        self.inner
            .stop(timeout)
            .map_err(|error| PlatformError::Operation(error.to_string()))
    }

    pub(super) fn request_stop(&self) {
        self.inner.request_stop();
    }
}

fn unwrap_platform_error(error: io::Error) -> PlatformError {
    match error.into_inner() {
        Some(inner) => match inner.downcast::<PlatformError>() {
            Ok(platform_error) => *platform_error,
            Err(other) => PlatformError::Operation(other.to_string()),
        },
        None => PlatformError::Operation("lighting I/O failed".into()),
    }
}

fn shutdown_timeout(name: &str) -> PlatformError {
    PlatformError::Operation(format!("the {name} did not stop within its deadline"))
}

fn validate_value(kind: LightKind, value: u8) -> Result<u8, PlatformError> {
    if value <= FRONTLIGHT_MAX_LEVEL {
        Ok(value)
    } else {
        Err(PlatformError::InvalidValue(match kind {
            LightKind::Brightness => "brightness must be between 0 and 24",
            LightKind::Warmth => "warmth must be between 0 and 24",
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{DeviceControl, DeviceProfile, PlatformCapabilities};
    use std::sync::{Condvar, Mutex};

    #[derive(Default)]
    struct GateState {
        entered: bool,
        released: bool,
    }

    #[derive(Default)]
    struct OperationGate {
        state: Mutex<GateState>,
        changed: Condvar,
    }

    impl OperationGate {
        fn block(&self) -> Result<(), PlatformError> {
            let mut state = self.state.lock().unwrap();
            state.entered = true;
            self.changed.notify_all();
            let (state, timeout) = self
                .changed
                .wait_timeout_while(state, Duration::from_secs(2), |state| !state.released)
                .unwrap();
            if timeout.timed_out() && !state.released {
                Err(PlatformError::Operation(
                    "fixture operation was not released".into(),
                ))
            } else {
                Ok(())
            }
        }

        fn wait_until_entered(&self) {
            let state = self.state.lock().unwrap();
            let (state, timeout) = self
                .changed
                .wait_timeout_while(state, Duration::from_secs(3), |state| !state.entered)
                .unwrap();
            assert!(
                !timeout.timed_out() && state.entered,
                "The hardware operation did not start"
            );
        }

        fn release(&self) {
            self.state.lock().unwrap().released = true;
            self.changed.notify_all();
        }
    }

    struct FakeControl {
        capabilities: PlatformCapabilities,
        brightness: Mutex<u8>,
        warmth: Mutex<u8>,
        trace: Mutex<Vec<String>>,
        brightness_query_gate: Option<Arc<OperationGate>>,
        brightness_set_gate: Option<Arc<OperationGate>>,
    }

    impl FakeControl {
        fn new(brightness: bool, warmth: bool) -> Self {
            Self {
                capabilities: PlatformCapabilities {
                    brightness,
                    warmth,
                    ..Default::default()
                },
                brightness: Mutex::new(3),
                warmth: Mutex::new(4),
                trace: Mutex::new(vec![]),
                brightness_query_gate: None,
                brightness_set_gate: None,
            }
        }

        fn record(&self, operation: &str) {
            self.trace.lock().unwrap().push(operation.into());
        }

        fn trace(&self) -> Vec<String> {
            self.trace.lock().unwrap().clone()
        }

        fn wait_for_operation(&self, operation: &str) {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !self.trace().iter().any(|entry| entry == operation) {
                assert!(
                    Instant::now() < deadline,
                    "The hardware operation did not finish"
                );
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    impl DeviceControl for FakeControl {
        fn capabilities(&self) -> PlatformCapabilities {
            self.capabilities
        }

        fn brightness(&self) -> Result<u8, PlatformError> {
            self.record("brightness-read-start");
            let value = *self.brightness.lock().unwrap();
            if let Some(gate) = &self.brightness_query_gate {
                gate.block()?;
            }
            self.record("brightness-read-end");
            Ok(value)
        }

        fn set_brightness(&self, value: u8) -> Result<(), PlatformError> {
            self.record(&format!("brightness-set-{value}-start"));
            if let Some(gate) = &self.brightness_set_gate {
                gate.block()?;
            }
            *self.brightness.lock().unwrap() = value;
            self.record(&format!("brightness-set-{value}-end"));
            Ok(())
        }

        fn warmth(&self) -> Result<u8, PlatformError> {
            self.record("warmth-read");
            Ok(*self.warmth.lock().unwrap())
        }

        fn set_warmth(&self, value: u8) -> Result<(), PlatformError> {
            self.record(&format!("warmth-set-{value}"));
            *self.warmth.lock().unwrap() = value;
            Ok(())
        }

        fn battery_percentage(&self) -> Result<u8, PlatformError> {
            panic!("A lighting worker must not query the battery")
        }

        fn set_inverted(&self, _: bool) -> Result<(), PlatformError> {
            panic!("A lighting worker must not change hardware inversion")
        }

        fn reset_idle_timer(&self) -> Result<(), PlatformError> {
            panic!("A lighting worker must not change idle policy")
        }
    }

    fn worker(control: Arc<FakeControl>) -> Result<LightWorker, PlatformError> {
        LightWorker::new(Arc::new(Platform::with_control(
            DeviceProfile::Scribe,
            false,
            control,
        )))
    }

    fn reply(worker: &LightWorker) -> LightReply {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(reply) = worker.try_reply().unwrap() {
                return reply;
            }
            assert!(
                Instant::now() < deadline,
                "The lighting worker did not reply"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_delayed_query_finishes_before_the_next_real_write() -> Result<(), PlatformError> {
        let gate = Arc::new(OperationGate::default());
        let mut control = FakeControl::new(true, false);
        control.brightness_query_gate = Some(gate.clone());
        let control = Arc::new(control);
        let mut worker = worker(control.clone())?;
        worker.send(
            1,
            LightRequest::Query {
                brightness: true,
                warmth: false,
            },
        )?;
        gate.wait_until_entered();
        worker.send(
            2,
            LightRequest::Set {
                kind: LightKind::Brightness,
                value: 8,
            },
        )?;
        assert_eq!(control.trace(), ["brightness-read-start"]);
        gate.release();
        let first = reply(&worker);
        assert_eq!(first.id, 1);
        assert!(matches!(
            first.result,
            LightResult::Query {
                brightness: Some(Ok(3)),
                warmth: None
            }
        ));
        let second = reply(&worker);
        assert_eq!(second.id, 2);
        assert!(matches!(
            second.result,
            LightResult::Set {
                kind: LightKind::Brightness,
                value: 8,
                result: Ok(()),
            }
        ));
        assert_eq!(
            control.trace(),
            [
                "brightness-read-start",
                "brightness-read-end",
                "brightness-set-8-start",
                "brightness-set-8-end",
            ]
        );
        assert_eq!(*control.brightness.lock().unwrap(), 8);
        worker.shutdown(Duration::from_secs(1))
    }

    #[test]
    fn stop_between_query_fields_cancels_the_remaining_reads_and_queued_write()
    -> Result<(), PlatformError> {
        let gate = Arc::new(OperationGate::default());
        let mut control = FakeControl::new(true, true);
        control.brightness_query_gate = Some(gate.clone());
        let control = Arc::new(control);
        let mut worker = worker(control.clone())?;
        worker.send(
            1,
            LightRequest::Query {
                brightness: true,
                warmth: true,
            },
        )?;
        gate.wait_until_entered();
        worker.send(
            2,
            LightRequest::Set {
                kind: LightKind::Warmth,
                value: 9,
            },
        )?;
        assert!(worker.shutdown(Duration::from_millis(10)).is_err());
        gate.release();
        worker.shutdown(Duration::from_secs(1))?;
        assert_eq!(
            control.trace(),
            ["brightness-read-start", "brightness-read-end"]
        );
        assert_eq!(*control.warmth.lock().unwrap(), 4);
        assert!(
            worker
                .send(
                    3,
                    LightRequest::Set {
                        kind: LightKind::Brightness,
                        value: 9
                    }
                )
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn shutdown_waits_for_an_inflight_setter_and_never_runs_the_queued_setter()
    -> Result<(), PlatformError> {
        let gate = Arc::new(OperationGate::default());
        let mut control = FakeControl::new(true, true);
        control.brightness_set_gate = Some(gate.clone());
        let control = Arc::new(control);
        let mut worker = worker(control.clone())?;
        worker.send(
            1,
            LightRequest::Set {
                kind: LightKind::Brightness,
                value: 8,
            },
        )?;
        gate.wait_until_entered();
        worker.send(
            2,
            LightRequest::Set {
                kind: LightKind::Warmth,
                value: 9,
            },
        )?;
        assert!(worker.shutdown(Duration::from_millis(10)).is_err());
        gate.release();
        worker.shutdown(Duration::from_secs(1))?;
        control.record("shutdown-returned");
        assert_eq!(
            control.trace(),
            [
                "brightness-set-8-start",
                "brightness-set-8-end",
                "shutdown-returned",
            ]
        );
        assert_eq!(*control.brightness.lock().unwrap(), 8);
        assert_eq!(*control.warmth.lock().unwrap(), 4);
        Ok(())
    }

    #[test]
    fn a_shutdown_timeout_retains_the_inflight_handle_for_a_later_join() -> Result<(), PlatformError>
    {
        let gate = Arc::new(OperationGate::default());
        let mut control = FakeControl::new(true, false);
        control.brightness_set_gate = Some(gate.clone());
        let control = Arc::new(control);
        let mut worker = worker(control.clone())?;
        worker.send(
            1,
            LightRequest::Set {
                kind: LightKind::Brightness,
                value: 12,
            },
        )?;
        gate.wait_until_entered();
        for _ in 0..64 {
            assert!(worker.shutdown(Duration::ZERO).is_err());
        }
        assert_eq!(control.trace(), ["brightness-set-12-start"]);
        gate.release();
        worker.shutdown(Duration::from_secs(1))?;
        assert!(worker.try_reply()?.is_none());
        assert_eq!(
            control.trace(),
            ["brightness-set-12-start", "brightness-set-12-end"]
        );
        Ok(())
    }

    #[test]
    fn capabilities_are_independent_and_values_are_never_invented_or_clamped()
    -> Result<(), PlatformError> {
        let control = Arc::new(FakeControl::new(false, true));
        *control.warmth.lock().unwrap() = 25;
        let mut worker = worker(control.clone())?;
        worker.send(
            1,
            LightRequest::Query {
                brightness: true,
                warmth: true,
            },
        )?;
        assert!(matches!(
            reply(&worker).result,
            LightResult::Query {
                brightness: None,
                warmth: Some(Err(PlatformError::InvalidValue(_))),
            }
        ));
        worker.send(
            2,
            LightRequest::Set {
                kind: LightKind::Brightness,
                value: 8,
            },
        )?;
        assert!(matches!(
            reply(&worker).result,
            LightResult::Set {
                kind: LightKind::Brightness,
                value: 8,
                result: Err(PlatformError::Unsupported("brightness")),
            }
        ));
        assert!(matches!(
            worker.send(
                3,
                LightRequest::Set {
                    kind: LightKind::Warmth,
                    value: 25
                }
            ),
            Err(PlatformError::InvalidValue(_)),
        ));
        assert_eq!(control.trace(), ["warmth-read"]);
        worker.shutdown(Duration::from_secs(1))
    }

    #[test]
    fn drop_cancels_without_waiting_for_a_blocked_device_call() -> Result<(), PlatformError> {
        let gate = Arc::new(OperationGate::default());
        let mut control = FakeControl::new(true, false);
        control.brightness_set_gate = Some(gate.clone());
        let control = Arc::new(control);
        let worker = worker(control.clone())?;
        worker.send(
            1,
            LightRequest::Set {
                kind: LightKind::Brightness,
                value: 8,
            },
        )?;
        gate.wait_until_entered();
        let (dropped, drop_result) = mpsc::channel();
        let dropping = thread::spawn(move || {
            drop(worker);
            dropped.send(()).unwrap();
        });
        let returned_without_release = drop_result.recv_timeout(Duration::from_millis(500)).is_ok();
        gate.release();
        control.wait_for_operation("brightness-set-8-end");
        dropping.join().unwrap();
        assert!(
            returned_without_release,
            "Drop must not join an unresponsive device call"
        );
        assert_eq!(
            control.trace(),
            ["brightness-set-8-start", "brightness-set-8-end"]
        );
        Ok(())
    }
}
