//! Loading PP-OCRv5 on ONNX Runtime, and every check that decides whether it may be
//! used. Nothing is downloaded and nothing proprietary is shipped: ONNX Runtime (MIT) and
//! the models (Apache-2.0) come from a local directory filled by
//! `scripts/install-ocr-engine.*`; DirectML is the copy Windows ships in System32; the
//! CUDA EP is the user's own runtime, used only when they point to it.
//!
//! Each check fails closed: the engine is then unavailable and the caller decides what
//! that means (see `super`). The checks, in order:
//! 1. both model files match their pinned SHA-256 (they are hashed from the bytes that
//!    are then loaded, not reread);
//! 2. ONNX Runtime's own version is at least 1.21 and below 1.31, read before an ORT
//!    environment exists. 1.31 added a telemetry backend that writes a persistent
//!    device ID and an event cache under the user's profile while the environment is
//!    created; 1.21–1.24 measured identical output and write nothing;
//! 3. Windows without CUDA: System32's `DirectML.dll` is at least 1.15.4, and no
//!    `DirectML.dll` sits beside ONNX Runtime or this program (ORT's loader would take it);
//! 4. sessions are created with the chosen EP only, and an EP failure is an error, not a
//!    silent fall back to the CPU;
//! 5. Windows: after the sessions exist, the process has loaded exactly one
//!    `onnxruntime.dll`, the configured one, and (DirectML) exactly one `DirectML.dll`,
//!    System32's.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ort::session::Session;
use ort::value::Tensor;

use super::pipeline;
use crate::ocr::Line;

/// The detector model file and its SHA-256: PaddleOCR PP-OCRv5 mobile detector as
/// RapidOCR 3.10.0 publishes it (Apache-2.0).
pub(crate) const DETECTOR: (&str, &str) = (
    "ch_PP-OCRv5_det_mobile.onnx",
    "4d97c44a20d30a81aad087d6a396b08f786c4635742afc391f6621f5c6ae78ae",
);
/// The Korean PP-OCRv5 mobile recognizer (Korean, English and symbols), as above.
pub(crate) const RECOGNIZER: (&str, &str) = (
    "korean_PP-OCRv5_rec_mobile.onnx",
    "cd6e2ea50f6943ca7271eb8c56a877a5a90720b7047fe9c41a2e541a25773c9b",
);
/// The ONNX Runtime library inside the engine directory.
#[cfg(windows)]
pub(crate) const RUNTIME_FILE: &str = "onnxruntime.dll";
#[cfg(not(windows))]
pub(crate) const RUNTIME_FILE: &str = "libonnxruntime.so";

/// Oldest ONNX Runtime accepted (major, minor): the oldest measured, and the `ort` API
/// level this crate is built for.
const ORT_OLDEST: (u32, u32) = (1, 21);
/// First ONNX Runtime refused: 1.31 creates a persistent telemetry device ID.
const ORT_REFUSED_FROM: (u32, u32) = (1, 31);
/// Oldest System32 `DirectML.dll` accepted: the version ORT 1.24 is built against.
#[cfg(any(windows, test))]
pub(crate) const MIN_DIRECTML: [u16; 3] = [1, 15, 4];

/// Where the engine's files are and how it should run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Holds the two models and, unless `cuda_runtime` is set, ONNX Runtime.
    pub dir: PathBuf,
    /// The user's own CUDA-enabled ONNX Runtime library: an explicit opt-in to the CUDA
    /// EP. CUDA and cuDNN must be loadable by the OS from where the user installed them.
    pub cuda_runtime: Option<PathBuf>,
}

/// The environment variable naming the engine directory; `off` disables the engine.
pub const ENGINE_VAR: &str = "SPECTRUM_OCR_ENGINE";
/// The environment variable naming a CUDA-enabled ONNX Runtime library (opt-in).
pub const CUDA_VAR: &str = "SPECTRUM_OCR_CUDA";

/// The engine configuration from the environment: `SPECTRUM_OCR_ENGINE` if set (`off` or
/// empty for none), else the per-user default directory when it exists. `None` means the
/// engine is not installed or is turned off, so the platform's previous OCR applies.
pub(crate) fn config_from(
    var: impl Fn(&str) -> Option<OsString>,
    is_dir: impl Fn(&Path) -> bool,
) -> Option<Config> {
    let dir = match var(ENGINE_VAR) {
        Some(value) if value.is_empty() || value.eq_ignore_ascii_case("off") => return None,
        Some(value) => PathBuf::from(value),
        None => {
            let dir = default_dir(&var)?;
            if !is_dir(&dir) {
                return None;
            }
            dir
        }
    };
    let cuda_runtime = var(CUDA_VAR)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    Some(Config { dir, cuda_runtime })
}

