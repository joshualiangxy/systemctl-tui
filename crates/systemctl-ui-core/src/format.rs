//! Pure formatting helpers shared by the TUI and GUI frontends.

/// Parse a journalctl timestamp and return a formatted date string.
///
/// systemd v255 changed the timestamp format from `-0700` to `-07:00` (RFC 3339).
/// See: https://github.com/systemd/systemd/pull/29134
/// Parses a systemd "show" timestamp like "Wed 2026-07-08 10:00:00 PDT" into a compact
/// absolute form and, for local units, a relative one ("2d 4h ago" or "in 2d 4h").
/// Remote timestamps retain their source timezone and omit the relative time because
/// comparing naive wall-clock values from different timezones would be misleading.
pub fn format_systemd_timestamp(timestamp: &str, is_remote: bool) -> Option<(String, Option<String>)> {
  let mut parts = timestamp.split_whitespace();
  let _weekday = parts.next()?;
  let date = parts.next()?;
  let time = parts.next()?;
  let timezone = parts.next();
  let naive = chrono::NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%Y-%m-%d %H:%M:%S").ok()?;
  let mut absolute = naive.format("%Y-%m-%d %H:%M").to_string();
  if is_remote {
    if let Some(timezone) = timezone {
      absolute.push(' ');
      absolute.push_str(timezone);
    }
    return Some((absolute, None));
  }
  let seconds = chrono::Local::now().naive_local().signed_duration_since(naive).num_seconds();
  let relative = if seconds >= 0 {
    format!("{} ago", format_duration(seconds as u64))
  } else {
    format!("in {}", format_duration(seconds.unsigned_abs()))
  };
  Some((absolute, Some(relative)))
}

pub fn format_duration(seconds: u64) -> String {
  match seconds {
    s if s < 60 => format!("{s}s"),
    s if s < 3600 => format!("{}m {}s", s / 60, s % 60),
    s if s < 86400 => format!("{}h {}m", s / 3600, (s % 3600) / 60),
    s => format!("{}d {}h", s / 86400, (s % 86400) / 3600),
  }
}

pub fn format_bytes(bytes: u64) -> String {
  const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
  let mut value = bytes as f64;
  let mut unit = 0;
  while value >= 1024.0 && unit < UNITS.len() - 1 {
    value /= 1024.0;
    unit += 1;
  }
  if unit == 0 {
    format!("{bytes}B")
  } else {
    format!("{value:.1}{}", UNITS[unit])
  }
}

/// A short form of a timer's schedules for a list: `daily 08:00`, `Mon 13:00`, `every 1d`.
///
/// Takes unit file directives, with calendar expressions as systemd normalizes them. A timer that
/// repeats shows only how often, not the one-off delay before its first run (`OnBootSec=`).
/// Calendar expressions without a short form are shown as they are.
pub fn summarize_schedules(schedules: &[String]) -> String {
  let mut repeating = Vec::new();
  let mut one_off = Vec::new();
  for schedule in schedules {
    let (directive, value) = schedule.split_once('=').unwrap_or(("", schedule));
    match directive {
      "OnCalendar" => repeating.push(summarize_calendar(value)),
      "OnUnitActiveSec" => repeating.push(format!("every {value}")),
      "OnUnitInactiveSec" => repeating.push(format!("{value} after it ends")),
      "OnBootSec" => one_off.push(format!("{value} after boot")),
      "OnStartupSec" => one_off.push(format!("{value} after startup")),
      "OnActiveSec" => one_off.push(format!("{value} after timer starts")),
      _ => one_off.push(schedule.clone()),
    }
  }
  let shown = if repeating.is_empty() { one_off } else { repeating };
  if shown.is_empty() {
    "timer".into()
  } else {
    shown.join(", ")
  }
}

