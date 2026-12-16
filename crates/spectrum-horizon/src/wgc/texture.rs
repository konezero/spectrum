//! In-process D3D11 output for a single fixed-size Windows capture item.
//! No serialization, display access, MCP transport or fallback to CPU readback.
//! Only use with a trusted window. These are raw pixels before runtime masking.
use super::*;
use std::sync::OnceLock;
use windows::Win32::Foundation::E_INVALIDARG;
use windows::Win32::Graphics::Direct3D11::D3D11_USAGE_IMMUTABLE;

/// Serial callbacks on WGC threads. Finish GPU submission before returning.
/// Bound any retained copies and synchronization waits. Return a typed error
/// to terminate delivery. Never wait for the capture owner to poll or drop.
pub trait WindowTextureSink: Send + 'static {
    fn submit(&mut self, frame: WindowTexture<'_>) -> Result<(), SpectrumError>;
}

/// A callback-scoped BGRA8 frame. The pool-owned COM resource stays private.
/// Use the capture device to allocate compatible GPU destinations.
pub struct WindowTexture<'a> {
    pub(super) device: &'a ID3D11Device,
    pub(super) context: &'a ID3D11DeviceContext,
    pub(super) source: &'a ID3D11Texture2D,
    /// Sequence within this attachment and WGC monotonic capture time.
    pub meta: FrameMeta,
}

impl WindowTexture<'_> {
    pub fn device(&self) -> &ID3D11Device {
        self.device
    }

    pub fn descriptor(&self) -> D3D11_TEXTURE2D_DESC {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the frame is live until the callback returns.
        unsafe { self.source.GetDesc(&mut desc) };
        desc
    }

    /// Queue a GPU copy and flush it before WGC recycles the source. The sink
    /// owns synchronization of its destination, including any keyed mutex.
    pub fn copy_to(&self, destination: &ID3D11Texture2D) -> windows::core::Result<()> {
        let src = self.descriptor();
        let mut dst = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: GetDesc and GetDevice query the live destination resource.
        let device = unsafe {
            destination.GetDesc(&mut dst);
            destination.GetDevice()?
        };
        if &device != self.device
            || dst.Usage == D3D11_USAGE_IMMUTABLE
            || src.Format != dst.Format
            || src.Width != dst.Width
            || src.Height != dst.Height
            || src.MipLevels != dst.MipLevels
            || src.ArraySize != dst.ArraySize
            || src.SampleDesc != dst.SampleDesc
        {
            return Err(Error::new(
                E_INVALIDARG,
                "incompatible D3D11 texture destination",
            ));
        }
        // SAFETY: matching descriptors and same device. The private WGC
        // source cannot alias the destination. The context is multithread protected.
        unsafe {
            self.context.CopyResource(destination, self.source);
            self.context.Flush();
            self.device.GetDeviceRemovedReason()
        }
    }
}

pub(super) struct Output {
    sink: Mutex<Box<dyn WindowTextureSink>>,
    surface: SurfaceId,
    size: SizeInt32,
    failure: OnceLock<SpectrumError>,
}

impl Output {
    pub(super) fn new(
        sink: Box<dyn WindowTextureSink>,
        surface: SurfaceId,
        size: SizeInt32,
    ) -> Self {
        Self {
            sink: Mutex::new(sink),
            surface,
            size,
            failure: OnceLock::new(),
        }
    }

    pub(super) fn metadata(&self, stamp: CaptureStamp) -> FrameMeta {
        FrameMeta {
            surface: self.surface,
            generation: Generation(1),
            id: FrameId(stamp.sequence),
            captured_at: MonotonicNanos(stamp.captured_at),
            time_source: TimeSource::Capture,
        }
    }

    pub(super) fn fail(&self, error: SpectrumError) {
        let _ = self.failure.set(error);
    }

