//! System Diagnostics Module
//!
//! Provides configuration checks and evidence-based audio resilience reports.
//! Configuration and playback counters alone cannot identify faulty drivers.
//!
//! ## Metrics Collected
//! - Timer resolution (system interrupt frequency)
//! - CPU information and frequency
//! - Memory availability and pressure
//! - Power plan (affects CPU throttling)
//! - Audio device enumeration
//! - In-process playback evidence (when an actual snapshot is supplied)
//!
//! ## Architecture Note
//! DPC/ISR attribution requires separate correlated evidence such as Windows
//! ETW scheduling traces. This module does not capture traces or estimate DPC/ISR
//! latency from user-mode timers or playback counters.

use serde::{Deserialize, Serialize};

mod audio;
mod cpu;
mod memory;
mod power;
mod report;
mod resilience;
mod timer;

pub use audio::*;
pub use cpu::*;
pub use memory::*;
pub use power::*;
pub use resilience::*;
pub use timer::*;

/// Overall system readiness rating for audio work
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioReadiness {
    /// System is well-configured for low-latency audio
    Excellent,
    /// System should handle audio fine
    Good,
    /// Some issues detected, may have occasional glitches
    Fair,
    /// Significant issues detected, likely to have audio problems
    Poor,
}

impl AudioReadiness {
    pub fn as_str(&self) -> &'static str {
        match self {
            AudioReadiness::Excellent => "Excellent",
            AudioReadiness::Good => "Good",
            AudioReadiness::Fair => "Fair",
            AudioReadiness::Poor => "Poor",
        }
    }

    pub fn emoji(&self) -> &'static str {
        match self {
            AudioReadiness::Excellent => "🟢",
            AudioReadiness::Good => "🟡",
            AudioReadiness::Fair => "🟠",
            AudioReadiness::Poor => "🔴",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            AudioReadiness::Excellent => "System is optimally configured for low-latency audio",
            AudioReadiness::Good => "System should handle audio playback without issues",
            AudioReadiness::Fair => {
                "Some configuration issues detected; occasional glitches possible"
            }
            AudioReadiness::Poor => "Significant issues detected; audio problems likely",
        }
    }
}

/// A single diagnostic check result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticCheck {
    pub name: String,
    pub category: String,
    pub status: CheckStatus,
    pub value: String,
    pub recommendation: Option<String>,
}

/// Status of a diagnostic check
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Pass,
    Warning,
    Fail,
    Info,
}

impl CheckStatus {
    pub fn emoji(&self) -> &'static str {
        match self {
            CheckStatus::Pass => "✓",
            CheckStatus::Warning => "⚠",
            CheckStatus::Fail => "✗",
            CheckStatus::Info => "ℹ",
        }
    }
}

/// Complete system diagnostic report
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticReport {
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub overall_rating: AudioReadiness,
    pub checks: Vec<DiagnosticCheck>,
    pub timer_info: Option<TimerInfo>,
    pub cpu_info: Option<CpuInfo>,
    pub memory_info: Option<MemoryInfo>,
    pub power_info: Option<PowerInfo>,
    pub audio_devices: Vec<AudioDeviceInfo>,
    /// SIMD benchmark results (if run)
    pub simd_benchmark: Option<crate::player::simd::SimdBenchmarkResults>,
}

impl Default for DiagnosticReport {
    fn default() -> Self {
        Self {
            timestamp: chrono::Utc::now(),
            overall_rating: AudioReadiness::Fair,
            checks: vec![DiagnosticCheck {
                name: "Diagnostics".to_string(),
                category: "System".to_string(),
                status: CheckStatus::Warning,
                value: "Failed to generate report".to_string(),
                recommendation: Some("Try running diagnostics again".to_string()),
            }],
            timer_info: None,
            cpu_info: None,
            memory_info: None,
            power_info: None,
            audio_devices: vec![],
            simd_benchmark: None,
        }
    }
}

impl DiagnosticReport {
    /// Run all diagnostics and generate a report
    pub fn generate() -> Self {
        Self::generate_with_options(false)
    }

