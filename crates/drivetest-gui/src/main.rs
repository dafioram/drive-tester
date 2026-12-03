//! Drive Test desktop GUI.
//!
//! `drivetest-gui --demo` runs against four simulated drives (no admin rights
//! or hardware needed). On non-Windows systems the demo is always used.
//! `drivetest-gui --check` probes OS and live GPU renderer compatibility.
//! `drivetest-gui --renderer glow` forces the OpenGL renderer (useful on older laptop GPUs).

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod view;

use std::fs::OpenOptions;
use std::future::Future;
use std::io::Write;
use std::path::PathBuf;
use std::pin::pin;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::task::{Context, Poll, Wake, Waker};

use drivetest_core::demo::DemoPlatform;
use drivetest_core::platform::Platform;
use drivetest_core::support::SystemCheck;
use eframe::{Renderer, egui};

static FAILURE_REPORTED: AtomicBool = AtomicBool::new(false);
static STARTUP_LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Eq)]
enum RendererChoice {
    Auto,
    Wgpu,
    Glow,
}

impl RendererChoice {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "wgpu" => Some(Self::Wgpu),
            "glow" | "gl" | "opengl" => Some(Self::Glow),
            _ => None,
        }
    }
}

fn startup_log_path() -> &'static PathBuf {
    STARTUP_LOG_PATH.get_or_init(|| std::env::temp_dir().join("drivetest-gui.log"))
}

fn init_startup_log() {
    let path = startup_log_path();
    if let Ok(mut file) = OpenOptions::new().create(true).write(true).truncate(true).open(path) {
        let _ = writeln!(file, "Drive Test GUI startup log ({})", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
        let _ = file.flush();
    }
}

fn log_step(message: &str) {
    let path = startup_log_path();
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{}] {message}", chrono::Local::now().format("%H:%M:%S%.3f"));
        let _ = file.flush();
    }
}

fn system_check() -> SystemCheck {
    #[cfg(windows)]
    {
        drivetest_win::check_system()
    }
    #[cfg(not(windows))]
    {
        SystemCheck::non_windows()
    }
}

fn write_console_message(message: &str, to_stderr: bool) -> bool {
    #[cfg(windows)]
    {
        drivetest_win::write_to_parent_console(message, to_stderr)
    }
    #[cfg(not(windows))]
    {
        if to_stderr {
            eprint!("{message}");
        } else {
            print!("{message}");
        }
        true
    }
}

fn report_gui_failure(runtime_error: &str) {
    if FAILURE_REPORTED.swap(true, Ordering::SeqCst) {
        return;
    }
    log_step(&format!("FATAL: {runtime_error}"));
    let check = system_check();
    let mut message = check.format_gui_failure(runtime_error);
    message.push_str(&format!("\nStartup log: {}\n", startup_log_path().display()));
    let _ = write_console_message(&format!("\n{message}\n"), true);
    #[cfg(windows)]
    drivetest_win::show_error_dialog("Drive Test GUI — Startup Failed", &message);
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unexpected panic during GUI startup".to_string()
    }
}

/// Minimal `std`-only future executor used to probe `wgpu` adapters during `--check`.
fn block_on<F: Future>(future: F) -> F::Output {
    struct Signal {
        ready: Mutex<bool>,
        condvar: Condvar,
    }
    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            if let Ok(mut ready) = self.ready.lock() {
                *ready = true;
                self.condvar.notify_one();
            }
        }
    }
    let signal = Arc::new(Signal { ready: Mutex::new(false), condvar: Condvar::new() });
    let waker = Waker::from(signal.clone());
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        if let Ok(mut ready) = signal.ready.lock() {
            while !*ready {
                ready = match signal.condvar.wait(ready) {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
            *ready = false;
        }
    }
}

