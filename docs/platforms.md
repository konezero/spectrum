# Platform and compute strategy v0.1

Target Windows, Linux and macOS. Candidate technologies require prototypes, license checks and current SDK verification. Do not assume feature parity.

| Capability | Windows | Linux | macOS |
|---|---|---|---|
| Existing window/display capture | Windows Graphics Capture / DXGI | PipeWire portal, X11 capture | ScreenCaptureKit |
| Headless display | IddCx virtual display driver | dedicated Wayland compositor (Weston candidates), Xvfb fallback | virtual display candidate; CGVirtualDisplay is private API, not a supported production assumption |
| Window placement | Win32 | compositor/X11 dependent; launch into dedicated session | Accessibility APIs with permission; limitations |
| Input | SendInput/UIA when appropriate | compositor virtual input, portal/libei or XTest | CGEvent with authorization |
| Compute | wgpu / CUDA optional | wgpu / CUDA optional | wgpu / Metal |
| Codec | NVENC optional / OS codec | NVENC/VA-API optional | VideoToolbox |

Of these, only Windows Graphics Capture (on a CI runner and one Windows 11 PC) and X11 capture on Xvfb (in WSL2) have been probed: [Windows capture probes](phase0-windows-probes.md), [Linux, headless and macOS capture probes](phase0-linux-probes.md). PipeWire, Weston, IddCx, DXGI duplication and every macOS entry are unverified candidates.

On X11, `_NET_WM_PID` is a client-supplied property. XRes `LOCAL_CLIENT_PID` identifies the X server client for a resource, but that client PID alone does not establish the logical application/window owner. Standalone MCP therefore keeps window selectors, `target_list`, and `wait_window` unsupported on Linux rather than treating either PID as verified target identity. In existing non-Windows screen-redaction inventory, a blank process name is conservatively marked blocked and covered; this does not change ordinary picker inventory or the explicitly raw display tools.

The X11 capture source accepts depth-24 TrueColor visuals with standard RGB masks and little-endian image order, stored as either 24 or 32 bits per pixel. It applies X11 scanline padding of 8, 16, or 32 bits when calculating and copying rows, then requires the `GetImage` reply vector to match the image payload rounded to the protocol's 4-byte boundary exactly. Unsupported visual classes, masks, byte order, depth or pixel widths, and malformed reply lengths return `unsupported`. Both the complete padded `GetImage` reply size and converted BGRA frame size are capped at 128 MiB before requesting image pixels; oversized geometry returns `quota_exceeded`. x11rb parses the reply into a vector before the exact-length check, so malformed servers can still make that parser allocate from their declared reply size. The row conversion can briefly hold both buffers. These bounds do not cover allocations inside the X server, Runtime history, or total process RSS. The five existing pure layout/conversion tests passed before the exact-length follow-up, and the new exact-padding regression passed individually in WSL. Xvfb-dependent tests and live capture were not run.

Spectrum capture modes: Attached (existing capture source) and Headless (runtime-created rendering area when supported). Canvas authoring does not need a virtual monitor. Headless does not imply invisible windows, independent cursor or security isolation. On Windows, a separate session (Windows Sandbox, a Hyper-V VM) is the candidate for an independent cursor; a Sandbox probe drove a window inside the Sandbox without moving the host cursor, but only while the Sandbox client window stayed connected ([2026-12-10 study](measurements/windows-isolated-session-2026-12-10.md)). Dedicated compositor/session offers stronger isolation on Linux; Windows/macOS shared desktop may require exclusive input lease and user-visible warnings. macOS supported capture-first fallback is a valid implementation, not full headless parity. Do not ship a private API path as guaranteed capability.

Current standalone MCP input has a platform-specific takeback boundary. Windows uses the session-scoped `GetLastInputInfo` signal along with cursor checks. That signal is not atomic evidence of physical input: its tick need not increase monotonically, and a `SendInput` event can supply its own tick value. X11's XTEST path cannot observe keyboard takeback separately from injected input; it still checks cursor movement, but does not auto-renew a lease beyond its requested segment. After that interaction starts, the unsupported-renewal latch prevents another interaction in the same MCP process, even after early finish. Missing human-input monitoring is treated as an unsupported renewal capability, not as proof of human takeback or a monitor failure.

Windows also supports an explicitly selected display as an input surface through `display_attach`. It requires display capture and input startup capabilities, takes a current `display_ref`, and uses the same surface/generation-bound `InputControl` lease as window input. Mouse coordinates are local physical pixels on that display and are delivered through global `SendInput`; the topmost visible app can receive them. The path has no HWND identity or app isolation, and process filters do not restrict full-display input. Keyboard input is sent only when the foreground window intersects the selected monitor; `focus` is unsupported for display surfaces. Display topology is rechecked before capture attachment, interaction start and each input action. This path is Windows-only; X11 and macOS do not silently fall back to it.

## Windows Graphics Capture readback queue