/// The per-user directory the install script fills by default.
fn default_dir(var: &impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if cfg!(windows) {
        var("LOCALAPPDATA").map(|base| {
            PathBuf::from(base)
                .join("UniverseSpectrum")
                .join("ocr-engine")
        })
    } else {
        var("XDG_DATA_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".local/share")))
            .map(|base| base.join("universe-spectrum").join("ocr-engine"))
    }
}

/// The execution provider a configuration asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Provider {
    /// Windows' inbox DirectML.
    DirectMl,
    /// ONNX Runtime's CPU EP (Linux).
    Cpu,
    /// The user's CUDA runtime.
    Cuda,
}

impl Provider {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::DirectMl => "DirectML",
            Self::Cpu => "CPU",
            Self::Cuda => "CUDA",
        }
    }
}

/// One provider per configuration, never a chain: when it cannot be verified the engine
/// is unavailable rather than quietly slower or unverified.
pub(crate) fn provider(windows: bool, cuda_opt_in: bool) -> Provider {
    match (cuda_opt_in, windows) {
        (true, _) => Provider::Cuda,
        (false, true) => Provider::DirectMl,
        (false, false) => Provider::Cpu,
    }
}

/// Lower-case hex SHA-256 of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A model file's bytes, if they match the pinned hash.
pub(crate) fn checked_model(name: &str, bytes: &[u8], expected: &str) -> Result<(), String> {
    let actual = sha256_hex(bytes);
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "{name} does not match its pinned SHA-256 (expected {expected}, found {actual})"
        ))
    }
}

/// Whether an ONNX Runtime version string is in the accepted range.
pub(crate) fn check_runtime_version(version: &str) -> Result<(), String> {
    let mut parts = version.trim().split('.').map(str::parse::<u32>);
    let (Some(Ok(major)), Some(Ok(minor))) = (parts.next(), parts.next()) else {
        return Err(format!(
            "ONNX Runtime reports an unreadable version '{version}'"
        ));
    };
    if (major, minor) < ORT_OLDEST {
        return Err(format!(
            "ONNX Runtime {version} is older than {}.{}",
            ORT_OLDEST.0, ORT_OLDEST.1
        ));
    }
    if (major, minor) >= ORT_REFUSED_FROM {
        return Err(format!(
            "ONNX Runtime {version} is refused: from {}.{} it writes a persistent telemetry device ID while starting",
            ORT_REFUSED_FROM.0, ORT_REFUSED_FROM.1
        ));
    }
    Ok(())
}

/// Whether a `DirectML.dll` file version (major, minor, build, revision) is accepted.
#[cfg(any(windows, test))]
pub(crate) fn check_directml_version(version: Option<[u16; 4]>) -> Result<(), String> {
    match version {
        None => Err("System32 DirectML.dll is missing or has no version".into()),
        Some(v) if [v[0], v[1], v[2]] >= MIN_DIRECTML => Ok(()),
        Some(v) => Err(format!(
            "System32 DirectML.dll {}.{}.{}.{} is older than {}.{}.{}",
            v[0], v[1], v[2], v[3], MIN_DIRECTML[0], MIN_DIRECTML[1], MIN_DIRECTML[2]
        )),
    }
}

