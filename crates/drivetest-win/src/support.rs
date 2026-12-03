//! Windows system compatibility checks and GUI failure reporting.
//!
//! Probes the OS version, display adapters, DirectX 12, Vulkan and OpenGL
//! libraries, and provides console/dialog output for `windows_subsystem = "windows"`
//! binaries that would otherwise exit silently when launched from PowerShell or Explorer.

use std::ffi::c_void;
use std::io::Write;
use std::mem::{size_of, transmute};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use drivetest_core::support::{CheckItem, CheckStatus, SystemCheck};
use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Graphics::Gdi::{
    DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, EnumDisplayDevicesW,
};
use windows_sys::Win32::Storage::FileSystem::WriteFile;
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, WriteConsoleW,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS, SetUnhandledExceptionFilter,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
    GetModuleHandleExW, GetModuleHandleW, GetProcAddress, LoadLibraryW,
};
use windows_sys::Win32::UI::Shell::IsUserAnAdmin;
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW};

use crate::handle::{from_wide, wide};

struct LoadedLibrary(HMODULE);

impl LoadedLibrary {
    fn load(name: &str) -> Option<Self> {
        let w = wide(name);
        // SAFETY: `w` is null-terminated and outlives the call.
        let handle = unsafe { LoadLibraryW(w.as_ptr()) };
        if handle.is_null() { None } else { Some(Self(handle)) }
    }

    fn raw(&self) -> HMODULE {
        self.0
    }
}

impl Drop for LoadedLibrary {
    fn drop(&mut self) {
        // SAFETY: handle came from `LoadLibraryW` and is freed once.
        unsafe { FreeLibrary(self.0) };
    }
}

#[repr(C)]
struct RtlOsVersionInfoW {
    os_version_info_size: u32,
    major_version: u32,
    minor_version: u32,
    build_number: u32,
    platform_id: u32,
    csd_version: [u16; 128],
}

#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const IID_ID3D12_DEVICE: Guid =
    Guid { data1: 0x1898_19f1, data2: 0x1db6, data3: 0x4b57, data4: [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7] };
const D3D_FEATURE_LEVEL_11_0: u32 = 0xB000;

/// Reads the true Windows version via `ntdll!RtlGetVersion` (not affected by manifest lies).
fn windows_version() -> Option<(u32, u32, u32)> {
    let ntdll = wide("ntdll.dll");
    // SAFETY: `ntdll.dll` is always loaded in every Windows process.
    let module = unsafe { GetModuleHandleW(ntdll.as_ptr()) };
    if module.is_null() {
        return None;
    }
    // SAFETY: `RtlGetVersion` is a null-terminated ASCII symbol name.
    let proc = unsafe { GetProcAddress(module, c"RtlGetVersion".as_ptr().cast()) }?;
    // SAFETY: `RtlGetVersion` has the exact `extern "system" fn(*mut RtlOsVersionInfoW) -> i32` signature.
    let rtl_get_version: unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32 = unsafe { transmute(proc) };
    let mut info = RtlOsVersionInfoW {
        os_version_info_size: size_of::<RtlOsVersionInfoW>() as u32,
        major_version: 0,
        minor_version: 0,
        build_number: 0,
        platform_id: 0,
        csd_version: [0; 128],
    };
    // SAFETY: `info` is properly initialized with its struct size.
    let status = unsafe { rtl_get_version(&mut info) };
    (status == 0).then_some((info.major_version, info.minor_version, info.build_number))
}

/// Active display adapters reported by Windows (`EnumDisplayDevicesW`).
fn display_adapters() -> Vec<(String, bool)> {
    let mut adapters: Vec<(String, bool)> = Vec::new();
    for index in 0u32..64 {
        // SAFETY: plain-old-data Win32 struct.
        let mut dev: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
        dev.cb = size_of::<DISPLAY_DEVICEW>() as u32;
        // SAFETY: `dev.cb` is set to the struct size.
        if unsafe { EnumDisplayDevicesW(null(), index, &mut dev, 0) } == 0 {
            break;
        }
        if dev.StateFlags & DISPLAY_DEVICE_ACTIVE == 0 {
            continue;
        }
        let name = from_wide(&dev.DeviceString).trim().to_string();
        if name.is_empty() {
            continue;
        }
        let primary = dev.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0;
        if let Some(existing) = adapters.iter_mut().find(|(n, _)| n == &name) {
            existing.1 |= primary;
        } else {
            adapters.push((name, primary));
        }
    }
    adapters
}

