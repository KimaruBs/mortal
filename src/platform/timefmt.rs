//! Small local-time formatting helpers for chat-list and message timestamps.

use chrono::{Datelike, Local, TimeZone};

fn local(unix: i64) -> Option<chrono::DateTime<Local>> {
    if unix <= 0 {
        return None;
    }
    Local.timestamp_opt(unix, 0).single()
}

/// "14:32:07" for a message bubble/archive row. Chat-list rows keep the short form.
pub fn message_time(unix: i64) -> String {
    local(unix)
        .map(|d| d.format("%H:%M:%S").to_string())
        .unwrap_or_default()
}

/// Stable per-day key used to decide where date separators go.
pub fn day_key(unix: i64) -> String {
    local(unix).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default()
}

/// Human-readable separator label: Today / Yesterday / 5 June / 5 June 2024.
pub fn date_label(unix: i64) -> String {
    let Some(dt) = local(unix) else { return String::new() };
    let today = Local::now().date_naive();
    let day = dt.date_naive();
    if day == today {
        "Today".to_string()
    } else if Some(day) == today.pred_opt() {
        "Yesterday".to_string()
    } else if dt.year() == Local::now().year() {
        dt.format("%d %B").to_string()
    } else {
        dt.format("%d %B %Y").to_string()
    }
}

/// "0:07", "12:34" for voice/audio/video-note durations.
pub fn duration_label(seconds: i32) -> String {
    let seconds = seconds.max(0);
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// Voice notes are often stored with a floored one-second duration in TDLib, while Telegram's
/// UI rounds the short clip up (1 -> 2). Keep audio/video durations exact.
pub fn voice_duration_label(seconds: i32) -> String {
    let seconds = seconds.max(0);
    duration_label(if seconds == 1 { 2 } else { seconds })
}

/// Telegram-style chat list timestamp: time for today, day/month for this year, full date before.
pub fn chat_time(unix: i64) -> String {
    let Some(dt) = local(unix) else { return String::new() };
    let now = Local::now();
    if dt.date_naive() == now.date_naive() {
        dt.format("%H:%M").to_string()
    } else if dt.year() == now.year() {
        dt.format("%d.%m").to_string()
    } else {
        dt.format("%d.%m.%Y").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_voice_one_second_rounds_to_two() {
        assert_eq!(voice_duration_label(1), "0:02");
        assert_eq!(voice_duration_label(2), "0:02");
        assert_eq!(voice_duration_label(10), "0:10");
        assert_eq!(voice_duration_label(61), "1:01");
    }
}