/// After the sessions exist: exactly one module with this file name is loaded and it is
/// `expected` (compared case-insensitively, as Windows paths are).
#[cfg(windows)]
pub(crate) fn check_single_module(
    modules: &[PathBuf],
    file: &str,
    expected: &Path,
) -> Result<(), String> {
    let lower = |p: &Path| p.to_string_lossy().replace('/', "\\").to_lowercase();
    let found: Vec<&PathBuf> = modules
        .iter()
        .filter(|m| {
            m.file_name()
                .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(file))
        })
        .collect();
    match found.as_slice() {
        [] => Err(format!("{file} is not loaded")),
        [one] if lower(one) == lower(expected) => Ok(()),
        [one] => Err(format!(
            "{file} was loaded from {} instead of {}",
            one.display(),
            expected.display()
        )),
        many => Err(format!(
            "{} copies of {file} are loaded: {}",
            many.len(),
            many.iter()
                .map(|m| m.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// The ONNX Runtime library a configuration loads.
pub(crate) fn runtime_path(config: &Config) -> PathBuf {
    config
        .cuda_runtime
        .clone()
        .unwrap_or_else(|| config.dir.join(RUNTIME_FILE))
}

/// The loaded engine: both sessions and the recognizer's character table.
pub(crate) struct Engine {
    detector: Session,
    recognizer: Session,
    chars: Vec<String>,
    /// For notes and logs, e.g. "PP-OCRv5 (ONNX Runtime 1.24.4, DirectML)".
    pub(crate) description: String,
}

impl Engine {
    /// Verifies and loads everything a configuration names. Every error leaves the engine
    /// unavailable for this process.
    pub(crate) fn open(config: &Config) -> Result<Self, String> {
        let read = |name: &str, expected: &str| -> Result<Vec<u8>, String> {
            let path = config.dir.join(name);
            let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            checked_model(name, &bytes, expected)?;
            Ok(bytes)
        };
        let detector_model = read(DETECTOR.0, DETECTOR.1)?;
        let recognizer_model = read(RECOGNIZER.0, RECOGNIZER.1)?;

        let provider = provider(cfg!(windows), config.cuda_runtime.is_some());
        let runtime = std::path::absolute(runtime_path(config))
            .map_err(|e| format!("ONNX Runtime path: {e}"))?;
        if provider == Provider::DirectMl {
            sys::check_directml_before_load(&runtime)?;
        }
        let version = sys::runtime_version(&runtime)?;
        check_runtime_version(&version)?;

        let environment = ort::init_from(&runtime)
            .map_err(|e| format!("ONNX Runtime could not be loaded: {e}"))?
            .with_name("spectrum-ocr")
            .with_telemetry(false)
            .build()
            .map_err(|e| format!("ONNX Runtime environment: {e}"))?;
        let detector = session(&environment, provider, &detector_model)?;
        let recognizer = session(&environment, provider, &recognizer_model)?;
        sys::check_modules_after_load(&runtime, provider)?;

        let dictionary = recognizer
            .metadata()
            .map_err(|e| e.to_string())?
            .custom("character")
            .ok_or("the recognizer has no 'character' dictionary in its metadata")?;
        Ok(Self {
            detector,
            recognizer,
            chars: pipeline::dictionary(&dictionary),
            description: format!("PP-OCRv5 (ONNX Runtime {version}, {})", provider.name()),
        })
    }

    /// The lines in a BGRA image, in reading order, one reading per place.
    pub(crate) fn read(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> Result<Vec<Line>, String> {
        let boxes = self.detect(width, height, bgra)?;
        let mut lines = self.recognize(width, bgra, &boxes)?;
        pipeline::sort_lines(&mut lines);
        Ok(lines)
    }

    fn detect(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> Result<Vec<pipeline::TextBox>, String> {
        let mut input = pipeline::detector_input(width, height, bgra);
        let shape = [1usize, 3, input.height, input.width];
        let data = std::mem::take(&mut input.data);
        let tensor = Tensor::from_array((shape, data.into_boxed_slice()))
            .map_err(|e| format!("detector input: {e}"))?;
        let outputs = self
            .detector
            .run(ort::inputs![tensor])
            .map_err(|e| format!("detector: {e}"))?;
        let (_, prob) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("detector output: {e}"))?;
        pipeline::text_boxes(&input, prob, width, height)
    }

    fn recognize(
        &mut self,
        width: u32,
        bgra: &[u8],
        boxes: &[pipeline::TextBox],
    ) -> Result<Vec<Line>, String> {
        let mut lines = Vec::new();
        for batch in pipeline::recognition_order(boxes).chunks(pipeline::REC_BATCH) {
            let (data, pad_w) = pipeline::recognizer_input(width, bgra, boxes, batch);
            let shape = [batch.len(), 3, pipeline::REC_HEIGHT, pad_w];
            let tensor = Tensor::from_array((shape, data.into_boxed_slice()))
                .map_err(|e| format!("recognizer input: {e}"))?;
            let outputs = self
                .recognizer
                .run(ort::inputs![tensor])
                .map_err(|e| format!("recognizer: {e}"))?;
            let (shape, probs) = outputs[0]
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("recognizer output: {e}"))?;
            let (steps, classes) = match shape[..] {
                [n, t, c] if n as usize == batch.len() && t > 0 && c > 0 => {
                    (t as usize, c as usize)
                }
                _ => return Err(format!("recognizer output has shape {shape:?}")),
            };
            if classes != self.chars.len() {
                return Err(format!(
                    "the recognizer has {classes} classes but its dictionary {}",
                    self.chars.len()
                ));
            }
            for (k, &i) in batch.iter().enumerate() {
                let rows = &probs[k * steps * classes..][..steps * classes];
                lines.extend(pipeline::decode_line(
                    rows,
                    steps,
                    &self.chars,
                    boxes[i],
                    pad_w,
                ));
            }
        }
        Ok(lines)
    }
}

fn session(
    environment: &ort::environment::Environment,
    provider: Provider,
    model: &[u8],
) -> Result<Session, String> {
    let e = |x: ort::Error<ort::session::builder::SessionBuilder>| x.to_string();
    let builder = Session::builder(environment).map_err(|x| x.to_string())?;
    let mut builder = match provider {
        // DirectML needs both off (ORT's DirectML EP documentation).
        #[cfg(windows)]
        Provider::DirectMl => builder
            .with_memory_pattern(false)
            .map_err(e)?
            .with_parallel_execution(false)
            .map_err(e)?
            .with_execution_providers([ort::ep::DirectML::default().build().error_on_failure()])
            .map_err(e)?,
        #[cfg(not(windows))]
        Provider::DirectMl => return Err("DirectML is Windows-only".into()),
        Provider::Cuda => builder
            .with_execution_providers([ort::ep::CUDA::default().build().error_on_failure()])
            .map_err(e)?,
        Provider::Cpu => builder
            .with_execution_providers([ort::ep::CPU::default().build().error_on_failure()])
            .map_err(e)?,
    };
    builder
        .commit_from_memory(model)
        .map_err(|x| format!("{} session: {x}", provider.name()))
}

#[cfg(windows)]
mod sys {
    use std::path::{Path, PathBuf};

    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    };
    use windows::Win32::System::ProcessStatus::{EnumProcessModules, GetModuleFileNameExW};
    use windows::Win32::System::Threading::GetCurrentProcess;
    use windows::core::{HSTRING, w};

    use super::{Provider, check_directml_version, check_single_module};

    /// (major, minor, build, revision) of a file's version resource.
    pub(super) fn file_version(path: &Path) -> Option<[u16; 4]> {
        let p = HSTRING::from(path.as_os_str());
        // SAFETY: buffers are sized by the API and outlive the calls reading them.
        unsafe {
            let size = GetFileVersionInfoSizeW(&p, None);
            if size == 0 {
                return None;
            }
            let mut buf = vec![0u8; size as usize];
            GetFileVersionInfoW(&p, None, size, buf.as_mut_ptr().cast()).ok()?;
            let mut info: *mut core::ffi::c_void = core::ptr::null_mut();
            let mut len = 0u32;
            if !VerQueryValueW(buf.as_ptr().cast(), w!("\\"), &mut info, &mut len).as_bool()
                || info.is_null()
                || (len as usize) < size_of::<VS_FIXEDFILEINFO>()
            {
                return None;
            }
            let f = &*(info as *const VS_FIXEDFILEINFO);
            Some([
                (f.dwFileVersionMS >> 16) as u16,
                (f.dwFileVersionMS & 0xffff) as u16,
                (f.dwFileVersionLS >> 16) as u16,
                (f.dwFileVersionLS & 0xffff) as u16,
            ])
        }
    }

    pub(super) fn system_directml() -> PathBuf {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        PathBuf::from(root).join("System32").join("DirectML.dll")
    }

    /// The version and placement checks that can be made before ORT is loaded.
    pub(super) fn check_directml_before_load(runtime: &Path) -> Result<(), String> {
        check_directml_version(file_version(&system_directml()))?;
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        for dir in runtime.parent().into_iter().chain(exe_dir.as_deref()) {
            let local = dir.join("DirectML.dll");
            if local.exists() {
                return Err(format!(
                    "{} would be loaded instead of System32's; remove it",
                    local.display()
                ));
            }
        }
        Ok(())
    }

    /// Every module loaded in this process.
    fn loaded_modules() -> Result<Vec<PathBuf>, String> {
        let mut modules = vec![HMODULE::default(); 2048];
        let mut needed = 0u32;
        // SAFETY: the pseudo handle needs no closing; buffers are sized as declared.
        let process = unsafe { GetCurrentProcess() };
        let bytes = (modules.len() * size_of::<HMODULE>()) as u32;
        unsafe { EnumProcessModules(process, modules.as_mut_ptr(), bytes, &mut needed) }
            .map_err(|e| format!("loaded modules could not be listed: {e}"))?;
        let count = needed as usize / size_of::<HMODULE>();
        if count > modules.len() {
            return Err("too many loaded modules to verify".into());
        }
        Ok(modules[..count]
            .iter()
            .filter_map(|m| {
                let mut name = [0u16; 1024];
                let n = unsafe { GetModuleFileNameExW(Some(process), Some(*m), &mut name) };
                (n > 0).then(|| PathBuf::from(String::from_utf16_lossy(&name[..n as usize])))
            })
            .collect())
    }

    pub(super) fn check_modules_after_load(
        runtime: &Path,
        provider: Provider,
    ) -> Result<(), String> {
        let modules = loaded_modules()?;
        check_single_module(&modules, "onnxruntime.dll", runtime)?;
        if provider == Provider::DirectMl {
            check_single_module(&modules, "DirectML.dll", &system_directml())?;
        }
        Ok(())
    }

    pub(super) fn runtime_version(runtime: &Path) -> Result<String, String> {
        // The file version reads 1.24.26.316 for ORT 1.24.4 (major.minor.yy.mmdd). Its
        // major and minor are checked before the library is loaded, so no ORT code runs
        // for a refused version; ORT's own string is then checked as well.
        let v = file_version(runtime)
            .ok_or_else(|| format!("{} is missing or has no version", runtime.display()))?;
        super::check_runtime_version(&format!("{}.{}", v[0], v[1]))?;
        super::sys_common::runtime_version_string(runtime)
    }
}

#[cfg(not(windows))]
mod sys {
    use std::path::Path;

    use super::Provider;

    pub(super) fn check_directml_before_load(_runtime: &Path) -> Result<(), String> {
        Err("DirectML is Windows-only".into())
    }

    pub(super) fn check_modules_after_load(
        _runtime: &Path,
        _provider: Provider,
    ) -> Result<(), String> {
        Ok(())
    }

    pub(super) fn runtime_version(runtime: &Path) -> Result<String, String> {
        super::sys_common::runtime_version_string(runtime)
    }
}

mod sys_common {
    use std::path::Path;

    /// ONNX Runtime's own version string (`OrtGetApiBase()->GetVersionString()`), read
    /// before any ORT environment exists: ORT 1.31+ starts its telemetry (and writes its
    /// device ID) while creating the environment, not while loading. On Linux this is the
    /// only version check, so the library's initializers have run by then. The library
    /// stays loaded for `ort` to reuse.
    pub(super) fn runtime_version_string(runtime: &Path) -> Result<String, String> {
        static LIBRARY: std::sync::OnceLock<libloading::Library> = std::sync::OnceLock::new();
        // SAFETY: loading ONNX Runtime runs only its initializers; the symbol's signature
        // is ORT's stable C ABI entry point.
        let library = unsafe { libloading::Library::new(runtime) }
            .map_err(|e| format!("{}: {e}", runtime.display()))?;
        let version = unsafe {
            let base: libloading::Symbol<unsafe extern "C" fn() -> *const ort::sys::OrtApiBase> =
                library
                    .get(b"OrtGetApiBase")
                    .map_err(|e| format!("{} is not ONNX Runtime: {e}", runtime.display()))?;
            let base = base();
            if base.is_null() {
                return Err("ONNX Runtime returned no API base".into());
            }
            let version = ((*base).GetVersionString)();
            if version.is_null() {
                return Err("ONNX Runtime returned no version".into());
            }
            std::ffi::CStr::from_ptr(version)
                .to_str()
                .map_err(|_| "ONNX Runtime returned a malformed version".to_owned())?
                .to_owned()
        };
        let _ = LIBRARY.set(library);
        Ok(version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn the_engine_is_off_unless_installed_or_named() {
        assert_eq!(config_from(vars(&[]), |_| true), None);
        let base = if cfg!(windows) {
            ("LOCALAPPDATA", "C:\\Users\\a\\AppData\\Local")
        } else {
            ("HOME", "/home/a")
        };
        // The default directory counts only when it exists.
        assert_eq!(config_from(vars(&[base]), |_| false), None);
        let installed = config_from(vars(&[base]), |_| true).unwrap();
        let expected = if cfg!(windows) {
            PathBuf::from("C:\\Users\\a\\AppData\\Local\\UniverseSpectrum\\ocr-engine")
        } else {
            PathBuf::from("/home/a/.local/share/universe-spectrum/ocr-engine")
        };
        assert_eq!(installed.dir, expected);
        assert_eq!(installed.cuda_runtime, None);
        // An explicit directory is used even when missing, so a mistake fails closed.
        let named = config_from(vars(&[base, (ENGINE_VAR, "/opt/ocr")]), |_| false).unwrap();
        assert_eq!(named.dir, PathBuf::from("/opt/ocr"));
        for off in ["off", "OFF", ""] {
            assert_eq!(
                config_from(vars(&[base, (ENGINE_VAR, off)]), |_| true),
                None
            );
        }
    }

    #[test]
    fn cuda_is_only_used_when_the_user_names_a_runtime() {
        let config = config_from(
            vars(&[
                (ENGINE_VAR, "/opt/ocr"),
                (CUDA_VAR, "/venv/libonnxruntime.so"),
            ]),
            |_| true,
        )
        .unwrap();
        assert_eq!(
            config.cuda_runtime,
            Some(PathBuf::from("/venv/libonnxruntime.so"))
        );
        assert_eq!(
            runtime_path(&config),
            PathBuf::from("/venv/libonnxruntime.so")
        );
        let plain =
            config_from(vars(&[(ENGINE_VAR, "/opt/ocr"), (CUDA_VAR, "")]), |_| true).unwrap();
        assert_eq!(plain.cuda_runtime, None);
        assert_eq!(
            runtime_path(&plain),
            PathBuf::from("/opt/ocr").join(RUNTIME_FILE)
        );
    }

    #[test]
    fn each_platform_gets_one_provider_and_no_fallback_chain() {
        assert_eq!(provider(true, false), Provider::DirectMl);
        assert_eq!(provider(false, false), Provider::Cpu);
        assert_eq!(provider(true, true), Provider::Cuda);
        assert_eq!(provider(false, true), Provider::Cuda);
    }

    #[test]
    fn models_must_match_their_pinned_hashes() {
        // SHA-256 of the empty string.
        let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert_eq!(sha256_hex(b""), empty);
        assert!(checked_model("m.onnx", b"", empty).is_ok());
        let error = checked_model("m.onnx", b"tampered", empty).unwrap_err();
        assert!(error.contains("m.onnx does not match"), "{error}");
    }

    #[test]
    fn runtime_versions_outside_the_window_are_refused() {
        for ok in ["1.21.0", "1.24.4", "1.30.1"] {
            assert!(check_runtime_version(ok).is_ok(), "{ok}");
        }
        assert!(check_runtime_version("1.20.2").is_err());
        let telemetry = check_runtime_version("1.31.0").unwrap_err();
        assert!(telemetry.contains("device ID"), "{telemetry}");
        assert!(check_runtime_version("1.32.0").is_err());
        assert!(check_runtime_version("2.0.0").is_err());
        assert!(check_runtime_version("garbage").is_err());
        assert!(check_runtime_version("").is_err());
    }

    #[test]
    fn directml_older_than_1_15_4_or_missing_is_refused() {
        assert!(check_directml_version(Some([1, 15, 4, 0])).is_ok());
        assert!(check_directml_version(Some([1, 15, 6, 2601])).is_ok());
        assert!(check_directml_version(Some([1, 16, 0, 0])).is_ok());
        assert!(check_directml_version(Some([1, 15, 3, 9999])).is_err());
        assert!(check_directml_version(Some([1, 8, 0, 0])).is_err());
        assert!(check_directml_version(None).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn only_the_expected_single_module_is_accepted() {
        let system = PathBuf::from("C:\\Windows\\System32\\DirectML.dll");
        let modules = |list: &[&str]| -> Vec<PathBuf> { list.iter().map(PathBuf::from).collect() };
        let ok = modules(&[
            "C:\\x\\onnxruntime.dll",
            "C:\\WINDOWS\\SYSTEM32\\DirectML.dll",
        ]);
        assert!(check_single_module(&ok, "DirectML.dll", &system).is_ok());
        let wrong = modules(&["C:\\x\\onnxruntime.dll", "C:\\x\\DirectML.dll"]);
        let error = check_single_module(&wrong, "DirectML.dll", &system).unwrap_err();
        assert!(error.contains("instead of"), "{error}");
        let both = modules(&["C:\\Windows\\System32\\DirectML.dll", "C:\\x\\directml.dll"]);
        let error = check_single_module(&both, "DirectML.dll", &system).unwrap_err();
        assert!(error.contains("2 copies"), "{error}");
        let none = modules(&["C:\\x\\onnxruntime.dll"]);
        assert!(check_single_module(&none, "DirectML.dll", &system).is_err());
    }
}
