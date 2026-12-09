use std::sync::Arc;

use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, LocalResult, NaiveDateTime, TimeZone, Timelike,
};
use tokio_util::sync::CancellationToken;
use zing_ipc::{PostQueueAction, QueueConfig, ScheduleConfig, Weekday};

use crate::error::CoreError;

/// Returns the default named IDM queues (`Main Download Queue` and `Synchronization Queue`).
pub fn default_queues() -> Vec<QueueConfig> {
    vec![
        QueueConfig {
            id: "main".to_string(),
            name: "Main Download Queue".to_string(),
            max_concurrent: 4,
            max_retries: 5,
            speed_limit_bps: None,
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::None,
            post_action_grace_secs: 30,
            running: false,
        },
        QueueConfig {
            id: "sync".to_string(),
            name: "Synchronization Queue".to_string(),
            max_concurrent: 2,
            max_retries: 3,
            speed_limit_bps: None,
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::None,
            post_action_grace_secs: 30,
            running: false,
        },
    ]
}

/// Evaluation state of a queue's schedule at a specific timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleDecision {
    Disabled,
    Active,
    Inactive,
}

fn chrono_weekday_to_zing(w: chrono::Weekday) -> Weekday {
    match w {
        chrono::Weekday::Mon => Weekday::Mon,
        chrono::Weekday::Tue => Weekday::Tue,
        chrono::Weekday::Wed => Weekday::Wed,
        chrono::Weekday::Thu => Weekday::Thu,
        chrono::Weekday::Fri => Weekday::Fri,
        chrono::Weekday::Sat => Weekday::Sat,
        chrono::Weekday::Sun => Weekday::Sun,
    }
}

fn minutes_of_day(hh: u8, mm: u8) -> u32 {
    u32::from(hh.min(23)) * 60 + u32::from(mm.min(59))
}

/// Resolves a wall-clock `NaiveDateTime` in `tz`, safely handling DST fall-back ambiguities
/// and spring-forward non-existent gaps without panicking or dropping a scheduled day.
pub fn resolve_wall_clock<Tz: TimeZone>(
    tz: &Tz,
    naive: NaiveDateTime,
    not_before: Option<&DateTime<Tz>>,
) -> Option<DateTime<Tz>> {
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(dt) => Some(dt),
        LocalResult::Ambiguous(earliest, latest) => {
            if let Some(min_dt) = not_before
                && earliest < *min_dt
            {
                return Some(latest);
            }
            Some(earliest)
        }
        LocalResult::None => {
            // Spring-forward DST gap (e.g. 02:30 when clocks jump 02:00 -> 03:00):
            // advance minute-by-minute up to 3 hours to land on the first valid instant after the gap.
            for step_mins in 1..=180i64 {
                let candidate = naive + ChronoDuration::minutes(step_mins);
                match tz.from_local_datetime(&candidate) {
                    LocalResult::Single(dt) => return Some(dt),
                    LocalResult::Ambiguous(earliest, _) => return Some(earliest),
                    LocalResult::None => continue,
                }
            }
            None
        }
    }
}