    /// Generate a report, optionally skipping SIMD and timed CPU usage measurements.
    pub fn generate_with_options(quick: bool) -> Self {
        let mut checks = Vec::new();

        // Build mode check - warn if running debug build
        #[cfg(debug_assertions)]
        checks.push(DiagnosticCheck {
            name: "Build Mode".to_string(),
            category: "System".to_string(),
            status: CheckStatus::Warning,
            value: "Debug build (not optimized)".to_string(),
            recommendation: Some(
                "Run with 'cargo run --release' for accurate benchmarks and best performance"
                    .to_string(),
            ),
        });

        #[cfg(not(debug_assertions))]
        checks.push(DiagnosticCheck {
            name: "Build Mode".to_string(),
            category: "System".to_string(),
            status: CheckStatus::Pass,
            value: "Release build (optimized)".to_string(),
            recommendation: None,
        });

        // SIMD capabilities (for audio processing acceleration)
        let simd_level = crate::player::simd::current_simd_level();
        checks.push(DiagnosticCheck {
            name: "SIMD Acceleration".to_string(),
            category: "CPU".to_string(),
            status: match simd_level {
                crate::player::simd::SimdLevel::Avx2 | crate::player::simd::SimdLevel::Avx512 => {
                    CheckStatus::Pass
                }
                crate::player::simd::SimdLevel::Sse41 => CheckStatus::Pass,
                crate::player::simd::SimdLevel::Scalar => CheckStatus::Warning,
            },
            value: simd_level.name().to_string(),
            recommendation: if matches!(simd_level, crate::player::simd::SimdLevel::Scalar) {
                Some("Audio processing will use scalar code (slower)".to_string())
            } else {
                None
            },
        });

        // Run SIMD benchmark
        let simd_benchmark = (!quick).then(crate::player::simd::run_benchmark);
        if let Some(ref bench) = simd_benchmark {
            checks.push(DiagnosticCheck {
                name: "SIMD Volume Scaling".to_string(),
                category: "CPU".to_string(),
                status: if bench.volume_speedup > 2.0 {
                    CheckStatus::Pass
                } else if bench.volume_speedup > 1.2 {
                    CheckStatus::Info
                } else {
                    CheckStatus::Warning
                },
                value: format!(
                    "{:.1}x faster ({} ns → {} ns per 1024 samples)",
                    bench.volume_speedup, bench.volume_scalar_ns, bench.volume_simd_ns
                ),
                recommendation: None,
            });

            checks.push(DiagnosticCheck {
                name: "SIMD f32→i16 Conversion".to_string(),
                category: "CPU".to_string(),
                status: if bench.convert_speedup > 2.0 {
                    CheckStatus::Pass
                } else if bench.convert_speedup > 1.2 {
                    CheckStatus::Info
                } else {
                    CheckStatus::Warning
                },
                value: format!(
                    "{:.1}x faster ({} ns → {} ns per 1024 samples)",
                    bench.convert_speedup, bench.convert_scalar_ns, bench.convert_simd_ns
                ),
                recommendation: None,
            });
        }

        // Timer resolution
        let timer_info = TimerInfo::query();
        if let Some(ref info) = timer_info {
            checks.push(info.to_check());
        }

        // CPU info
        let cpu_info = CpuInfo::query_with_options(quick);
        if let Some(ref info) = cpu_info {
            checks.extend(info.to_checks());
        }

        // Memory info
        let memory_info = MemoryInfo::query();
        if let Some(ref info) = memory_info {
            checks.extend(info.to_checks());
        }

        // Power plan
        let power_info = PowerInfo::query();
        if let Some(ref info) = power_info {
            checks.push(info.to_check());
        }

        // Audio devices
        let audio_devices = AudioDeviceInfo::enumerate();
        if !audio_devices.is_empty() {
            checks.push(DiagnosticCheck {
                name: "Audio Devices".to_string(),
                category: "Audio".to_string(),
                status: CheckStatus::Info,
                value: format!("{} device(s) found", audio_devices.len()),
                recommendation: None,
            });
        }

        // Calculate overall rating
        let overall_rating = Self::calculate_rating(&checks);

        DiagnosticReport {
            timestamp: chrono::Utc::now(),
            overall_rating,
            checks,
            timer_info,
            cpu_info,
            memory_info,
            power_info,
            audio_devices,
            simd_benchmark,
        }
    }

    fn calculate_rating(checks: &[DiagnosticCheck]) -> AudioReadiness {
        let fail_count = checks
            .iter()
            .filter(|c| c.status == CheckStatus::Fail)
            .count();
        let warning_count = checks
            .iter()
            .filter(|c| c.status == CheckStatus::Warning)
            .count();

        if fail_count >= 2 {
            AudioReadiness::Poor
        } else if fail_count == 1 || warning_count >= 3 {
            AudioReadiness::Fair
        } else if warning_count >= 1 {
            AudioReadiness::Good
        } else {
            AudioReadiness::Excellent
        }
    }

    /// Get only checks with issues (warnings or failures)
    pub fn issues(&self) -> Vec<&DiagnosticCheck> {
        self.checks
            .iter()
            .filter(|c| matches!(c.status, CheckStatus::Warning | CheckStatus::Fail))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_diagnostics_skips_measurements_but_keeps_capability_checks() {
        let report = DiagnosticReport::generate_with_options(true);
        assert!(report.simd_benchmark.is_none());
        if let Some(cpu) = &report.cpu_info {
            assert!(cpu.usage_percent.is_none());
        }
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.name == "SIMD Acceleration")
        );
        assert!(
            !report
                .checks
                .iter()
                .any(|check| check.name == "SIMD Volume Scaling")
        );
    }
}