/// Probes each `wgpu` backend individually so a broken driver or incompatible adapter
/// is diagnosed directly rather than only checking DLL presence.
fn probe_wgpu_backends() -> (String, bool) {
    use eframe::wgpu;

    let mut out = String::from("\nLive wgpu renderer probe:\n");
    let mut any_usable = false;

    #[cfg(windows)]
    let backends: &[(&str, wgpu::Backends)] =
        &[("DX12", wgpu::Backends::DX12), ("Vulkan", wgpu::Backends::VULKAN), ("GL", wgpu::Backends::GL)];
    #[cfg(not(windows))]
    let backends: &[(&str, wgpu::Backends)] =
        &[("Vulkan", wgpu::Backends::VULKAN), ("Metal", wgpu::Backends::METAL), ("GL", wgpu::Backends::GL)];

    for &(name, backend) in backends {
        log_step(&format!("check: probing wgpu backend {name}"));
        let probe = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends: backend,
                flags: wgpu::InstanceFlags::empty(),
                ..wgpu::InstanceDescriptor::new_without_display_handle()
            });
            let adapters = block_on(instance.enumerate_adapters(backend));
            let mut lines = Vec::new();
            let mut usable = false;
            if adapters.is_empty() {
                lines.push(format!("  [{name:<6}] no adapters found"));
            } else {
                for adapter in &adapters {
                    let info = adapter.get_info();
                    let limits = if info.backend == wgpu::Backend::Gl {
                        wgpu::Limits { max_texture_dimension_2d: 8192, ..wgpu::Limits::downlevel_webgl2_defaults() }
                    } else {
                        wgpu::Limits { max_texture_dimension_2d: 8192, ..wgpu::Limits::default() }
                    };
                    let desc = wgpu::DeviceDescriptor {
                        label: Some("drivetest-check"),
                        required_limits: limits,
                        ..Default::default()
                    };
                    let device_status = match block_on(adapter.request_device(&desc)) {
                        Ok(_) => {
                            usable = true;
                            "device OK".to_string()
                        }
                        Err(e) => format!("device FAILED: {e}"),
                    };
                    lines.push(format!(
                        "  [{name:<6}] {} ({:?}, driver: {} {}) -> {device_status}",
                        info.name, info.device_type, info.driver, info.driver_info
                    ));
                }
            }
            (lines, usable)
        }));
        match probe {
            Ok((lines, usable)) => {
                any_usable |= usable;
                for line in lines {
                    out.push_str(&line);
                    out.push('\n');
                }
            }
            Err(payload) => {
                out.push_str(&format!("  [{name:<6}] PANICKED: {}\n", panic_payload_message(payload.as_ref())));
            }
        }
    }
    out.push_str(&format!("Startup log: {}\n", startup_log_path().display()));
    out.push_str("Tip: if DX12/Vulkan fails or crashes on an older GPU, run `drivetest-gui.exe --renderer glow`.\n");
    (out, any_usable)
}

fn choose_platform(demo_flag: bool) -> (Arc<dyn Platform>, bool) {
    #[cfg(windows)]
    if !demo_flag {
        return (Arc::new(drivetest_win::WinPlatform::new()), false);
    }
    let _ = demo_flag;
    (Arc::new(DemoPlatform::new()), true)
}

fn parse_renderer_arg(args: &[String]) -> Result<RendererChoice, String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--renderer" {
            let value = iter
                .next()
                .ok_or_else(|| "Missing value after --renderer (expected auto, wgpu, or glow).".to_string())?;
            return RendererChoice::parse(value)
                .ok_or_else(|| format!("Unknown --renderer value '{value}' (expected auto, wgpu, or glow)."));
        }
        if let Some(value) = arg.strip_prefix("--renderer=") {
            return RendererChoice::parse(value)
                .ok_or_else(|| format!("Unknown --renderer value '{value}' (expected auto, wgpu, or glow)."));
        }
    }
    if let Ok(env_val) = std::env::var("DRIVETEST_RENDERER") {
        return RendererChoice::parse(&env_val)
            .ok_or_else(|| format!("Unknown DRIVETEST_RENDERER value '{env_val}' (expected auto, wgpu, or glow)."));
    }
    Ok(RendererChoice::Auto)
}

fn make_native_options(demo: bool, renderer: Renderer) -> eframe::NativeOptions {
    let mut options = eframe::NativeOptions {
        renderer,
        viewport: egui::ViewportBuilder::default()
            .with_title(if demo { "Drive Test (demo drives)" } else { "Drive Test" })
            .with_inner_size([1280.0, 840.0])
            .with_min_inner_size([960.0, 640.0]),
        ..Default::default()
    };
    // On Windows, avoid probing legacy Vulkan ICDs (e.g. older Intel Skylake/HD 520 drivers)
    // unless the user explicitly requested a backend via `WGPU_BACKEND`.
    #[cfg(windows)]
    if renderer == Renderer::Wgpu
        && std::env::var_os("WGPU_BACKEND").is_none()
        && let eframe::egui_wgpu::WgpuSetup::CreateNew(ref mut setup) = options.wgpu_options.wgpu_setup
    {
        setup.instance_descriptor.backends = eframe::wgpu::Backends::DX12;
    }
    options
}