/// Deterministically evaluates whether `now` falls inside a queue's configured schedule window
/// using `now`'s wall-clock timezone (pass `chrono::Local::now()` in production).
///
/// Supports one-shot `start_at_ms`, recurring weekday masks, and overnight stop windows
/// (e.g., `23:00 -> 06:00`). Uses calendar weekday predecessors (`weekday().pred()`) so DST
/// 23-hour/25-hour transitions never miscompute yesterday's weekday.
pub fn evaluate_schedule_window<Tz: TimeZone>(
    schedule: &ScheduleConfig,
    now: DateTime<Tz>,
) -> ScheduleDecision {
    if !schedule.enabled {
        return ScheduleDecision::Disabled;
    }

    let now_ms = now.timestamp_millis();

    // If a one-shot `start_at_ms` is set and hasn't arrived yet, remain inactive.
    if let Some(start_ms) = schedule.start_at_ms
        && now_ms < start_ms
    {
        return ScheduleDecision::Inactive;
    }

    let now_mins = now.hour() * 60 + now.minute();
    let today = chrono_weekday_to_zing(now.weekday());
    let yesterday = chrono_weekday_to_zing(now.weekday().pred());

    let day_allowed = |d: Weekday| -> bool {
        schedule.recurring_days.is_empty() || schedule.recurring_days.contains(&d)
    };

    match (schedule.daily_start_hhmm, schedule.daily_stop_hhmm) {
        (Some((sh, sm)), Some((eh, em))) => {
            let start_m = minutes_of_day(sh, sm);
            let stop_m = minutes_of_day(eh, em);
            if start_m < stop_m {
                // Same-day window: e.g., 02:00 .. 06:00
                if day_allowed(today) && now_mins >= start_m && now_mins < stop_m {
                    ScheduleDecision::Active
                } else {
                    ScheduleDecision::Inactive
                }
            } else if start_m > stop_m {
                // Overnight wrap-around window: e.g., 23:00 .. 06:00
                let in_evening_leg = day_allowed(today) && now_mins >= start_m;
                let in_morning_leg = day_allowed(yesterday) && now_mins < stop_m;
                if in_evening_leg || in_morning_leg {
                    ScheduleDecision::Active
                } else {
                    ScheduleDecision::Inactive
                }
            } else {
                // Degenerate start == stop -> treat as active on allowed days
                if day_allowed(today) {
                    ScheduleDecision::Active
                } else {
                    ScheduleDecision::Inactive
                }
            }
        }
        (Some((sh, sm)), None) => {
            let start_m = minutes_of_day(sh, sm);
            if day_allowed(today) && now_mins >= start_m {
                ScheduleDecision::Active
            } else {
                ScheduleDecision::Inactive
            }
        }
        (None, Some((eh, em))) => {
            let stop_m = minutes_of_day(eh, em);
            if day_allowed(today) && now_mins < stop_m {
                ScheduleDecision::Active
            } else {
                ScheduleDecision::Inactive
            }
        }
        (None, None) => {
            if (schedule.start_at_ms.is_some() || !schedule.recurring_days.is_empty())
                && day_allowed(today)
            {
                ScheduleDecision::Active
            } else {
                ScheduleDecision::Inactive
            }
        }
    }
}

/// Returns a stable identifier for the specific active window occurrence containing `now`,
/// or `None` if the schedule is not currently active.
///
/// Overnight windows spanning midnight (e.g. Mon 23:00 -> Tue 05:00) return the exact same key
/// throughout both legs so a manual `stop_queue` suppresses restarts for the remainder of that
/// window instance without affecting the next scheduled occurrence.
pub fn active_window_key<Tz: TimeZone>(
    schedule: &ScheduleConfig,
    now: DateTime<Tz>,
) -> Option<String> {
    if evaluate_schedule_window(schedule, now.clone()) != ScheduleDecision::Active {
        return None;
    }

    let today_date = now.date_naive();
    let now_mins = now.hour() * 60 + now.minute();

    let key = match (schedule.daily_start_hhmm, schedule.daily_stop_hhmm) {
        (Some((sh, sm)), Some((eh, em))) => {
            let start_m = minutes_of_day(sh, sm);
            let stop_m = minutes_of_day(eh, em);
            let anchor_date = if start_m > stop_m && now_mins < stop_m {
                today_date.pred_opt().unwrap_or(today_date)
            } else {
                today_date
            };
            format!("win:{anchor_date}:{sh:02}:{sm:02}-{eh:02}:{em:02}")
        }
        (Some((sh, sm)), None) => format!("win:{today_date}:{sh:02}:{sm:02}-none"),
        (None, Some((eh, em))) => format!("win:{today_date}:none-{eh:02}:{em:02}"),
        (None, None) => {
            if let Some(ts) = schedule.start_at_ms {
                format!("oneshot:{ts}:{today_date}")
            } else {
                format!("day:{today_date}")
            }
        }
    };
    Some(key)
}

/// Disarms a one-shot `start_at_ms` trigger once it has fired so later additions do not
/// auto-start indefinitely. If no recurring rules are configured, also sets `enabled = false`.
/// Returns `true` if `schedule` was modified.
pub fn disarm_one_shot(schedule: &mut ScheduleConfig) -> bool {
    if schedule.start_at_ms.is_none() {
        return false;
    }
    schedule.start_at_ms = None;
    let has_recurring = !schedule.recurring_days.is_empty()
        || schedule.daily_start_hhmm.is_some()
        || schedule.daily_stop_hhmm.is_some();
    if !has_recurring {
        schedule.enabled = false;
    }
    true
}

