//! Vendor-neutral GPU (AMD DRM sysfs + NVIDIA nvidia-smi), CPU thermal, fan,
//! and RAM telemetry poller.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuVendor {
    Amd,
    Nvidia,
    Unknown,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelemetrySample {
    pub vram_used_mib: Option<f64>,
    pub vram_total_mib: Option<f64>,
    pub gtt_used_mib: Option<f64>,
    pub gpu_busy_pct: Option<f64>,
    pub gpu_temp_c: Option<f64>,
    pub gpu_junction_temp_c: Option<f64>,
    pub gpu_power_w: Option<f64>,
    pub gpu_clock_mhz: Option<f64>,
    pub cpu_tctl_c: Option<f64>,
    pub fan_rpm: Option<u32>,
    pub sys_ram_used_mib: Option<f64>,
    pub proc_rss_mib: Option<f64>,
    pub proc_hwm_mib: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelemetrySummary {
    pub vendor: Option<GpuVendor>,
    pub samples: usize,
    pub baseline_vram_used_mib: Option<f64>,
    pub peak_vram_used_mib: Option<f64>,
    pub vram_total_mib: Option<f64>,
    pub baseline_gtt_used_mib: Option<f64>,
    pub peak_gtt_used_mib: Option<f64>,
    pub gtt_delta_mib: Option<f64>,
    pub peak_gpu_temp_c: Option<f64>,
    pub peak_gpu_junction_temp_c: Option<f64>,
    pub avg_gpu_power_w: Option<f64>,
    pub peak_gpu_power_w: Option<f64>,
    pub peak_gpu_clock_mhz: Option<f64>,
    pub peak_cpu_tctl_c: Option<f64>,
    pub peak_fan_rpm: Option<u32>,
    pub peak_sys_ram_used_mib: Option<f64>,
    pub peak_proc_rss_mib: Option<f64>,
    pub peak_proc_hwm_mib: Option<f64>,
}

/// Detect the active discrete GPU vendor on this host.
pub fn detect_gpu_vendor(pci_filter: Option<&str>) -> GpuVendor {
    if find_amd_drm_device(Path::new("/sys/class/drm"), pci_filter).is_some() {
        return GpuVendor::Amd;
    }
    if Command::new("nvidia-smi")
        .arg("-L")
        .output()
        .map(|o| o.status.success() && !o.stdout.is_empty())
        .unwrap_or(false)
    {
        return GpuVendor::Nvidia;
    }
    GpuVendor::Unknown
}

/// Locate an AMD DRM card device directory (optionally matching PCI slot).
pub fn find_amd_drm_device(drm_root: &Path, pci_filter: Option<&str>) -> Option<PathBuf> {
    let entries = fs::read_dir(drm_root).ok()?;
    let mut cards: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            name.starts_with("card") && !name.contains('-')
        })
        .collect();
    cards.sort();

    let target_pci = pci_filter.map(|s| s.trim().to_ascii_lowercase());
    let mut best: Option<(u64, PathBuf)> = None;

    for card in cards {
        let dev = card.join("device");
        let uevent = fs::read_to_string(dev.join("uevent")).unwrap_or_default();
        let is_amd = uevent.lines().any(|l| l == "DRIVER=amdgpu");
        if !is_amd {
            continue;
        }
        if let Some(ref want) = target_pci {
            let matches = uevent.lines().any(|l| {
                l.strip_prefix("PCI_SLOT_NAME=")
                    .map(|v| v.trim().eq_ignore_ascii_case(want))
                    .unwrap_or(false)
            });
            if matches {
                return Some(dev);
            }
            continue;
        }
        let vram_total = read_u64(&dev.join("mem_info_vram_total")).unwrap_or(0);
        if best.as_ref().map(|(v, _)| vram_total > *v).unwrap_or(true) {
            best = Some((vram_total, dev));
        }
    }
    best.map(|(_, p)| p)
}