fn run_with_renderer(platform: Arc<dyn Platform>, demo: bool, renderer: Renderer) -> Result<(), String> {
    let label = match renderer {
        Renderer::Wgpu => "wgpu",
        Renderer::Glow => "glow (OpenGL)",
    };
    log_step(&format!("launching eframe with renderer={label}"));
    let options = make_native_options(demo, renderer);
    let app_created = Arc::new(AtomicBool::new(false));
    let created_flag = app_created.clone();
    let result = eframe::run_native(
        "Drive Test",
        options,
        Box::new(move |_cc| {
            created_flag.store(true, Ordering::SeqCst);
            log_step(&format!("app created successfully with renderer={label}"));
            Ok(Box::new(app::DriveTestApp::new(platform, demo)))
        }),
    );
    match result {
        Ok(()) if app_created.load(Ordering::SeqCst) => {
            log_step(&format!("eframe exited cleanly (renderer={label})"));
            Ok(())
        }
        Ok(()) => Err(format!("eframe ({label}) exited before creating the application window")),
        Err(err) => Err(format!("{label}: {err}")),
    }
}

fn main() -> ExitCode {
    init_startup_log();
    let args: Vec<String> = std::env::args().skip(1).collect();
    log_step(&format!("args: {args:?}"));

    #[cfg(windows)]
    drivetest_win::install_crash_handler(startup_log_path());

    if args.iter().any(|a| a == "-h" || a == "--help") {
        let help = "Drive Test desktop GUI\n\n\
            Usage: drivetest-gui [--demo] [--check] [--renderer auto|wgpu|glow]\n\n\
            Options:\n  \
              --demo                     Use four simulated drives instead of real hardware\n  \
              --check                    Check OS, graphics drivers and live wgpu adapters, then exit\n  \
              --renderer auto|wgpu|glow  Choose renderer (default: auto, tries wgpu then OpenGL/glow)\n  \
              -h, --help                 Show this help message\n";
        let printed = write_console_message(help, false);
        #[cfg(windows)]
        if !printed {
            drivetest_win::show_info_dialog("Drive Test GUI", help);
        }
        #[cfg(not(windows))]
        let _ = printed;
        return ExitCode::SUCCESS;
    }

    if args.iter().any(|a| a == "--check") {
        let check = system_check();
        let mut report = check.format_report();
        let (wgpu_probe, any_wgpu) = probe_wgpu_backends();
        report.push_str(&wgpu_probe);
        log_step("check completed");
        let printed = write_console_message(&report, false);
        let ok = check.gui_supported && any_wgpu;
        #[cfg(windows)]
        if !printed {
            if ok {
                drivetest_win::show_info_dialog("Drive Test GUI — Compatibility Check", &report);
            } else {
                drivetest_win::show_error_dialog("Drive Test GUI — Compatibility Check", &report);
            }
        }
        #[cfg(not(windows))]
        let _ = printed;
        return if ok { ExitCode::SUCCESS } else { ExitCode::from(2) };
    }

    let renderer_choice = match parse_renderer_arg(&args) {
        Ok(choice) => choice,
        Err(err) => {
            report_gui_failure(&err);
            return ExitCode::from(2);
        }
    };

    let demo_flag = args.iter().any(|a| a == "--demo");
    let (platform, demo) = choose_platform(demo_flag);

    // Report panics immediately inside the hook as well as via `catch_unwind`, because
    // panics on worker threads or across `extern "system"` callbacks abort without unwinding.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = panic_payload_message(info.payload());
        let detail = match info.location() {
            Some(loc) => format!("{payload} (at {}:{})", loc.file(), loc.line()),
            None => payload,
        };
        report_gui_failure(&format!("GUI panicked: {detail}"));
        prev_hook(info);
    }));

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match renderer_choice {
        RendererChoice::Glow => run_with_renderer(platform, demo, Renderer::Glow),
        RendererChoice::Wgpu => run_with_renderer(platform, demo, Renderer::Wgpu),
        RendererChoice::Auto => match run_with_renderer(platform.clone(), demo, Renderer::Wgpu) {
            Ok(()) => Ok(()),
            Err(wgpu_err) => {
                log_step(&format!("wgpu failed ({wgpu_err}); falling back to glow (OpenGL)"));
                match run_with_renderer(platform, demo, Renderer::Glow) {
                    Ok(()) => Ok(()),
                    Err(glow_err) => Err(format!("wgpu failed ({wgpu_err}); OpenGL fallback also failed ({glow_err})")),
                }
            }
        },
    }));

    match outcome {
        Ok(Ok(())) => ExitCode::SUCCESS,
        Ok(Err(err)) => {
            report_gui_failure(&err);
            ExitCode::from(2)
        }
        Err(payload) => {
            report_gui_failure(&format!("GUI panicked during startup: {}", panic_payload_message(payload.as_ref())));
            ExitCode::from(2)
        }
    }
}