/// Computes the next upcoming activation timestamp for a scheduled queue (within 8 days)
/// in `now`'s timezone, safely handling DST gaps and ambiguities.
pub fn next_window_start<Tz: TimeZone>(
    schedule: &ScheduleConfig,
    now: DateTime<Tz>,
) -> Option<DateTime<Tz>> {
    if !schedule.enabled {
        return None;
    }

    let tz = now.timezone();
    let baseline = if let Some(start_ms) = schedule.start_at_ms {
        let start_utc = DateTime::from_timestamp_millis(start_ms)?;
        let start_dt = start_utc.with_timezone(&tz);
        if start_dt > now {
            start_dt
        } else {
            now
        }
    } else {
        now
    };

    if evaluate_schedule_window(schedule, baseline.clone()) == ScheduleDecision::Active {
        return Some(baseline);
    }

    let (sh, sm) = schedule.daily_start_hhmm.unwrap_or((0, 0));
    let base_date = baseline.date_naive();
    for day_offset in 0..=7 {
        let date = base_date + ChronoDuration::days(day_offset);
        let naive = date.and_hms_opt(u32::from(sh.min(23)), u32::from(sm.min(59)), 0)?;
        let Some(candidate) = resolve_wall_clock(&tz, naive, Some(&baseline)) else {
            continue;
        };
        if candidate >= baseline
            && evaluate_schedule_window(schedule, candidate.clone()) == ScheduleDecision::Active
        {
            return Some(candidate);
        }
    }
    None
}

/// Pluggable executor for post-queue system/power actions (mockable in tests).
pub trait PowerActionExecutor: Send + Sync + std::fmt::Debug {
    fn execute(&self, action: &PostQueueAction) -> Result<(), CoreError>;
}

/// Production Windows executor for post-queue system actions.
#[derive(Debug, Default)]
pub struct WindowsPowerExecutor {
    shutdown: Option<CancellationToken>,
}

impl WindowsPowerExecutor {
    pub fn arc() -> Arc<dyn PowerActionExecutor> {
        Arc::new(Self { shutdown: None })
    }

    /// Creates a Windows executor bound to a host `CancellationToken` so
    /// `PostQueueAction::ExitApp` triggers graceful host shutdown.
    pub fn with_shutdown(shutdown: CancellationToken) -> Arc<dyn PowerActionExecutor> {
        Arc::new(Self {
            shutdown: Some(shutdown),
        })
    }
}

impl PowerActionExecutor for WindowsPowerExecutor {
    fn execute(&self, action: &PostQueueAction) -> Result<(), CoreError> {
        match action {
            PostQueueAction::None => Ok(()),
            PostQueueAction::ExitApp => {
                if let Some(ref shutdown) = self.shutdown {
                    shutdown.cancel();
                }
                Ok(())
            }
            PostQueueAction::Shutdown => {
                spawn_hidden(&windows_system32_exe("shutdown.exe"), &["/s", "/t", "0"])
            }
            PostQueueAction::Hibernate => {
                spawn_hidden(&windows_system32_exe("shutdown.exe"), &["/h"])
            }
            PostQueueAction::Sleep => suspend_windows_sleep(),
            PostQueueAction::DisableNetworkAdapter { adapter_name } => {
                let trimmed = adapter_name.trim();
                if trimmed.is_empty()
                    || trimmed.len() > 128
                    || trimmed.chars().any(|c| {
                        c.is_control() || matches!(c, '"' | '\'' | '=' | ';' | '&' | '|' | '<' | '>')
                    })
                {
                    return Err(CoreError::InvalidUrl(
                        "invalid network adapter name for post-queue action".to_string(),
                    ));
                }
                spawn_hidden(
                    &windows_system32_exe("netsh.exe"),
                    &[
                        "interface",
                        "set",
                        "interface",
                        &format!("name={trimmed}"),
                        "admin=disabled",
                    ],
                )
            }
        }
    }
}