/// Read AMD GPU metrics from a DRM `device` sysfs directory.
pub fn parse_amd_sysfs(dev_dir: &Path) -> TelemetrySample {
    const MIB: f64 = 1024.0 * 1024.0;
    let mut sample = TelemetrySample {
        vram_used_mib: read_u64(&dev_dir.join("mem_info_vram_used")).map(|b| b as f64 / MIB),
        vram_total_mib: read_u64(&dev_dir.join("mem_info_vram_total")).map(|b| b as f64 / MIB),
        gtt_used_mib: read_u64(&dev_dir.join("mem_info_gtt_used")).map(|b| b as f64 / MIB),
        gpu_busy_pct: read_u64(&dev_dir.join("gpu_busy_percent")).map(|v| v as f64),
        ..Default::default()
    };

    if let Ok(entries) = fs::read_dir(dev_dir.join("hwmon")) {
        for entry in entries.flatten() {
            let h = entry.path();
            if sample.gpu_temp_c.is_none() {
                sample.gpu_temp_c = read_u64(&h.join("temp1_input")).map(|v| v as f64 / 1000.0);
            }
            if sample.gpu_junction_temp_c.is_none() {
                sample.gpu_junction_temp_c =
                    read_u64(&h.join("temp2_input")).map(|v| v as f64 / 1000.0);
            }
            if sample.gpu_power_w.is_none() {
                sample.gpu_power_w = read_u64(&h.join("power1_average"))
                    .or_else(|| read_u64(&h.join("power1_input")))
                    .map(|uw| uw as f64 / 1_000_000.0);
            }
            if sample.gpu_clock_mhz.is_none() {
                sample.gpu_clock_mhz =
                    read_u64(&h.join("freq1_input")).map(|hz| hz as f64 / 1_000_000.0);
            }
        }
    }
    sample
}

/// Parse one line of `nvidia-smi --query-gpu=memory.used,memory.total,temperature.gpu,power.draw,clocks.current.graphics,utilization.gpu --format=csv,noheader,nounits`.
pub fn parse_nvidia_smi_csv(line: &str) -> Result<TelemetrySample> {
    let cols: Vec<&str> = line.trim().split(',').map(str::trim).collect();
    anyhow::ensure!(cols.len() >= 6, "unexpected nvidia-smi CSV: {line:?}");
    let parse_opt = |s: &str| -> Option<f64> {
        if s.is_empty() || s.eq_ignore_ascii_case("[N/A]") || s == "N/A" {
            None
        } else {
            s.parse::<f64>().ok()
        }
    };
    Ok(TelemetrySample {
        vram_used_mib: parse_opt(cols[0]),
        vram_total_mib: parse_opt(cols[1]),
        gpu_temp_c: parse_opt(cols[2]),
        gpu_power_w: parse_opt(cols[3]),
        gpu_clock_mhz: parse_opt(cols[4]),
        gpu_busy_pct: parse_opt(cols[5]),
        ..Default::default()
    })
}

/// Parse `/proc/meminfo` text and return used system RAM in MiB (`MemTotal - MemAvailable`).
pub fn parse_meminfo(content: &str) -> Option<f64> {
    let mut total_kib = None;
    let mut avail_kib = None;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kib = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kib = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok());
        }
    }
    match (total_kib, avail_kib) {
        (Some(t), Some(a)) => Some(t.saturating_sub(a) as f64 / 1024.0),
        _ => None,
    }
}

/// Parse `/proc/<pid>/status` and return `(VmRSS MiB, VmHWM MiB)`.
pub fn parse_proc_status(content: &str) -> (Option<f64>, Option<f64>) {
    let mut rss = None;
    let mut hwm = None;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .map(|kib| kib as f64 / 1024.0);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .map(|kib| kib as f64 / 1024.0);
        }
    }
    (rss, hwm)
}

