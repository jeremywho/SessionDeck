//! How busy the deck's machine is, for the phone's list header (`Gateway/MachineLoad.cs`).
//! Percentages are 0 to 100; below zero means unknown. CPU comes from the kernel's idle and busy
//! clocks between two samples, memory from the global status, and GPU from Windows PDH
//! `\GPU Engine(*engtype_3D)\Utilization Percentage` counters.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use sd_protocol::MachineLoad;

use crate::pr_source::json_time;

pub const DEFAULT_EVERY: Duration = Duration::from_secs(5);
const GIB: f64 = 1_073_741_824.0;

/// `Math.Round` (ties to even), so the numbers are the ones the C# deck reported.
fn round_to(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round_ties_even() / scale
}

/// Busy share of the time between two `(idle, kernel, user)` readings; kernel time includes idle time.
pub fn cpu_percent(previous: (u64, u64, u64), current: (u64, u64, u64)) -> i32 {
    let (idle0, kernel0, user0) = previous;
    let (idle1, kernel1, user1) = current;
    let total = kernel1.wrapping_sub(kernel0) as i128 + user1.wrapping_sub(user0) as i128;
    let busy = total - idle1.wrapping_sub(idle0) as i128;
    if total <= 0 {
        return -1;
    }
    ((busy as f64 * 100.0 / total as f64).round_ties_even()).clamp(0.0, 100.0) as i32
}

/// `(used GB, total GB, load %)` from total and available physical bytes and the reported load.
pub fn memory_figures(total_phys: u64, avail_phys: u64, load: u32) -> (f64, f64, i32) {
    if total_phys == 0 {
        return (0.0, 0.0, -1);
    }
    let total = total_phys as f64 / GIB;
    let used = total_phys.saturating_sub(avail_phys) as f64 / GIB;
    (round_to(used, 1), round_to(total, 1), load as i32)
}

#[derive(Default)]
pub struct MachineLoadSampler {
    previous: Option<(u64, u64, u64)>,
}

impl MachineLoadSampler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sample_cpu_and_memory(&mut self, gpu_percent: i32) -> MachineLoad {
        let cpu = self.sample_cpu();
        let (memory_used_gb, memory_total_gb, memory_percent) = sample_memory();
        MachineLoad {
            cpu_percent: cpu,
            memory_percent,
            memory_used_gb,
            memory_total_gb,
            gpu_percent,
            sampled_at_utc: json_time(Utc::now()),
        }
    }

    /// -1 on the first call: a percentage needs two readings.
    fn sample_cpu(&mut self) -> i32 {
        let Some(current) = system_times() else { return -1 };
        let result = self.previous.map_or(-1, |previous| cpu_percent(previous, current));
        self.previous = Some(current);
        result
    }
}

#[cfg(windows)]
fn system_times() -> Option<(u64, u64, u64)> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetSystemTimes;
    let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.ok()?;
    let long = |ft: FILETIME| ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
    Some((long(idle), long(kernel), long(user)))
}

#[cfg(not(windows))]
fn system_times() -> Option<(u64, u64, u64)> {
    None
}

#[cfg(windows)]
fn sample_memory() -> (f64, f64, i32) {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_err() {
        return (0.0, 0.0, -1);
    }
    memory_figures(status.ullTotalPhys, status.ullAvailPhys, status.dwMemoryLoad)
}

#[cfg(not(windows))]
fn sample_memory() -> (f64, f64, i32) {
    (0.0, 0.0, -1)
}

pub fn gpu_percent_from_samples(samples: &[f64]) -> i32 {
    let mut sum = 0.0;
    let mut any = false;
    for &v in samples {
        if v.is_finite() && v >= 0.0 {
            sum += v;
            any = true;
        }
    }
    if !any {
        return -1;
    }
    round_to(sum, 0).clamp(0.0, 100.0) as i32
}

#[cfg(windows)]
pub struct PdhGpuSampler {
    query: windows::Win32::System::Performance::PDH_HQUERY,
    counter: windows::Win32::System::Performance::PDH_HCOUNTER,
    opened: bool,
    primed: bool,
    unavailable: bool,
}

#[cfg(windows)]
unsafe impl Send for PdhGpuSampler {}

#[cfg(windows)]
impl Default for PdhGpuSampler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(windows)]
impl PdhGpuSampler {
    pub fn new() -> Self {
        Self {
            query: windows::Win32::System::Performance::PDH_HQUERY::default(),
            counter: windows::Win32::System::Performance::PDH_HCOUNTER::default(),
            opened: false,
            primed: false,
            unavailable: false,
        }
    }