fn windows_system32_exe(exe: &str) -> String {
    let root = std::env::var("SystemRoot")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| {
            !s.is_empty()
                && !s.contains("..")
                && std::path::Path::new(s).is_absolute()
                && std::path::Path::new(s).join("System32").join(exe).is_file()
        })
        .unwrap_or_else(|| r"C:\Windows".to_string());
    format!(r"{root}\System32\{exe}")
}

#[cfg(windows)]
fn enable_shutdown_privilege() -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: Standard Win32 privilege adjustment for `SeShutdownPrivilege` on current process token.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let name: Vec<u16> = "SeShutdownPrivilege\0".encode_utf16().collect();
        let mut luid = LUID {
            LowPart: 0,
            HighPart: 0,
        };
        let lookup_ok = LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid);
        if lookup_ok == 0 {
            let err = std::io::Error::last_os_error();
            CloseHandle(token);
            return Err(err);
        }
        let mut tp: TOKEN_PRIVILEGES = std::mem::zeroed();
        tp.PrivilegeCount = 1;
        tp.Privileges[0].Luid = luid;
        tp.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
        let adj_ok = AdjustTokenPrivileges(
            token,
            0,
            &tp,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        let err = std::io::Error::last_os_error();
        CloseHandle(token);
        if adj_ok == 0 || err.raw_os_error() == Some(1300) {
            return Err(err);
        }
        Ok(())
    }
}