`spectrum_horizon::wgc::WgcSource` owns a queue policy independent of Runtime history. Its configurable initial safety profile is 4 queued plus in-flight frames, 128 MiB for aggregate queued plus reserved raw CPU pixel vectors, 128 MiB for one raw frame and the checked size of its staging-texture descriptor, and 1 s for both captured-frame age and queue-residency eligibility. Existing WGC constructors use this profile; callers can pass a source-specific `WgcQueueConfig`. These values are unbenchmarked limits, not a process-memory or latency target. They permit one 7680×4320 BGRA frame at about 126.6 MiB; larger raw frames such as 8192×4320 exceed the configured single-frame cap and return `quota_exceeded`.

The aggregate CPU quota includes committed and in-flight raw pixel vectors and uses RAII reservations before readback allocations. The staging descriptor receives checked per-frame geometry validation, but its D3D allocation and the native WGC frame pool are outside the aggregate quota. Runtime history and leases, output encoding, allocator overhead and process RSS are also outside it. `queue_overflow` remains the total count when count or byte pressure prevents reservation. WGC also reports `queue_overflow_evicted` for older committed frames evicted to make room and `queue_overflow_rejected` for incoming frames rejected when in-flight reservations leave no committed frame to evict; for WGC these subcounts partition the total. Other backends can report either subtype as unknown. Stale or age-expired callbacks and queued frames increment `queue_expired`; rejected oversized readbacks increment `queue_oversize`. The counters can overlap. Age cleanup runs on callbacks and polls only. Without polling or callbacks, queued memory is not promised to be reclaimed at the 1 s boundary. A quota fault remains visible until a newer acceptable raw frame arrives; newer under-cap content can request a pool recreation while that fault remains visible, both when content grows beyond the old pool and when the current staging descriptor is oversized for smaller content. If recreating the frame pool fails after the old stream closes, the source repeatedly returns that typed restart error; the caller must create a new source to retry.

## Windows GPU texture output

Enable the optional `wgc-texture` feature of `spectrum-horizon` for in-process D3D11 output. Implement `wgc::texture::WindowTextureSink` and keep the subscription from `WindowTextureSource::connect(hwnd, config, sink)` alive. Authorize the window in the caller before attaching. This path delivers raw pixels from one explicit, fixed-size window on hardware D3D11. There is no display mode, masking, WARP fallback or automatic CPU fallback on this subscription.

Each serialized `submit` receives a borrowed `WindowTexture` with capture time, surface, generation and sequence in `meta`. Use `device()` and `descriptor()` to allocate a compatible BGRA8 destination and `copy_to()` to submit a GPU copy during the callback. The WGC pool retains the source. A flush submits work without guaranteeing completion. The sink owns destination synchronization, bounded waits, any cross-process sharing and its own allocation limits. Never block on the owner polling or dropping the source.

Poll `check()` for errors and drop the subscription to stop. Reconnect on resize. Sink errors terminate delivery. `capture_drops()` reports capture discards and `readback_count()` counts successful Horizon CPU maps only. Downstream copies and maps require separate accounting. The regular `WgcSource` still returns CPU frames.

## GPU strategy

Candidate: portable wgpu compute for histograms, edge detection and geometry primitives, with a CPU reference backend. Frame diff stays on the CPU; a wgpu diff is deferred for lack of a measured bottleneck ([measurement](measurements/wgpu-diff-prototype.md#decision)). NVIDIA CUDA/NPP optional acceleration on Windows/Linux; TensorRT/ONNX for local OCR/detection where supported; Optical Flow for motion; NVENC/NVDEC for compressed history. Apple Silicon Metal and VideoToolbox. Compute and codec selection independent from OS selection.

Prefer import/share of compatible GPU resources, but check device identity, format, synchronization and driver support. Explicit staging fallback where interop unavailable; measure copies and latency. CUDA is not required and modern macOS does not support it. Model inference is optional; never claim zero-copy universally. Compression may distort UI text/colors; maintain lossless current/crop paths. Track encoder buffers in memory budget.

## Candidate references (not validated integrations)

- Microsoft IddCx: https://learn.microsoft.com/windows-hardware/drivers/display/indirect-display-driver-model-overview
- Windows Graphics Capture: https://learn.microsoft.com/windows/uwp/audio-video-camera/screen-capture
- Weston: https://wayland.pages.freedesktop.org/weston/
- PipeWire: https://pipewire.org/
- ScreenCaptureKit: https://developer.apple.com/documentation/screencapturekit
- wgpu: https://github.com/gfx-rs/wgpu
- NVIDIA CUDA: https://developer.nvidia.com/cuda-toolkit
- NVIDIA Video Codec SDK: https://developer.nvidia.com/video-codec-sdk
- OpenCV: https://github.com/opencv/opencv
- OmniParser: https://github.com/microsoft/OmniParser
- AIM: https://github.com/aalto-ui/aim
- DeskPad (experimental reference): https://github.com/Stengo/DeskPad

Verify licenses, supported OS versions, driver signing/distribution and dependency costs before adopting.
