//! System and GUI compatibility checks shared by the CLI, GUI and platform layer.
//!
//! Plain-language diagnostics explaining why the desktop GUI or hardware health
//! features may not be supported on a given machine (for example, older Windows
//! 10 laptops without DirectX 12 / Vulkan graphics drivers).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    Warning,
    Unsupported,
}

impl CheckStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warning => "WARNING",
            Self::Unsupported => "UNSUPPORTED",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckItem {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemCheck {
    pub os: String,
    pub elevated: bool,
    pub gui_supported: bool,
    pub summary: String,
    pub checks: Vec<CheckItem>,
    pub notes: Vec<String>,
}

impl SystemCheck {
    /// Non-Windows fallback report (Linux / macOS demo-only builds).
    pub fn non_windows() -> Self {
        let os = format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH);
        let has_display = std::env::var_os("DISPLAY").is_some()
            || std::env::var_os("WAYLAND_DISPLAY").is_some()
            || cfg!(target_os = "macos");
        let checks = vec![
            CheckItem {
                name: "Operating system".into(),
                status: CheckStatus::Warning,
                detail: format!(
                    "{os} — physical drive access is only implemented on Windows; this build runs in demo mode."
                ),
            },
            CheckItem {
                name: "Graphical session".into(),
                status: if has_display { CheckStatus::Ok } else { CheckStatus::Unsupported },
                detail: if has_display {
                    "Display environment detected".into()
                } else {
                    "No graphical display session (DISPLAY / WAYLAND_DISPLAY is unset)".into()
                },
            },
        ];
        let summary = if has_display {
            "GUI should be able to start in demo mode; physical drives require Windows 10 or 11.".into()
        } else {
            "GUI cannot start without a graphical session; use `drivetest --demo` from the terminal.".into()
        };
        Self {
            os,
            elevated: false,
            gui_supported: has_display,
            summary,
            checks,
            notes: vec![
                "Drive Test is a self-contained native binary; Python, .NET, and Java are not required.".into(),
            ],
        }
    }

    /// Plain-language multi-line compatibility report for CLI / `--check`.
    pub fn format_report(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("System: {}\n", self.os));
        out.push_str(&format!("GUI compatibility: {}\n", self.summary));
        for item in &self.checks {
            out.push_str(&format!("  [{:<11}] {}: {}\n", item.status.label(), item.name, item.detail));
        }
        for note in &self.notes {
            out.push_str(&format!("Note: {note}\n"));
        }
        out
    }

    /// Detailed diagnostic message shown when `drivetest-gui` fails to start.
    pub fn format_gui_failure(&self, runtime_error: &str) -> String {
        let mut out = String::new();
        out.push_str("Drive Test GUI could not start on this computer.\n\n");
        out.push_str(&format!("Startup error:\n  {runtime_error}\n\n"));

        let problems: Vec<&CheckItem> = self.checks.iter().filter(|item| item.status != CheckStatus::Ok).collect();
        if !problems.is_empty() {
            out.push_str("Detected compatibility issues:\n");
            for item in problems {
                out.push_str(&format!("  - [{}] {}: {}\n", item.status.label(), item.name, item.detail));
            }
            out.push('\n');
        }

        out.push_str(&format!("System: {}\n", self.os));
        for item in self.checks.iter().filter(|item| item.status == CheckStatus::Ok) {
            out.push_str(&format!("  - [OK] {}: {}\n", item.name, item.detail));
        }
        out.push('\n');

        out.push_str("What Drive Test requires:\n");
        out.push_str("  - Drive Test is a self-contained native Rust app; you do NOT need Python, .NET, or Java.\n");
        out.push_str("  - The GUI renders via wgpu (DirectX 12 / Vulkan) with an OpenGL (glow) fallback and requires a working Windows 10/11 graphics driver.\n");
        out.push_str("  - Older laptop GPUs (such as Intel Skylake/HD 520 legacy drivers) or the Microsoft Basic Display Adapter can fail or crash in DirectX 12/Vulkan drivers.\n\n");

        out.push_str("What you can try:\n");
        out.push_str("  1. Try the OpenGL renderer directly: `drivetest-gui.exe --renderer glow`\n");
        out.push_str("  2. Try forcing another wgpu backend in PowerShell: `$env:WGPU_BACKEND=\"dx12\"; .\\drivetest-gui.exe` (or `\"gl\"` / `\"vulkan\"`).\n");
        out.push_str("  3. Run `drivetest-gui.exe --check` to probe each graphics backend individually.\n");
        out.push_str("  4. Install or update the laptop's vendor graphics driver (Intel / AMD / NVIDIA).\n");
        out.push_str("  5. Use the CLI (`drivetest.exe`) from an Administrator terminal — it does not require GPU acceleration.\n");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_failure_report_explains_causes_and_no_python_needed() {
        let check = SystemCheck {
            os: "Windows 10 (build 17763)".into(),
            elevated: true,
            gui_supported: false,
            summary: "Graphics driver does not support DirectX 12 or Vulkan.".into(),
            checks: vec![
                CheckItem {
                    name: "DirectX 12".into(),
                    status: CheckStatus::Unsupported,
                    detail: "D3D12CreateDevice failed (DXGI_ERROR_UNSUPPORTED)".into(),
                },
                CheckItem {
                    name: "Operating system".into(),
                    status: CheckStatus::Ok,
                    detail: "Windows 10 (build 17763)".into(),
                },
            ],
            notes: vec![],
        };
        let msg = check.format_gui_failure("wgpu error: No suitable adapter found");
        assert!(msg.contains("wgpu error: No suitable adapter found"));
        assert!(msg.contains("DirectX 12"));
        assert!(msg.contains("do NOT need Python"));
        assert!(msg.contains("drivetest.exe"));
    }
}