/// Read CPU `Tctl` temperature (C) and maximum fan RPM from `/sys/class/hwmon`.
pub fn read_hwmon_cpu_and_fans(hwmon_root: &Path) -> (Option<f64>, Option<u32>) {
    let mut cpu_tctl: Option<f64> = None;
    let mut max_fan: Option<u32> = None;
    let Ok(entries) = fs::read_dir(hwmon_root) else {
        return (None, None);
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let name = fs::read_to_string(dir.join("name"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if name == "k10temp" || name == "coretemp" || name == "zenpower" {
            if let Some(mc) = read_u64(&dir.join("temp1_input")) {
                let c = mc as f64 / 1000.0;
                cpu_tctl = Some(cpu_tctl.map_or(c, |prev| prev.max(c)));
            }
        }
        if let Ok(files) = fs::read_dir(&dir) {
            for f in files.flatten() {
                let fname = f.file_name();
                let s = fname.to_string_lossy();
                if s.starts_with("fan") && s.ends_with("_input") {
                    if let Some(rpm) = read_u64(&f.path()) {
                        let rpm = rpm as u32;
                        if rpm > 0 {
                            max_fan = Some(max_fan.map_or(rpm, |prev| prev.max(rpm)));
                        }
                    }
                }
            }
        }
    }
    (cpu_tctl, max_fan)
}

pub fn sample_once(vendor: GpuVendor, amd_dev: Option<&Path>, pid: Option<u32>) -> TelemetrySample {
    let mut sample = match vendor {
        GpuVendor::Amd => amd_dev.map(parse_amd_sysfs).unwrap_or_default(),
        GpuVendor::Nvidia => Command::new("nvidia-smi")
            .args([
                "--query-gpu=memory.used,memory.total,temperature.gpu,power.draw,clocks.current.graphics,utilization.gpu",
                "--format=csv,noheader,nounits",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                let text = String::from_utf8_lossy(&o.stdout);
                text.lines().next().and_then(|l| parse_nvidia_smi_csv(l).ok())
            })
            .unwrap_or_default(),
        GpuVendor::Unknown => TelemetrySample::default(),
    };

    let (tctl, fan) = read_hwmon_cpu_and_fans(Path::new("/sys/class/hwmon"));
    sample.cpu_tctl_c = tctl;
    sample.fan_rpm = fan;
    if let Ok(mem) = fs::read_to_string("/proc/meminfo") {
        sample.sys_ram_used_mib = parse_meminfo(&mem);
    }
    if let Some(p) = pid {
        if let Ok(st) = fs::read_to_string(format!("/proc/{p}/status")) {
            let (rss, hwm) = parse_proc_status(&st);
            sample.proc_rss_mib = rss;
            sample.proc_hwm_mib = hwm;
        }
    }
    sample
}

pub struct TelemetryPoller {
    vendor: GpuVendor,
    baseline: TelemetrySample,
    samples: Arc<Mutex<Vec<TelemetrySample>>>,
    stop_tx: watch::Sender<bool>,
    handle: JoinHandle<()>,
}

impl TelemetryPoller {
    pub fn start(pci_filter: Option<String>, pid: Option<u32>, interval: Duration) -> Self {
        let vendor = detect_gpu_vendor(pci_filter.as_deref());
        let amd_dev = if vendor == GpuVendor::Amd {
            find_amd_drm_device(Path::new("/sys/class/drm"), pci_filter.as_deref())
        } else {
            None
        };
        let baseline = sample_once(vendor, amd_dev.as_deref(), pid);
        let samples = Arc::new(Mutex::new(vec![baseline.clone()]));
        let samples_bg = Arc::clone(&samples);
        let (stop_tx, mut stop_rx) = watch::channel(false);

        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await; // skip immediate tick (baseline already captured)
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        let s = sample_once(vendor, amd_dev.as_deref(), pid);
                        if let Ok(mut guard) = samples_bg.lock() {
                            guard.push(s);
                        }
                    }
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        });

        Self {
            vendor,
            baseline,
            samples,
            stop_tx,
            handle,
        }
    }

    pub async fn stop(self) -> Result<TelemetrySummary> {
        let _ = self.stop_tx.send(true);
        self.handle.await.context("join telemetry poller")?;
        let guard = self.samples.lock().expect("telemetry mutex");
        Ok(summarize(self.vendor, &self.baseline, &guard))
    }
}