    pub(super) fn deliver(
        &self,
        shared: &Arc<Shared>,
        epoch: u64,
        stamp: CaptureStamp,
        content: SizeInt32,
        frame: WindowTexture<'_>,
    ) {
        // Serialize before checking freshness so an older callback cannot
        // publish after a newer one. Do not hold the Horizon queue in user code.
        let mut sink = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        if self.failure.get().is_some() {
            return;
        }
        let desc = frame.descriptor();
        let dimensions = (desc.Width, desc.Height);
        if content != self.size
            || content.Width <= 0
            || content.Height <= 0
            || dimensions != (content.Width as u32, content.Height as u32)
        {
            self.fail(SpectrumError::new(
                ErrorKind::StaleReference,
                "window texture resized; reconnect",
            ));
            return;
        }
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            || desc.SampleDesc.Count != 1
            || desc.MipLevels != 1
            || desc.ArraySize != 1
        {
            self.fail(unsupported("unsupported WGC texture layout"));
            return;
        }
        let bytes = bgra_bytes(desc.Width, desc.Height);
        // Share the existing epoch, age, ordering and byte checks. The
        // reservation is returned on exit without enqueuing a CPU frame.
        let mut discarded = false;
        let _reservation =
            match shared.reserve_frame(epoch, stamp, bytes, bytes, dimensions, &mut discarded) {
                Ok(reservation) => reservation,
                Err(ReserveError::Retired | ReserveError::Expired) => return,
                Err(ReserveError::Oversize | ReserveError::Capacity) => {
                    self.fail(SpectrumError::new(
                        ErrorKind::QuotaExceeded,
                        "window texture exceeds capture limits",
                    ));
                    return;
                }
            };
        // Never unwind through a WinRT frame-arrived callback.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink.submit(frame))) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => self.fail(error),
            Err(_) => self.fail(unsupported("window texture sink panicked")),
        }
    }
}

impl WgcSource {
    /// Successful CPU stage maps on this attachment, including discarded frames.
    pub fn readback_count(&self) -> u64 {
        self.shared.maps.load(Ordering::Relaxed)
    }
}

/// Hardware-only fixed-size window subscription. Drop to stop. Check for
/// asynchronous errors even when the window has stopped changing.
/// This is intentionally separate from the CPU CaptureSource trait.
pub struct WindowTextureSource(WgcSource);

impl WindowTextureSource {
    pub fn connect(
        hwnd: isize,
        config: WgcQueueConfig,
        sink: impl WindowTextureSink,
    ) -> Result<Self, SpectrumError> {
        let config = config.validate()?;
        let item = WgcSource::window_item(hwnd)?;
        WgcSource::start_item(
            item,
            Target::Window(hwnd),
            SurfaceId(hwnd as u64),
            config,
            Some(Box::new(sink)),
        )
        .map(Self)
    }

    pub fn surface(&self) -> &Surface {
        self.0.surface()
    }

    pub fn readback_count(&self) -> u64 {
        self.0.readback_count()
    }

    pub fn capture_drops(&self) -> Option<crate::CaptureDrops> {
        self.0.capture_drops()
    }