fn suspend_windows_sleep() -> Result<(), CoreError> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Power::SetSuspendState;
        if let Err(err) = enable_shutdown_privilege() {
            tracing::warn!(error = %err, "SeShutdownPrivilege could not be enabled before SetSuspendState");
        }
        // SAFETY: Direct Win32 PowrProf call `SetSuspendState(bHibernate=0, bForce=0, bWakeupEventsDisabled=0)`
        // requesting modern Sleep without shelling out to `rundll32.exe`.
        let ok = unsafe { SetSuspendState(0, 0, 0) };
        if ok == 0 {
            return Err(CoreError::Io(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        Err(CoreError::Internal(
            "system sleep is only supported on Windows".to_string(),
        ))
    }
}

fn spawn_hidden(program: &str, args: &[&str]) -> Result<(), CoreError> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let status = cmd.status()?;
    if !status.success() {
        return Err(CoreError::Internal(format!(
            "system action `{program}` failed with exit code {:?}",
            status.code()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, NaiveDate, Utc};

    /// Minimal DST-simulating timezone for deterministic unit tests:
    /// - Spring forward: 2025-03-09 02:00..03:00 does not exist (-05:00 -> -04:00)
    /// - Fall back: 2025-11-02 01:00..02:00 occurs twice (-04:00 -> -05:00)
    #[derive(Debug, Clone, Copy)]
    struct MockDstTz;

    impl TimeZone for MockDstTz {
        type Offset = FixedOffset;

        fn from_offset(_offset: &Self::Offset) -> Self {
            Self
        }

        fn offset_from_local_date(
            &self,
            local: &NaiveDate,
        ) -> LocalResult<Self::Offset> {
            let std = FixedOffset::west_opt(5 * 3600).expect("est");
            let dst = FixedOffset::west_opt(4 * 3600).expect("edt");
            let spring = NaiveDate::from_ymd_opt(2025, 3, 9).expect("date");
            let fall = NaiveDate::from_ymd_opt(2025, 11, 2).expect("date");
            if *local >= spring && *local < fall {
                LocalResult::Single(dst)
            } else {
                LocalResult::Single(std)
            }
        }

        fn offset_from_local_datetime(
            &self,
            local: &NaiveDateTime,
        ) -> LocalResult<Self::Offset> {
            let std = FixedOffset::west_opt(5 * 3600).expect("est");
            let dst = FixedOffset::west_opt(4 * 3600).expect("edt");
            let gap_start = NaiveDate::from_ymd_opt(2025, 3, 9)
                .expect("d")
                .and_hms_opt(2, 0, 0)
                .expect("t");
            let gap_end = NaiveDate::from_ymd_opt(2025, 3, 9)
                .expect("d")
                .and_hms_opt(3, 0, 0)
                .expect("t");
            let ambig_start = NaiveDate::from_ymd_opt(2025, 11, 2)
                .expect("d")
                .and_hms_opt(1, 0, 0)
                .expect("t");
            let ambig_end = NaiveDate::from_ymd_opt(2025, 11, 2)
                .expect("d")
                .and_hms_opt(2, 0, 0)
                .expect("t");

            if *local >= gap_start && *local < gap_end {
                LocalResult::None
            } else if *local >= ambig_start && *local < ambig_end {
                LocalResult::Ambiguous(dst, std)
            } else if *local >= gap_end && *local < ambig_start {
                LocalResult::Single(dst)
            } else {
                LocalResult::Single(std)
            }
        }

        fn offset_from_utc_date(&self, utc: &NaiveDate) -> Self::Offset {
            self.offset_from_local_date(utc)
                .single()
                .expect("single")
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> Self::Offset {
            let std = FixedOffset::west_opt(5 * 3600).expect("est");
            let dst = FixedOffset::west_opt(4 * 3600).expect("edt");
            let spring_utc = NaiveDate::from_ymd_opt(2025, 3, 9)
                .expect("d")
                .and_hms_opt(7, 0, 0)
                .expect("t");
            let fall_utc = NaiveDate::from_ymd_opt(2025, 11, 2)
                .expect("d")
                .and_hms_opt(6, 0, 0)
                .expect("t");
            if *utc >= spring_utc && *utc < fall_utc {
                dst
            } else {
                std
            }
        }
    }

    #[test]
    fn evaluates_same_day_and_overnight_windows_and_weekdays_in_local_offset() {
        // Use UTC+05:00 to prove wall-clock hours (not UTC) govern daily/weekly evaluation!
        let tz = FixedOffset::east_opt(5 * 3600).expect("offset +05:00");

        // Overnight window: Mon/Wed 23:00 -> 05:00 wall-clock
        let sched = ScheduleConfig {
            enabled: true,
            start_at_ms: None,
            recurring_days: vec![Weekday::Mon, Weekday::Wed],
            daily_start_hhmm: Some((23, 0)),
            daily_stop_hhmm: Some((5, 0)),
        };

        // 2025-10-20 is a Monday in +05:00 (23:15 +05:00 == 18:15 UTC!)
        let mon_2259 = tz.with_ymd_and_hms(2025, 10, 20, 22, 59, 0).single().expect("dt");
        let mon_2315 = tz.with_ymd_and_hms(2025, 10, 20, 23, 15, 0).single().expect("dt");
        let tue_0330 = tz.with_ymd_and_hms(2025, 10, 21, 3, 30, 0).single().expect("dt");
        let tue_0500 = tz.with_ymd_and_hms(2025, 10, 21, 5, 0, 0).single().expect("dt");
        let tue_2330 = tz.with_ymd_and_hms(2025, 10, 21, 23, 30, 0).single().expect("dt");

        assert_eq!(evaluate_schedule_window(&sched, mon_2259), ScheduleDecision::Inactive);
        assert_eq!(evaluate_schedule_window(&sched, mon_2315), ScheduleDecision::Active);
        // Tuesday 03:30 belongs to Monday's overnight window and shares the exact same window key!
        assert_eq!(evaluate_schedule_window(&sched, tue_0330), ScheduleDecision::Active);
        assert_eq!(
            active_window_key(&sched, mon_2315),
            active_window_key(&sched, tue_0330)
        );
        assert_eq!(evaluate_schedule_window(&sched, tue_0500), ScheduleDecision::Inactive);
        assert_eq!(evaluate_schedule_window(&sched, tue_2330), ScheduleDecision::Inactive);

        // Next start from Tue 05:00 +05:00 should be Wed 23:00 +05:00
        let next = next_window_start(&sched, tue_0500).expect("next start");
        assert_eq!(
            next,
            tz.with_ymd_and_hms(2025, 10, 22, 23, 0, 0).single().expect("dt")
        );
    }

    #[test]
    fn respects_recurring_days_when_start_at_ms_is_set_and_disarms_one_shot() {
        // 2025-10-21 is a Tuesday
        let tue = Utc.with_ymd_and_hms(2025, 10, 21, 14, 0, 0).single().expect("dt");
        let mut sched = ScheduleConfig {
            enabled: true,
            start_at_ms: Some((tue - ChronoDuration::hours(1)).timestamp_millis()),
            recurring_days: vec![Weekday::Mon, Weekday::Wed],
            daily_start_hhmm: None,
            daily_stop_hhmm: None,
        };

        // Even though `start_at_ms` has passed, Tuesday is NOT in `recurring_days` -> Inactive!
        assert_eq!(evaluate_schedule_window(&sched, tue), ScheduleDecision::Inactive);

        // Wednesday IS in `recurring_days` -> Active!
        let wed = Utc.with_ymd_and_hms(2025, 10, 22, 10, 0, 0).single().expect("dt");
        assert_eq!(evaluate_schedule_window(&sched, wed), ScheduleDecision::Active);

        // Disarming a recurring+start_at_ms schedule clears start_at_ms while keeping enabled=true
        assert!(disarm_one_shot(&mut sched));
        assert!(sched.start_at_ms.is_none());
        assert!(sched.enabled);

        // Disarming a pure one-shot schedule clears start_at_ms AND sets enabled=false
        let mut one_shot = ScheduleConfig {
            enabled: true,
            start_at_ms: Some(tue.timestamp_millis()),
            recurring_days: Vec::new(),
            daily_start_hhmm: None,
            daily_stop_hhmm: None,
        };
        assert_eq!(
            evaluate_schedule_window(&one_shot, tue - ChronoDuration::minutes(1)),
            ScheduleDecision::Inactive
        );
        assert_eq!(evaluate_schedule_window(&one_shot, tue), ScheduleDecision::Active);
        assert!(disarm_one_shot(&mut one_shot));
        assert!(one_shot.start_at_ms.is_none());
        assert!(!one_shot.enabled);
        assert_eq!(evaluate_schedule_window(&one_shot, tue), ScheduleDecision::Disabled);
    }

    #[test]
    fn handles_dst_spring_forward_gap_and_fall_back_ambiguity_safely() {
        // Spring forward gap: 2025-03-09 02:30 does not exist -> resolves cleanly to 03:00 EDT
        let sched_gap = ScheduleConfig {
            enabled: true,
            start_at_ms: None,
            recurring_days: vec![Weekday::Sun],
            daily_start_hhmm: Some((2, 30)),
            daily_stop_hhmm: Some((5, 0)),
        };
        let before_gap = MockDstTz
            .with_ymd_and_hms(2025, 3, 9, 1, 30, 0)
            .single()
            .expect("before gap");
        let next_gap = next_window_start(&sched_gap, before_gap).expect("resolves across DST gap");
        assert_eq!(next_gap.hour(), 3);
        assert_eq!(next_gap.minute(), 0);

        // Fall back ambiguity: 2025-11-02 01:30 occurs twice -> picks earliest if >= baseline
        let sched_ambig = ScheduleConfig {
            enabled: true,
            start_at_ms: None,
            recurring_days: vec![Weekday::Sun],
            daily_start_hhmm: Some((1, 30)),
            daily_stop_hhmm: Some((4, 0)),
        };
        let before_ambig = MockDstTz
            .with_ymd_and_hms(2025, 11, 2, 0, 30, 0)
            .single()
            .expect("before ambig");
        let next_ambig =
            next_window_start(&sched_ambig, before_ambig).expect("resolves DST ambiguity");
        assert_eq!(next_ambig.hour(), 1);
        assert_eq!(next_ambig.minute(), 30);
    }

    #[test]
    fn windows_power_executor_exit_app_cancels_shutdown_token() {
        let shutdown = CancellationToken::new();
        let exec = WindowsPowerExecutor::with_shutdown(shutdown.clone());
        assert!(!shutdown.is_cancelled());
        exec.execute(&PostQueueAction::ExitApp)
            .expect("ExitApp execution should succeed");
        assert!(shutdown.is_cancelled());
    }

    #[cfg(windows)]
    #[test]
    fn enable_shutdown_privilege_does_not_panic() {
        let _ = enable_shutdown_privilege();
    }
}