/// Shorten a normalized calendar expression: `[weekdays] year-month-day hour:minute:second [zone]`.
fn summarize_calendar(expression: &str) -> String {
  /// The step of a field that repeats evenly: `15` for `00/15` in a `cycle` of 60 minutes. Steps start
  /// again with each cycle, so `00/45` isn't every 45 minutes: it's at :00 and :45 of each hour.
  fn even_step(field: &str, cycle: u32) -> Option<u32> {
    let step = field.strip_prefix("00/")?.parse().ok()?;
    cycle.is_multiple_of(step).then_some(step)
  }
  fn is_number(field: &str) -> bool {
    !field.is_empty() && field.bytes().all(|byte| byte.is_ascii_digit())
  }

  let parts: Vec<&str> = expression.split_whitespace().collect();
  let (weekdays, date, time) = match parts[..] {
    [date, time] => (None, date, time),
    [weekdays, date, time] if date.contains('-') => (Some(weekdays), date, time),
    _ => return expression.into(),
  };
  let Some((hour, minute)) = time.strip_suffix(":00").and_then(|time| time.split_once(':')) else {
    return expression.into();
  };

  if is_number(hour) && is_number(minute) {
    return match (weekdays, date) {
      (Some(weekdays), "*-*-*") => format!("{weekdays} {hour}:{minute}"),
      (None, "*-*-*") => format!("daily {hour}:{minute}"),
      (None, "*-*-01") => format!("monthly {hour}:{minute}"),
      _ => expression.into(),
    };
  }
  if weekdays.is_some() || date != "*-*-*" {
    return expression.into();
  }
  if let (Some(step), "00") = (even_step(hour, 24), minute) {
    return format!("every {step}h");
  }
  if hour != "*" {
    return expression.into();
  }
  match minute {
    "*" => "every minute".into(),
    "00" => "hourly".into(),
    minute if is_number(minute) => format!("hourly at :{minute}"),
    minute => match even_step(minute, 60) {
      Some(step) => format!("every {step}min"),
      None => expression.into(),
    },
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn summarizes_calendar_schedules() {
    for (expression, expected) in [
      ("*-*-* 08:00:00", "daily 08:00"),
      ("Mon *-*-* 13:00:00", "Mon 13:00"),
      ("Mon..Fri *-*-* 09:30:00", "Mon..Fri 09:30"),
      ("*-*-01 00:00:00", "monthly 00:00"),
      ("*-*-* *:00:00", "hourly"),
      ("*-*-* *:20:00", "hourly at :20"),
      ("*-*-* *:00/15:00", "every 15min"),
      ("*-*-* *:*:00", "every minute"),
      ("*-*-* 00/6:00:00", "every 6h"),
      // No short form
      ("*-*-* 08:00:30", "*-*-* 08:00:30"),
      ("*-01-01 00:00:00", "*-01-01 00:00:00"),
      ("*-*-* 08:00:00 UTC", "*-*-* 08:00:00 UTC"),
      ("Mon *-*-* *:00:00", "Mon *-*-* *:00:00"),
      ("*-*-* 02/6:00:00", "*-*-* 02/6:00:00"),
      ("*-*-* 00/6,03:00:00", "*-*-* 00/6,03:00:00"),
      ("*-*-* *:00/15,20:00", "*-*-* *:00/15,20:00"),
      ("*-*-* *:00/45:00", "*-*-* *:00/45:00"),
      ("*-*-* 00/7:00:00", "*-*-* 00/7:00:00"),
    ] {
      assert_eq!(summarize_schedules(&[format!("OnCalendar={expression}")]), expected);
    }
  }

  #[test]
  fn summaries_prefer_the_repeating_schedule() {
    let summarize =
      |schedules: &[&str]| summarize_schedules(&schedules.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(summarize(&["OnBootSec=15min", "OnUnitActiveSec=1d"]), "every 1d");
    assert_eq!(summarize(&["OnBootSec=15min"]), "15min after boot");
    assert_eq!(summarize(&["OnCalendar=*-*-* 08:00:00", "OnCalendar=*-*-* 20:00:00"]), "daily 08:00, daily 20:00");
    assert_eq!(summarize(&[]), "timer");
  }

  #[test]
  fn remote_timestamps_keep_their_timezone_without_a_relative_guess() {
    let formatted = format_systemd_timestamp("Wed 2026-07-08 10:00:00 PDT", true);

    assert_eq!(formatted, Some(("2026-07-08 10:00 PDT".into(), None)));
  }
}