    /// A callback error is terminal. Repeated checks report the same failure.
    pub fn check(&self) -> Result<(), SpectrumError> {
        let output = self
            .0
            .shared
            .texture
            .as_ref()
            .expect("texture subscription");
        if let Some(error) = output.failure.get() {
            return Err(error.clone());
        }
        if self.0.gone() {
            return Err(SpectrumError::new(
                ErrorKind::StaleReference,
                "captured window closed",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wgc::test_support::{TestWindow, rgb};
    use std::sync::mpsc::{self, SyncSender};
    use std::time::Instant;

    struct Capture(SyncSender<FrameMeta>);

    impl WindowTextureSink for Capture {
        fn submit(&mut self, frame: WindowTexture<'_>) -> Result<(), SpectrumError> {
            let desc = frame.descriptor();
            assert_eq!((desc.Width, desc.Height), (64, 48));
            assert_eq!(desc.Format, DXGI_FORMAT_B8G8R8A8_UNORM);
            let destination = |width| {
                let mut result = None;
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    MiscFlags: 0,
                    BindFlags: 0,
                    CPUAccessFlags: 0,
                    Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DEFAULT,
                    ..desc
                };
                // SAFETY: create a one-level BGRA texture on this capture device.
                unsafe {
                    frame
                        .device()
                        .CreateTexture2D(&desc, None, Some(&mut result))
                }
                .unwrap();
                result.unwrap()
            };
            assert_eq!(
                frame.copy_to(&destination(32)).unwrap_err().code(),
                E_INVALIDARG
            );
            frame.copy_to(&destination(64)).unwrap();
            self.0
                .try_send(frame.meta)
                .map_err(|_| SpectrumError::new(ErrorKind::Busy, "receiver full"))
        }
    }

    fn until_failure(source: &WindowTextureSource) -> SpectrumError {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Err(error) = source.check() {
                assert_eq!(source.check().unwrap_err(), error);
                return error;
            }
            assert!(
                Instant::now() < deadline,
                "expected terminal texture failure"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn fixed_window_copies_to_compatible_gpu_resources_and_rejects_resize() {
        let Some(window) = TestWindow::create(40, 40, 64, 48, rgb(32, 64, 128)) else {
            return;
        };
        let (tx, rx) = mpsc::sync_channel(16);
        let source =
            WindowTextureSource::connect(window.hwnd(), Default::default(), Capture(tx)).unwrap();
        let first = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first.surface, source.surface().id);
        assert_eq!(first.generation, source.surface().generation);
        assert_eq!(first.time_source, TimeSource::Capture);
        window.set_color(rgb(255, 0, 0));
        let next = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(next.id.0 > first.id.0);
        assert!(next.captured_at.0 >= first.captured_at.0);
        window.resize(96, 64);
        assert_eq!(until_failure(&source).kind(), ErrorKind::StaleReference);
        assert_eq!(source.readback_count(), 0);
        drop(source);
        // A released subscription must not retain the sink or close the window.
        while rx.recv_timeout(Duration::from_secs(2)).is_ok() {}
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        let mut cpu = WgcSource::connect_window(window.hwnd()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while cpu.poll_frame().unwrap().is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(cpu.readback_count() > 0);
    }

    #[test]
    fn a_failed_gpu_subscription_does_not_end_cpu_capture_of_the_same_window() {
        fn wait_for_color(cpu: &mut WgcSource, bgra: [u8; 4]) -> FrameId {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(frame) = cpu.poll_frame().unwrap() {
                    let center = (24 * frame.width as usize + 32) * 4;
                    if frame.pixels[center..center + 4] == bgra {
                        return frame.meta.id;
                    }
                }
                assert!(Instant::now() < deadline, "missing CPU color change");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let Some(window) = TestWindow::create(60, 60, 64, 48, rgb(32, 64, 128)) else {
            return;
        };
        let mut cpu = WgcSource::connect_window(window.hwnd()).unwrap();
        let first = wait_for_color(&mut cpu, [128, 64, 32, 255]);
        let (tx, rx) = mpsc::sync_channel(16);
        let gpu =
            WindowTextureSource::connect(window.hwnd(), Default::default(), Capture(tx)).unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        window.set_color(rgb(255, 0, 0));
        let second = wait_for_color(&mut cpu, [0, 0, 255, 255]);
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(rx);
        window.set_color(rgb(0, 255, 0));
        assert_eq!(until_failure(&gpu).kind(), ErrorKind::Busy);
        assert_eq!(gpu.readback_count(), 0);
        drop(gpu);
        window.set_color(rgb(0, 0, 255));
        let third = wait_for_color(&mut cpu, [255, 0, 0, 255]);
        assert!(first < second && second < third);
        assert!(cpu.readback_count() >= 3);
    }

    #[test]
    fn attachment_limit_and_sink_errors_are_typed_and_no_pixels_are_read_back() {
        let Some(window) = TestWindow::create(40, 40, 64, 48, rgb(50, 60, 70)) else {
            return;
        };
        let (tx, _rx) = mpsc::sync_channel(0);
        let config = WgcQueueConfig {
            max_frame_bytes: 256,
            ..Default::default()
        };
        let error = WindowTextureSource::connect(window.hwnd(), config, Capture(tx.clone()))
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::QuotaExceeded);
        let source =
            WindowTextureSource::connect(window.hwnd(), Default::default(), Capture(tx)).unwrap();
        assert_eq!(until_failure(&source).kind(), ErrorKind::Busy);
        assert_eq!(source.readback_count(), 0);
    }
}
