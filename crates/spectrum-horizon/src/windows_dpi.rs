//! Scoped physical-coordinate context for Windows calls on the current thread.
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};

pub(crate) struct PhysicalDpi(DPI_AWARENESS_CONTEXT);

impl PhysicalDpi {
    pub(crate) fn enter() -> Result<Self, &'static str> {
        // SAFETY: this affects only the calling thread and is restored on drop.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if previous.0.is_null() {
            Err("physical coordinates require per-monitor DPI awareness")
        } else {
            Ok(Self(previous))
        }
    }
}

impl Drop for PhysicalDpi {
    fn drop(&mut self) {
        // SAFETY: this restores the non-null context returned on this thread.
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}
