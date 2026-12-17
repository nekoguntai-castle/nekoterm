//! The local time of day, for the one place that shows it (the reconnect marker). The OS knows the
//! time zone; no date library is needed for two numbers.

/// Hour and minute of the local time now.
pub fn local_hour_minute() -> (u32, u32) {
    #[cfg(unix)]
    {
        // SAFETY: `localtime_r` writes into the `tm` we own and reads the `time_t` we pass.
        unsafe {
            let now: libc::time_t = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            if !libc::localtime_r(&now, &mut tm).is_null() {
                return (
                    tm.tm_hour.clamp(0, 23) as u32,
                    tm.tm_min.clamp(0, 59) as u32,
                );
            }
        }
        utc_hour_minute()
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        // SAFETY: the call fills the SYSTEMTIME we own.
        let st = unsafe {
            let mut st = std::mem::zeroed();
            GetLocalTime(&mut st);
            st
        };
        (u32::from(st.wHour).min(23), u32::from(st.wMinute).min(59))
    }
    #[cfg(not(any(unix, windows)))]
    {
        utc_hour_minute()
    }
}

/// Year, month and day of the local date now (the OS knows the time zone).
pub fn local_date() -> (i32, u32, u32) {
    #[cfg(unix)]
    {
        // SAFETY: `localtime_r` writes into the `tm` we own and reads the `time_t` we pass.
        unsafe {
            let now: libc::time_t = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            if !libc::localtime_r(&now, &mut tm).is_null() {
                return (
                    tm.tm_year + 1900,
                    (tm.tm_mon + 1).clamp(1, 12) as u32,
                    tm.tm_mday.clamp(1, 31) as u32,
                );
            }
        }
        utc_date()
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        // SAFETY: the call fills the SYSTEMTIME we own.
        let st = unsafe {
            let mut st = std::mem::zeroed();
            GetLocalTime(&mut st);
            st
        };
        (
            i32::from(st.wYear),
            u32::from(st.wMonth).clamp(1, 12),
            u32::from(st.wDay).clamp(1, 31),
        )
    }
    #[cfg(not(any(unix, windows)))]
    {
        utc_date()
    }
}

#[cfg_attr(windows, allow(dead_code))]
fn utc_date() -> (i32, u32, u32) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    crate::import_export::civil_from_unix(secs)
}

#[cfg_attr(windows, allow(dead_code))]
fn utc_hour_minute() -> (u32, u32) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    (((secs / 3600) % 24) as u32, ((secs / 60) % 60) as u32)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_local_time_is_a_valid_time_of_day() {
        let (h, m) = super::local_hour_minute();
        assert!(h < 24 && m < 60);
    }

    #[test]
    fn the_local_date_is_a_valid_date() {
        let (y, m, d) = super::local_date();
        assert!(y >= 2024 && (1..=12).contains(&m) && (1..=31).contains(&d));
    }
}
