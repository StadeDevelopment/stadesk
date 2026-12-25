use std::time::Duration;

#[derive(Debug, Clone, Copy, Default)]
pub struct Usage {
    pub cpu: Duration,
    pub peak_memory_bytes: u64,
}

#[cfg(unix)]
pub fn usage() -> Usage {
    let mut raw = unsafe { std::mem::zeroed::<libc::rusage>() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut raw) } != 0 {
        return Usage::default();
    }
    let part = |time: libc::timeval| {
        Duration::from_secs(time.tv_sec as u64) + Duration::from_micros(time.tv_usec as u64)
    };
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    Usage {
        cpu: part(raw.ru_utime) + part(raw.ru_stime),
        peak_memory_bytes: raw.ru_maxrss as u64 * unit,
    }
}

#[cfg(windows)]
pub fn usage() -> Usage {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let mut memory = PROCESS_MEMORY_COUNTERS::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let read = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
        .and_then(|()| GetProcessMemoryInfo(GetCurrentProcess(), &mut memory, size))
    };
    if read.is_err() {
        return Usage::default();
    }
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    Usage {
        cpu: Duration::from_nanos((ticks(kernel) + ticks(user)) * 100),
        peak_memory_bytes: memory.PeakWorkingSetSize as u64,
    }
}

pub fn percentile(values: &[f64], fraction: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let index = ((sorted.len() - 1) as f64 * fraction).round() as usize;
    Some((sorted[index] * 10.0).round() / 10.0)
}