    pub fn sample(&mut self) -> i32 {
        use windows::Win32::System::Performance::{
            PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_NO_INSTANCE, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W,
            PDH_FMT_DOUBLE, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCollectQueryData,
            PdhGetFormattedCounterArrayW, PdhOpenQueryW,
        };
        use windows::core::w;

        if self.unavailable {
            return -1;
        }
        if !self.opened {
            let status = unsafe { PdhOpenQueryW(None, 0, &mut self.query) };
            if status != 0 {
                self.unavailable = true;
                return -1;
            }
            let status = unsafe {
                PdhAddEnglishCounterW(
                    self.query,
                    w!(r"\GPU Engine(*engtype_3D)\Utilization Percentage"),
                    0,
                    &mut self.counter,
                )
            };
            if status != 0 {
                unsafe {
                    let _ = windows::Win32::System::Performance::PdhCloseQuery(self.query);
                }
                self.query = Default::default();
                self.unavailable = true;
                return -1;
            }
            self.opened = true;
        }

        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return -1;
        }
        if !self.primed {
            self.primed = true;
            return -1;
        }

        let mut buf_size = 0u32;
        let mut item_count = 0u32;
        let status = unsafe {
            PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut buf_size, &mut item_count, None)
        };
        if status == PDH_CSTATUS_NO_INSTANCE {
            return 0;
        }
        if status != PDH_MORE_DATA || buf_size == 0 || item_count == 0 {
            return -1;
        }

        let mut aligned = vec![0u64; (buf_size as usize).div_ceil(std::mem::size_of::<u64>())];
        let ptr = aligned.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
        let status = unsafe {
            PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut buf_size, &mut item_count, Some(ptr))
        };
        if status != 0 {
            return -1;
        }

        let items = unsafe { std::slice::from_raw_parts(ptr, item_count as usize) };
        let mut values = Vec::with_capacity(items.len());
        for item in items {
            if item.FmtValue.CStatus == PDH_CSTATUS_VALID_DATA || item.FmtValue.CStatus == PDH_CSTATUS_NEW_DATA {
                values.push(unsafe { item.FmtValue.Anonymous.doubleValue });
            }
        }
        if values.is_empty() { 0 } else { gpu_percent_from_samples(&values) }
    }
}

#[cfg(windows)]
impl Drop for PdhGpuSampler {
    fn drop(&mut self) {
        if self.opened {
            unsafe {
                let _ = windows::Win32::System::Performance::PdhCloseQuery(self.query);
            }
        }
    }
}

pub fn default_gpu_reader() -> GpuReader {
    #[cfg(windows)]
    {
        let mut sampler = PdhGpuSampler::new();
        Box::new(move || sampler.sample())
    }
    #[cfg(not(windows))]
    {
        Box::new(|| -1)
    }
}

pub type GpuReader = Box<dyn FnMut() -> i32 + Send>;

/// Samples on a thread of its own and keeps the latest. CPU and memory are published at once; the
/// GPU reading, when there is a reader, joins the sample after them.
pub struct MachineLoadMonitor {
    latest: Arc<Mutex<Option<MachineLoad>>>,
}

impl MachineLoadMonitor {
    pub fn new(every: Option<Duration>, gpu: Option<GpuReader>) -> Self {
        let latest: Arc<Mutex<Option<MachineLoad>>> = Arc::default();
        let every = every.unwrap_or(DEFAULT_EVERY);
        let mut gpu = gpu.unwrap_or_else(default_gpu_reader);
        let weak = Arc::downgrade(&latest);
        let spawned = std::thread::Builder::new().name("machine-load".into()).spawn(move || {
            let mut sampler = MachineLoadSampler::new();
            let mut gpu_percent = -1;
            loop {
                let Some(slot) = weak.upgrade() else { return };
                let sample = sampler.sample_cpu_and_memory(gpu_percent);
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(sample);
                gpu_percent = gpu();
                if let Some(s) = slot.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    s.gpu_percent = gpu_percent;
                }
                drop(slot);
                std::thread::sleep(every);
            }
        });
        if let Err(e) = spawned {
            crate::paths::log_error(&format!("machine-load thread: {e}"));
        }
        Self { latest }
    }

    pub fn latest(&self) -> Option<MachineLoad> {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// What the gateway compares to decide whether a frame is worth pushing: whole percentages only.
    pub fn signature(&self) -> String {
        self.latest().map(|l| signature_of(&l)).unwrap_or_default()
    }
}