fn describe_hresult(hr: i32) -> &'static str {
    match hr as u32 {
        0x887A_0004 => "DXGI_ERROR_UNSUPPORTED (GPU or driver does not support DirectX 12 Feature Level 11.0)",
        0x887A_0002 => "DXGI_ERROR_NOT_FOUND (no compatible display adapter found)",
        0x8000_4002 => "E_NOINTERFACE (DirectX 12 interface not supported)",
        0x8007_0005 => "E_ACCESSDENIED (access denied)",
        _ => "device check failed",
    }
}

/// Probes whether the primary display adapter supports DirectX 12 Feature Level 11.0
/// using the documented `ppDevice = NULL` dry-run call to `D3D12CreateDevice`.
fn check_d3d12() -> CheckItem {
    let Some(lib) = LoadedLibrary::load("d3d12.dll") else {
        return CheckItem {
            name: "DirectX 12".into(),
            status: CheckStatus::Unsupported,
            detail: "d3d12.dll could not be loaded; DirectX 12 is not available on this Windows installation.".into(),
        };
    };
    // SAFETY: `lib` is a valid loaded handle and symbol name is null-terminated ASCII.
    let Some(proc) = (unsafe { GetProcAddress(lib.raw(), c"D3D12CreateDevice".as_ptr().cast()) }) else {
        return CheckItem {
            name: "DirectX 12".into(),
            status: CheckStatus::Unsupported,
            detail: "d3d12.dll does not export D3D12CreateDevice.".into(),
        };
    };
    type CreateDeviceFn = unsafe extern "system" fn(*mut c_void, u32, *const Guid, *mut *mut c_void) -> i32;
    // SAFETY: `D3D12CreateDevice` matches this exact Win32 ABI.
    let create_device: CreateDeviceFn = unsafe { transmute(proc) };
    // SAFETY: passing `null_mut()` for `pAdapter` tests the default adapter and `null_mut()`
    // for `ppDevice` checks support without allocating a device.
    let hr = unsafe { create_device(null_mut(), D3D_FEATURE_LEVEL_11_0, &IID_ID3D12_DEVICE, null_mut()) };
    if hr >= 0 {
        CheckItem {
            name: "DirectX 12".into(),
            status: CheckStatus::Ok,
            detail: "DirectX 12 (Feature Level 11.0+) is supported by the primary display adapter.".into(),
        }
    } else {
        CheckItem {
            name: "DirectX 12".into(),
            status: CheckStatus::Unsupported,
            detail: format!(
                "Not supported by primary display adapter: {} (HRESULT 0x{:08X}).",
                describe_hresult(hr),
                hr as u32
            ),
        }
    }
}

