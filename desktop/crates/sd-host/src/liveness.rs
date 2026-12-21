//! Whether a host record still names a running host (`Host/HostLiveness.cs`).
//!
//! A pid outlives its process: after a reboot the same number belongs to whatever started next,
//! often a service whose start time this user cannot read, so "start time unreadable" alone must
//! never mean alive. Times are .NET UTC ticks (100 ns since 0001-01-01), the unit host records use.

use std::time::{SystemTime, UNIX_EPOCH};

pub const FILETIME_TO_DOTNET_TICKS: u64 = 504_911_232_000_000_000;
pub const UNIX_EPOCH_DOTNET_TICKS: i64 = 621_355_968_000_000_000;
pub const TICKS_PER_SECOND: i64 = 10_000_000;
pub const TICKS_PER_MILLISECOND: i64 = 10_000;

const TOLERANCE: i64 = TICKS_PER_SECOND * 2;
const BOOT_SLACK: i64 = TICKS_PER_SECOND * 5;

pub fn filetime_to_dotnet_ticks(low: u32, high: u32) -> i64 {
    ((((high as u64) << 32) | low as u64) + FILETIME_TO_DOTNET_TICKS) as i64
}

pub fn utc_now_dotnet_ticks() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => UNIX_EPOCH_DOTNET_TICKS + (d.as_nanos() / 100) as i64,
        Err(e) => UNIX_EPOCH_DOTNET_TICKS - (e.duration().as_nanos() / 100) as i64,
    }
}

#[cfg(windows)]
pub fn boot_ticks_utc() -> i64 {
    let uptime_ms = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
    utc_now_dotnet_ticks() - uptime_ms as i64 * TICKS_PER_MILLISECOND
}

#[cfg(not(windows))]
pub fn boot_ticks_utc() -> i64 {
    0
}

#[cfg(windows)]
fn start_ticks_of(process: windows::Win32::Foundation::HANDLE) -> Option<i64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetProcessTimes;
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    Some(filetime_to_dotnet_ticks(created.dwLowDateTime, created.dwHighDateTime))
}

/// The start of the process at `pid`, UTC ticks; `None` when it could not be read.
#[cfg(windows)]
pub fn process_start_ticks(pid: u32) -> Option<i64> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let owned = unsafe { OwnedHandle::from_raw_handle(handle.0) };
    let ticks = start_ticks_of(handle);
    drop(owned);
    ticks
}

#[cfg(not(windows))]
pub fn process_start_ticks(_pid: u32) -> Option<i64> {
    None
}

#[cfg(windows)]
pub fn current_process_start_ticks() -> i64 {
    let me = unsafe { windows::Win32::System::Threading::GetCurrentProcess() };
    start_ticks_of(me).unwrap_or_else(utc_now_dotnet_ticks)
}

#[cfg(not(windows))]
pub fn current_process_start_ticks() -> i64 {
    utc_now_dotnet_ticks()
}

/// `record_start_ticks` is the host's own start as written in its record; `process_start_ticks`
/// and `process_name` describe whatever runs at that pid now; `boot_ticks` is the last boot.
pub fn alive(
    record_start_ticks: i64,
    process_start_ticks: Option<i64>,
    process_name: &str,
    boot_ticks: i64,
) -> bool {
    if record_start_ticks < boot_ticks - BOOT_SLACK {
        return false;
    }
    if let Some(start) = process_start_ticks {
        return (start - record_start_ticks).abs() < TOLERANCE;
    }
    process_name.eq_ignore_ascii_case("SessionDeck")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICKS_PER_HOUR: i64 = TICKS_PER_SECOND * 3600;

    fn boot() -> i64 {
        let at = chrono::NaiveDate::from_ymd_opt(2026, 10, 15)
            .unwrap()
            .and_hms_opt(8, 22, 39)
            .unwrap()
            .and_utc();
        UNIX_EPOCH_DOTNET_TICKS + at.timestamp() * TICKS_PER_SECOND
    }

    fn at(hours_from_boot: i64) -> i64 {
        boot() + TICKS_PER_HOUR * hours_from_boot
    }

    #[test]
    fn a_record_from_before_this_boot_is_dead_whatever_now_holds_its_pid() {
        assert!(!alive(at(-14), None, "svchost", boot()));
        assert!(!alive(at(-14), None, "SessionDeck", boot()));
        assert!(!alive(at(-14), Some(at(1)), "SessionDeck", boot()));
    }

    #[test]
    fn a_record_from_this_boot_is_alive_only_when_the_process_matches() {
        assert!(alive(at(1), Some(at(1)), "SessionDeck", boot()));
        assert!(!alive(at(1), Some(at(2)), "SessionDeck", boot()));
        assert!(alive(at(1), None, "SessionDeck", boot()));
        assert!(alive(at(1), None, "sessiondeck", boot()));
        assert!(!alive(at(1), None, "svchost", boot()));
        assert!(!alive(at(1), None, "", boot()));
    }

    #[test]
    fn the_tolerance_and_boot_slack_are_two_and_five_seconds() {
        let b = boot();
        assert!(alive(b - 5 * TICKS_PER_SECOND, None, "SessionDeck", b));
        assert!(!alive(b - 5 * TICKS_PER_SECOND - 1, None, "SessionDeck", b));
        assert!(alive(at(1), Some(at(1) + 2 * TICKS_PER_SECOND - 1), "x", b));
        assert!(!alive(at(1), Some(at(1) + 2 * TICKS_PER_SECOND), "x", b));
        assert!(!alive(at(1), Some(at(1) - 2 * TICKS_PER_SECOND), "x", b));
    }

    #[test]
    fn a_filetime_becomes_dotnet_ticks() {
        assert_eq!(filetime_to_dotnet_ticks(0, 0), FILETIME_TO_DOTNET_TICKS as i64);
        let unix_epoch_filetime: u64 = 116_444_736_000_000_000;
        assert_eq!(
            filetime_to_dotnet_ticks(unix_epoch_filetime as u32, (unix_epoch_filetime >> 32) as u32),
            UNIX_EPOCH_DOTNET_TICKS
        );
    }

    #[cfg(windows)]
    #[test]
    fn this_process_started_after_boot_and_before_now() {
        let start = current_process_start_ticks();
        let now = utc_now_dotnet_ticks();
        let boot = boot_ticks_utc();
        assert!(start <= now);
        assert!(start >= boot - BOOT_SLACK);
        assert_eq!(process_start_ticks(std::process::id()), Some(start));
        assert!(alive(start, process_start_ticks(std::process::id()), "test", boot));
        assert_eq!(process_start_ticks(0xFFFF_FFF0), None);
    }
}
