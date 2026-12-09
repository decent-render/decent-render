//! Two facts about the Mac that explain why it cannot render (2026-12-09).
//!
//! Mac-min-1 crashed (kernel panic), restarted, and sat at the login screen:
//! the node connected, but Chrome cannot start without a logged-in desktop.
//! Nobody knew it had crashed. These read macOS's own records, cheaply and
//! without root:
//!
//! - [`nobody_logged_in`]: this user has no desktop (GUI) session — asked
//!   of launchd (`launchctl print gui/<uid>`, about 10 ms). Not "who owns the
//!   console": with fast user switching the login window can be in front while
//!   this user's session still runs behind it (Chrome can still start).
//! - [`restarted_after_crash_at`]: macOS writes a kernel panic report into
//!   `/Library/Logs/DiagnosticReports` during the boot that follows the
//!   panic; a report newer than this boot means "this Mac came back from a
//!   crash", and the boot time is when.
//!
//! Both answer "don't know" (false / None) off macOS or when a record cannot
//! be read.

use std::path::Path;
use std::time::SystemTime;

/// True when THIS user has no desktop session on this Mac, so Chrome cannot
/// start (macOS only; false elsewhere and when launchd cannot be asked).
pub fn nobody_logged_in() -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        match std::process::Command::new("/bin/launchctl")
            .args(["print", &format!("gui/{uid}")])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(status) => !status.success(),
            Err(_) => false,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// True when this user can read macOS's crash reports (an admin account can;
/// a standard account cannot, and then crashes go unreported).
pub fn can_read_crash_reports() -> bool {
    std::fs::read_dir(DIAGNOSTIC_REPORTS).is_ok()
}

/// When this Mac booted, from `kern.boottime` (macOS only).
pub fn boot_time() -> Option<SystemTime> {
    #[cfg(target_os = "macos")]
    {
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut size = std::mem::size_of::<libc::timeval>();
        let name = c"kern.boottime";
        // SAFETY: sysctlbyname with a correctly sized out-buffer for a
        // timeval; no input value.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&mut tv as *mut libc::timeval).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || tv.tv_sec <= 0 {
            return None;
        }
        Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(tv.tv_sec as u64))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// `2026-12-09 14:03 UTC` for a time (civil-from-days, no date library).
pub fn utc_minute(at: SystemTime) -> String {
    let secs = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let (hour, minute) = ((secs % 86_400) / 3600, (secs % 3600) / 60);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

/// Where macOS keeps crash reports.
pub const DIAGNOSTIC_REPORTS: &str = "/Library/Logs/DiagnosticReports";

/// The boot time (unix ms) when a kernel panic report in `reports_dir` is
/// newer than `boot` — i.e. this boot followed a crash. None otherwise, and
/// when the folder cannot be read.
pub fn crash_before_boot(reports_dir: &Path, boot: SystemTime) -> Option<u64> {
    let entries = std::fs::read_dir(reports_dir).ok()?;
    let crashed = entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Kernel panics: `Kernel-<date>.panic`, `panic-full-<date>.panic`,
        // `panic-base-<date>.panic`, and macOS 13+ `*.panic`.
        let is_panic = name.ends_with(".panic");
        is_panic
            && entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|written| written >= boot)
    });
    if !crashed {
        return None;
    }
    boot.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
        .filter(|ms| *ms > 0)
}

/// [`crash_before_boot`] for this Mac's real boot time and report folder.
pub fn restarted_after_crash_at() -> Option<u64> {
    crash_before_boot(Path::new(DIAGNOSTIC_REPORTS), boot_time()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn utc_minute_formats_known_instants() {
        let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        assert_eq!(utc_minute(at(0)), "1970-01-01 00:00 UTC");
        // 2026-12-09 12:37:05 UTC (the caller-storage test render).
        assert_eq!(utc_minute(at(1_796_819_825)), "2026-12-09 12:37 UTC");
        // A leap day.
        assert_eq!(utc_minute(at(1_709_208_000)), "2024-02-29 12:00 UTC");
    }

    #[test]
    fn a_panic_report_newer_than_the_boot_means_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        // Boot time: a minute ago. Files written now are newer.
        let boot = SystemTime::now() - Duration::from_secs(60);
        assert_eq!(crash_before_boot(dir.path(), boot), None, "empty folder");
        std::fs::write(dir.path().join("shutdown_stall_x.shutdownStall"), b"").unwrap();
        std::fs::write(dir.path().join("Some.app.ips"), b"").unwrap();
        assert_eq!(crash_before_boot(dir.path(), boot), None, "not a panic");
        std::fs::write(dir.path().join("panic-full-2026-12-09-120500.panic"), b"").unwrap();
        let at = crash_before_boot(dir.path(), boot).expect("a crash");
        let boot_ms = boot
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert_eq!(at, boot_ms);
    }

    #[test]
    fn a_panic_report_older_than_the_boot_is_an_old_crash() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Kernel-2026-01-01.panic"), b"").unwrap();
        // Boot time in the future relative to the file: the panic predates it.
        let boot = SystemTime::now() + Duration::from_secs(60);
        assert_eq!(crash_before_boot(dir.path(), boot), None);
    }

    #[test]
    fn an_unreadable_folder_is_dont_know() {
        assert_eq!(
            crash_before_boot(Path::new("/nonexistent/reports"), SystemTime::now()),
            None
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_user_running_the_tests_has_a_session_answer() {
        // On a developer Mac the test runner's user is logged in; on a CI
        // runner it may not be. Either way the call answers without panicking.
        let _ = nobody_logged_in();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn this_mac_has_a_boot_time_in_the_past() {
        let boot = boot_time().expect("kern.boottime");
        assert!(boot < SystemTime::now());
    }
}