/// Runs Windows OS, privilege and graphics compatibility checks.
pub fn check_system() -> SystemCheck {
    // SAFETY: no arguments.
    let elevated = unsafe { IsUserAnAdmin() != 0 };
    let mut checks = Vec::new();

    let (os, os_supported) = match windows_version() {
        Some((major, minor, build)) if major > 10 || (major == 10 && build >= 22_000) => {
            let label = format!("Windows 11 ({major}.{minor}, build {build})");
            checks.push(CheckItem { name: "Operating system".into(), status: CheckStatus::Ok, detail: label.clone() });
            (label, true)
        }
        Some((10, minor, build)) => {
            let label = format!("Windows 10 (10.{minor}, build {build})");
            if build < 18_362 {
                checks.push(CheckItem {
                    name: "Operating system".into(),
                    status: CheckStatus::Warning,
                    detail: format!(
                        "{label} — older Windows 10 build (pre-1903); NVMe self-tests require build 18362+, and older graphics/storage drivers may limit GUI or health features."
                    ),
                });
            } else {
                checks.push(CheckItem {
                    name: "Operating system".into(),
                    status: CheckStatus::Ok,
                    detail: label.clone(),
                });
            }
            (label, true)
        }
        Some((major, minor, build)) => {
            let label = format!("Windows {major}.{minor} (build {build})");
            checks.push(CheckItem {
                name: "Operating system".into(),
                status: CheckStatus::Unsupported,
                detail: format!("{label} — Drive Test requires Windows 10 or Windows 11."),
            });
            (label, false)
        }
        None => {
            let label = "Windows (version unknown)".to_string();
            checks.push(CheckItem {
                name: "Operating system".into(),
                status: CheckStatus::Warning,
                detail: "Could not query Windows version via RtlGetVersion.".into(),
            });
            (label, true)
        }
    };

    checks.push(CheckItem {
        name: "Administrator rights".into(),
        status: if elevated { CheckStatus::Ok } else { CheckStatus::Warning },
        detail: if elevated {
            "Running as administrator.".into()
        } else {
            "Not running as administrator — raw disk access and ATA SMART / NVMe health reads will be denied.".into()
        },
    });

    let adapters = display_adapters();
    let has_display = !adapters.is_empty();
    let only_basic_adapter =
        has_display && adapters.iter().all(|(name, _)| name.eq_ignore_ascii_case("Microsoft Basic Display Adapter"));
    let adapter_item = if !has_display {
        CheckItem {
            name: "Display adapter".into(),
            status: CheckStatus::Unsupported,
            detail: "No active display adapter detected (headless or non-interactive session).".into(),
        }
    } else {
        let joined = adapters
            .iter()
            .map(|(name, primary)| if *primary { format!("{name} (primary)") } else { name.clone() })
            .collect::<Vec<_>>()
            .join(", ");
        if only_basic_adapter {
            CheckItem {
                name: "Display adapter".into(),
                status: CheckStatus::Warning,
                detail: format!(
                    "{joined} — generic Windows fallback driver; install the Intel / AMD / NVIDIA driver for hardware graphics acceleration."
                ),
            }
        } else {
            CheckItem { name: "Display adapter".into(), status: CheckStatus::Ok, detail: joined }
        }
    };
    checks.push(adapter_item);

    let d3d12 = check_d3d12();
    let d3d12_ok = d3d12.status == CheckStatus::Ok;
    checks.push(d3d12);

    let vulkan_ok = LoadedLibrary::load("vulkan-1.dll").is_some();
    checks.push(CheckItem {
        name: "Vulkan runtime".into(),
        status: if vulkan_ok || d3d12_ok { CheckStatus::Ok } else { CheckStatus::Warning },
        detail: if vulkan_ok {
            "vulkan-1.dll is installed (actual support depends on the GPU driver).".into()
        } else if d3d12_ok {
            "vulkan-1.dll is not installed (optional because DirectX 12 is supported).".into()
        } else {
            "vulkan-1.dll is not installed.".into()
        },
    });

    let opengl_ok = LoadedLibrary::load("opengl32.dll").is_some();
    checks.push(CheckItem {
        name: "OpenGL".into(),
        status: if opengl_ok { CheckStatus::Ok } else { CheckStatus::Unsupported },
        detail: if opengl_ok {
            if only_basic_adapter {
                "opengl32.dll is present, but Microsoft Basic Display Adapter only provides OpenGL 1.1 software rendering.".into()
            } else {
                "opengl32.dll is present (hardware OpenGL version depends on the GPU driver).".into()
            }
        } else {
            "opengl32.dll could not be loaded.".into()
        },
    });

    let gui_supported = os_supported && has_display && (d3d12_ok || vulkan_ok);
    let summary = if gui_supported {
        "Supported (graphics prerequisites detected).".into()
    } else if !os_supported {
        "Unsupported: requires Windows 10 or 11.".into()
    } else if !has_display {
        "Unsupported: no active display adapter detected.".into()
    } else {
        "Likely unsupported: neither DirectX 12 (Feature Level 11.0+) nor Vulkan was detected on the primary GPU; the GUI may fail to start unless software rendering or a vendor driver works.".into()
    };

    SystemCheck {
        os,
        elevated,
        gui_supported,
        summary,
        checks,
        notes: vec![
            "Drive Test is a self-contained native binary; Python, .NET, and Java are not required.".into(),
            "Run `drivetest-gui.exe --check` to probe live wgpu/GPU backends, or `drivetest-gui.exe --renderer glow` to force OpenGL on older laptop GPUs.".into(),
            "If the GUI cannot open on an older laptop GPU, use `drivetest.exe` from an Administrator PowerShell or Command Prompt.".into(),
        ],
    }
}

/// Writes `text` to the parent console (PowerShell / cmd) or redirected pipe/file.
///
/// Works for `windows_subsystem = "windows"` binaries by attaching to the parent
/// console when no standard handle is already bound. Returns `true` if output was written.
pub fn write_to_parent_console(text: &str, to_stderr: bool) -> bool {
    let std_id = if to_stderr { STD_ERROR_HANDLE } else { STD_OUTPUT_HANDLE };
    // SAFETY: Win32 console handle lookup.
    let mut handle = unsafe { GetStdHandle(std_id) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        // SAFETY: attaching to parent console is safe when no console is attached.
        let attached = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } != 0;
        if !attached {
            return false;
        }
        // SAFETY: fetch handle after attaching.
        handle = unsafe { GetStdHandle(std_id) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        }
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return false;
        }
    }

    let utf16: Vec<u16> = text.encode_utf16().collect();
    let mut written = 0u32;
    // SAFETY: `handle` is valid and `utf16` stays alive for the call.
    if unsafe { WriteConsoleW(handle, utf16.as_ptr().cast(), utf16.len() as u32, &mut written, null()) } != 0 {
        return true;
    }
    // Handle may be a redirected pipe or file rather than an interactive console buffer.
    let bytes = text.as_bytes();
    // SAFETY: `handle` is valid and `bytes` stays alive for the call.
    unsafe { WriteFile(handle, bytes.as_ptr().cast(), bytes.len() as u32, &mut written, null_mut()) != 0 }
}