pub fn signature_of(l: &MachineLoad) -> String {
    format!("{}/{}/{}", l.cpu_percent, l.memory_percent, l.gpu_percent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_is_the_busy_share_of_kernel_plus_user_time() {
        assert_eq!(25, cpu_percent((0, 0, 0), (75, 80, 20)));
        assert_eq!(0, cpu_percent((100, 100, 0), (200, 200, 0)));
        assert_eq!(100, cpu_percent((0, 0, 0), (0, 50, 50)));
        assert_eq!(-1, cpu_percent((5, 5, 5), (5, 5, 5)));
    }

    #[test]
    fn cpu_rounds_half_to_even_like_the_deck() {
        assert_eq!(12, cpu_percent((0, 0, 0), (175, 200, 0)));
        assert_eq!(38, cpu_percent((0, 0, 0), (125, 200, 0)));
    }

    #[test]
    fn memory_is_reported_in_gigabytes_to_one_place() {
        let total = 128 * 1_073_741_824u64;
        let avail = total - (51.2 * GIB) as u64;
        assert_eq!((51.2, 128.0, 40), memory_figures(total, avail, 40));
        assert_eq!((0.0, 0.0, -1), memory_figures(0, 0, 0));
    }

    #[test]
    fn the_first_cpu_sample_is_unknown_and_the_gpu_is_unknown_without_a_reader() {
        let mut sampler = MachineLoadSampler::new();
        let first = sampler.sample_cpu_and_memory(-1);
        assert_eq!(-1, first.cpu_percent);
        assert_eq!(-1, first.gpu_percent);
        let second = sampler.sample_cpu_and_memory(-1);
        if cfg!(windows) {
            assert!((-1..=100).contains(&second.cpu_percent));
            assert!(second.memory_total_gb > 0.0);
            assert!((0..=100).contains(&second.memory_percent));
        }
    }

    #[cfg(windows)]
    #[test]
    fn cpu_and_memory_come_at_once_and_cpu_needs_two_samples() {
        let mut sampler = MachineLoadSampler::new();
        let first = sampler.sample_cpu_and_memory(-1);
        assert!(first.memory_total_gb > 1.0);
        assert!((0..=100).contains(&first.memory_percent));
        assert_eq!(-1, first.cpu_percent);
        assert_eq!(-1, first.gpu_percent);
        std::thread::sleep(Duration::from_millis(300));
        let second = sampler.sample_cpu_and_memory(7);
        assert!((0..=100).contains(&second.cpu_percent));
        assert_eq!(7, second.gpu_percent);
    }

    #[cfg(windows)]
    #[test]
    fn the_monitor_publishes_cpu_and_memory_before_the_gpu_counters_have_opened() {
        let (open, gate) = std::sync::mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let monitor = MachineLoadMonitor::new(
            Some(Duration::from_millis(100)),
            Some(Box::new(move || {
                let _ = gate.lock().unwrap().recv();
                42
            })),
        );
        let wait_for = |done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !done() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait_for(&|| monitor.latest().is_some());
        let latest = monitor.latest().expect("a sample before the gpu reading");
        assert!(latest.memory_total_gb > 1.0);
        assert_eq!(-1, latest.gpu_percent);
        assert!(regex::Regex::new(r"^-?\d+/-?\d+/-1$").unwrap().is_match(&monitor.signature()), "{}", monitor.signature());
        open.send(()).unwrap();
        wait_for(&|| monitor.latest().is_some_and(|l| l.gpu_percent == 42));
        assert_eq!(Some(42), monitor.latest().map(|l| l.gpu_percent));
    }

    #[test]
    fn the_signature_is_whole_percentages() {
        let l = MachineLoad { cpu_percent: 12, memory_percent: 40, memory_used_gb: 51.2, memory_total_gb: 128.0, gpu_percent: 3, sampled_at_utc: String::new() };
        assert_eq!("12/40/3", signature_of(&l));
    }

    #[test]
    fn gpu_percent_sums_clamps_and_ignores_invalid_readings() {
        assert_eq!(-1, gpu_percent_from_samples(&[]));
        assert_eq!(-1, gpu_percent_from_samples(&[f64::NAN, -1.0, f64::INFINITY]));
        assert_eq!(0, gpu_percent_from_samples(&[0.0, 0.0]));
        assert_eq!(30, gpu_percent_from_samples(&[12.4, 17.3]));
        assert_eq!(100, gpu_percent_from_samples(&[65.0, 50.0]));
        assert_eq!(12, gpu_percent_from_samples(&[12.5]));
        assert_eq!(14, gpu_percent_from_samples(&[13.5]));
    }

    #[cfg(windows)]
    #[test]
    fn pdh_gpu_sampler_primes_then_returns_a_bounded_percentage() {
        let mut sampler = PdhGpuSampler::new();
        assert_eq!(-1, sampler.sample());
        std::thread::sleep(Duration::from_millis(150));
        let reading = sampler.sample();
        assert!((-1..=100).contains(&reading), "unexpected GPU reading {reading}");
    }

    #[test]
    fn the_monitor_publishes_a_sample_with_the_injected_gpu_reading() {
        let monitor = MachineLoadMonitor::new(Some(Duration::from_millis(20)), Some(Box::new(|| 7)));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(l) = monitor.latest()
                && l.gpu_percent == 7
            {
                assert!(!l.sampled_at_utc.is_empty());
                assert!(monitor.signature().ends_with("/7"));
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no sample");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
