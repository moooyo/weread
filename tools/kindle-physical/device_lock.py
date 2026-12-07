"""Hold the verification worker's one physical Kindle lock in the operator process.

Thin shim delegating to `third_party/kindle-dev-kit/tools/device_lock.py` while
preserving the module-level `_LOCK_PATH` override used by `test_device_lock.py`.
"""

from contextlib import contextmanager
import importlib.util
from pathlib import Path

_KIT_LOCK_PATH = (
    Path(__file__).resolve().parents[2]
    / "third_party/kindle-dev-kit/tools/device_lock.py"
)
_SPEC = importlib.util.spec_from_file_location("_kindle_dev_kit_device_lock", _KIT_LOCK_PATH)
if _SPEC is None or _SPEC.loader is None:
    raise ImportError(f"Unable to load canonical device_lock from {_KIT_LOCK_PATH}")
_KIT_LOCK = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(_KIT_LOCK)

_LOCK_PATH = _KIT_LOCK.DEFAULT_LOCK_PATH
fcntl = _KIT_LOCK.fcntl
DeviceBusy = _KIT_LOCK.DeviceBusy
DeviceLockError = _KIT_LOCK.DeviceLockError


@contextmanager
def operation_lock():
    """Acquire without waiting; keep the scope through device cleanup and handback."""
    with _KIT_LOCK.operation_lock(lock_path=_LOCK_PATH, expected_uid=0, wait=False):
        yield