/// Shows a modal Windows error message box.
pub fn show_error_dialog(title: &str, message: &str) {
    let t = wide(title);
    let m = wide(message);
    // SAFETY: both strings are null-terminated UTF-16 and outlive the call.
    unsafe { MessageBoxW(null_mut(), m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONERROR) };
}

/// Shows a modal Windows informational message box.
pub fn show_info_dialog(title: &str, message: &str) {
    let t = wide(title);
    let m = wide(message);
    // SAFETY: both strings are null-terminated UTF-16 and outlive the call.
    unsafe { MessageBoxW(null_mut(), m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONINFORMATION) };
}

static CRASH_LOG_PATH: OnceLock<PathBuf> = OnceLock::new();
static CRASH_REPORTED: AtomicBool = AtomicBool::new(false);

fn exception_name(code: u32) -> &'static str {
    match code {
        0xC000_0005 => "EXCEPTION_ACCESS_VIOLATION",
        0xC000_001D => "EXCEPTION_ILLEGAL_INSTRUCTION",
        0xC000_0094 => "EXCEPTION_INT_DIVIDE_BY_ZERO",
        0xC000_00FD => "EXCEPTION_STACK_OVERFLOW",
        0xC000_0409 => "STATUS_STACK_BUFFER_OVERRUN",
        0x8000_0003 => "EXCEPTION_BREAKPOINT",
        _ => "UNHANDLED_WINDOWS_EXCEPTION",
    }
}

fn module_for_address(addr: *const c_void) -> Option<String> {
    if addr.is_null() {
        return None;
    }
    let mut module: HMODULE = null_mut();
    // SAFETY: `addr` is inspected read-only by Win32; `UNCHANGED_REFCOUNT` avoids refcount leak.
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            addr.cast(),
            &mut module,
        )
    };
    if ok == 0 || module.is_null() {
        return None;
    }
    let mut buf = [0u16; 520];
    // SAFETY: `module` is valid and `buf` is sized for its length.
    let n = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) };
    (n > 0 && (n as usize) < buf.len()).then(|| from_wide(&buf[..n as usize]))
}

unsafe extern "system" fn unhandled_exception_filter(info: *const EXCEPTION_POINTERS) -> i32 {
    if CRASH_REPORTED.swap(true, Ordering::SeqCst) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let (code, addr) = if !info.is_null() {
        // SAFETY: `info` is provided by Windows SEH dispatch.
        let record = unsafe { (*info).ExceptionRecord };
        if !record.is_null() {
            // SAFETY: `record` is valid during the filter callback.
            unsafe { ((*record).ExceptionCode as u32, (*record).ExceptionAddress as *const c_void) }
        } else {
            (0, null())
        }
    } else {
        (0, null())
    };
    let module = module_for_address(addr).unwrap_or_else(|| "unknown module".into());
    let log_note = CRASH_LOG_PATH.get().map(|p| format!("\nStartup log: {}\n", p.display())).unwrap_or_default();
    let message = format!(
        "Drive Test GUI crashed with a Windows native exception.\n\n\
         Exception: {} (0x{:08X})\n\
         Address:   0x{:016X}\n\
         Module:    {}\n\
         {}\n\
         This usually indicates a graphics driver crash (for example, an older Intel / AMD / NVIDIA DirectX 12 or Vulkan driver).\n\n\
         What you can try:\n  \
           1. Run with the OpenGL renderer: drivetest-gui.exe --renderer glow\n  \
           2. Run `drivetest-gui.exe --check` to test each graphics backend individually.\n  \
           3. Update your graphics driver, or use `drivetest.exe` from an Administrator terminal.\n",
        exception_name(code),
        code,
        addr as usize,
        module,
        log_note
    );
    if let Some(path) = CRASH_LOG_PATH.get()
        && let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path)
    {
        let _ = writeln!(f, "\n[CRASH]\n{message}");
        let _ = f.flush();
    }
    let _ = write_to_parent_console(&format!("\n{message}\n"), true);
    show_error_dialog("Drive Test GUI — Native Crash", &message);
    EXCEPTION_CONTINUE_SEARCH
}

/// Installs a Windows unhandled-exception filter so native crashes (e.g. inside a GPU
/// driver DLL) report the exception code and faulting module instead of exiting silently.
pub fn install_crash_handler(log_path: &Path) {
    let _ = CRASH_LOG_PATH.set(log_path.to_path_buf());
    // SAFETY: registering a process-wide top-level SEH filter.
    unsafe { SetUnhandledExceptionFilter(Some(unhandled_exception_filter)) };
}