pub fn summarize(
    vendor: GpuVendor,
    baseline: &TelemetrySample,
    samples: &[TelemetrySample],
) -> TelemetrySummary {
    let max_f64 = |f: fn(&TelemetrySample) -> Option<f64>| -> Option<f64> {
        samples.iter().filter_map(f).reduce(f64::max)
    };
    let power_vals: Vec<f64> = samples.iter().filter_map(|s| s.gpu_power_w).collect();
    let avg_gpu_power_w = if power_vals.is_empty() {
        None
    } else {
        Some(power_vals.iter().sum::<f64>() / power_vals.len() as f64)
    };
    let peak_gtt = max_f64(|s| s.gtt_used_mib);
    let gtt_delta_mib = match (peak_gtt, baseline.gtt_used_mib) {
        (Some(p), Some(b)) => Some((p - b).max(0.0)),
        _ => None,
    };

    TelemetrySummary {
        vendor: Some(vendor),
        samples: samples.len(),
        baseline_vram_used_mib: baseline.vram_used_mib,
        peak_vram_used_mib: max_f64(|s| s.vram_used_mib),
        vram_total_mib: baseline
            .vram_total_mib
            .or_else(|| max_f64(|s| s.vram_total_mib)),
        baseline_gtt_used_mib: baseline.gtt_used_mib,
        peak_gtt_used_mib: peak_gtt,
        gtt_delta_mib,
        peak_gpu_temp_c: max_f64(|s| s.gpu_temp_c),
        peak_gpu_junction_temp_c: max_f64(|s| s.gpu_junction_temp_c),
        avg_gpu_power_w,
        peak_gpu_power_w: max_f64(|s| s.gpu_power_w),
        peak_gpu_clock_mhz: max_f64(|s| s.gpu_clock_mhz),
        peak_cpu_tctl_c: max_f64(|s| s.cpu_tctl_c),
        peak_fan_rpm: samples.iter().filter_map(|s| s.fan_rpm).max(),
        peak_sys_ram_used_mib: max_f64(|s| s.sys_ram_used_mib),
        peak_proc_rss_mib: max_f64(|s| s.proc_rss_mib),
        peak_proc_hwm_mib: max_f64(|s| s.proc_hwm_mib),
    }
}

fn read_u64(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn parses_nvidia_smi_csv() {
        let s = parse_nvidia_smi_csv("14440, 16376, 61, 41.52, 1500, 94").unwrap();
        assert_eq!(s.vram_used_mib, Some(14440.0));
        assert_eq!(s.vram_total_mib, Some(16376.0));
        assert_eq!(s.gpu_temp_c, Some(61.0));
        assert_eq!(s.gpu_power_w, Some(41.52));
        assert_eq!(s.gpu_clock_mhz, Some(1500.0));
        assert_eq!(s.gpu_busy_pct, Some(94.0));
    }

    #[test]
    fn parses_amd_sysfs_fixture_tree() {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("infernix-bench-amd-{uniq}"));
        let dev = root.join("card1/device");
        let hwmon = dev.join("hwmon/hwmon3");
        fs::create_dir_all(&hwmon).unwrap();
        fs::write(
            dev.join("uevent"),
            "DRIVER=amdgpu\nPCI_SLOT_NAME=0000:03:00.0\n",
        )
        .unwrap();
        fs::write(
            dev.join("mem_info_vram_total"),
            format!("{}", 24576u64 * 1024 * 1024),
        )
        .unwrap();
        fs::write(
            dev.join("mem_info_vram_used"),
            format!("{}", 21000u64 * 1024 * 1024),
        )
        .unwrap();
        fs::write(
            dev.join("mem_info_gtt_used"),
            format!("{}", 256u64 * 1024 * 1024),
        )
        .unwrap();
        fs::write(dev.join("gpu_busy_percent"), "88\n").unwrap();
        fs::write(hwmon.join("temp1_input"), "64000\n").unwrap();
        fs::write(hwmon.join("temp2_input"), "78000\n").unwrap();
        fs::write(hwmon.join("power1_average"), "215500000\n").unwrap();

        let found = find_amd_drm_device(&root, Some("0000:03:00.0")).unwrap();
        let sample = parse_amd_sysfs(&found);
        assert_eq!(sample.vram_total_mib, Some(24576.0));
        assert_eq!(sample.vram_used_mib, Some(21000.0));
        assert_eq!(sample.gtt_used_mib, Some(256.0));
        assert_eq!(sample.gpu_temp_c, Some(64.0));
        assert_eq!(sample.gpu_junction_temp_c, Some(78.0));
        assert_eq!(sample.gpu_power_w, Some(215.5));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_meminfo_and_proc_status() {
        let mem = "MemTotal:       62914560 kB\nMemFree:        10000000 kB\nMemAvailable:   31457280 kB\n";
        assert_eq!(parse_meminfo(mem), Some(30720.0));
        let st = "Name:\tllama-server\nVmHWM:\t23068672 kB\nVmRSS:\t22020096 kB\n";
        assert_eq!(parse_proc_status(st), (Some(21504.0), Some(22528.0)));
    }
}
