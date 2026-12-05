//! Kernel ABI: framebuffer and Kindle EPDC structs/ioctls delegated to `kindle-hw`.
pub(crate) use kindle_hw::epdc::ffi::UpdateRect;
pub(super) use kindle_hw::epdc::ffi::*;
pub(super) const WAVEFORM_MODE_GCK16_MTK: u32 = kindle_hw::epdc::ffi::WAVEFORM_MODE_GCK16;
