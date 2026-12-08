use chrono::{DateTime, Datelike, Months, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    sync::LazyLock,
};

static CHECK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:[-+*]|\d+[.)])\s+\[([xX /-])\]\s+(.*)$").unwrap());
static TIME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:[01]?[0-9]|2[0-3]):[0-5][0-9]\b").unwrap());
static MARK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("[🛫⏳📅🔁✅❌➕🔺⏫🔼🔽⏬]\u{fe0f}?").unwrap());
static DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]{4}-[0-9]{2}-[0-9]{2})(?:\s|$)").unwrap());
static BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|\s)\^([a-zA-Z0-9-]+)\s*$").unwrap());
static EVERY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^every(?: ([1-9][0-9]*))? (day|week|month|year)s?$").unwrap());

#[derive(Debug, Clone)]
pub struct Task {
    pub id: Vec<u8>,
    pub path: String,
    pub line: usize,
    pub status: &'static str,
    pub description: String,
    pub time: NaiveTime,
    pub dates: [Option<NaiveDate>; 3],
    pub recurrence: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub enum Repeat {
    Days(u32),
    Months(u32),
}

impl Repeat {
    pub fn parse(rule: &str) -> Option<Self> {
        let cap = EVERY.captures(rule.trim())?;
        let n: u32 = cap.get(1).map_or(Some(1), |m| m.as_str().parse().ok())?;
        match &cap[2] {
            "day" => Some(Self::Days(n)),
            "week" => Some(Self::Days(n.checked_mul(7)?)),
            "month" => Some(Self::Months(n)),
            "year" => Some(Self::Months(n.checked_mul(12)?)),
            _ => None,
        }
    }

    fn matches(self, anchor: NaiveDate, date: NaiveDate) -> bool {
        match self {
            Self::Days(n) => (date - anchor).num_days() % i64::from(n) == 0,
            Self::Months(n) => {
                let delta = (date.year() - anchor.year()) * 12 + date.month() as i32
                    - anchor.month() as i32;
                let Ok(delta) = u32::try_from(delta) else {
                    return false;
                };
                delta % n == 0 && anchor.checked_add_months(Months::new(delta)) == Some(date)
            }
        }
    }
}

pub fn next_slot(
    dates: [Option<NaiveDate>; 3],
    time: NaiveTime,
    repeat: Option<Repeat>,
    tz: Tz,
    from: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let local_date = from.with_timezone(&tz).date_naive();
    dates
        .into_iter()
        .flatten()
        .filter_map(|anchor| {
            let mut index = match repeat {
                Some(Repeat::Days(step)) => (local_date - anchor).num_days().max(0) as u32 / step,
                Some(Repeat::Months(step)) => {
                    let months = (local_date.year() - anchor.year()) * 12
                        + local_date.month() as i32
                        - anchor.month() as i32;
                    months.max(0) as u32 / step
                }
                None => 0,
            };
            loop {
                let date = match repeat {
                    Some(Repeat::Days(step)) => anchor
                        .checked_add_days(chrono::Days::new(u64::from(index) * u64::from(step)))?,
                    Some(Repeat::Months(step)) => {
                        anchor.checked_add_months(Months::new(index.checked_mul(step)?))?
                    }
                    None => anchor,
                };
                if date.year() > 9999 {
                    return None;
                }
                if let Some(at) = tz.from_local_datetime(&date.and_time(time)).earliest()
                    && at >= from
                {
                    return Some(at.to_utc());
                }
                repeat?;
                index += 1;
            }
        })
        .min()
}

pub fn due_slots(
    dates: [Option<NaiveDate>; 3],
    time: NaiveTime,
    repeat: Option<Repeat>,
    tz: Tz,
    from: DateTime<Utc>,
    now: DateTime<Utc>,
) -> BTreeSet<i64> {
    let mut slots = BTreeSet::new();
    for date in from
        .with_timezone(&tz)
        .date_naive()
        .iter_days()
        .take_while(|d| *d <= now.with_timezone(&tz).date_naive())
    {
        if dates.into_iter().flatten().any(|anchor| {
            date == anchor || (date > anchor && repeat.is_some_and(|r| r.matches(anchor, date)))
        }) && let Some(at) = tz.from_local_datetime(&date.and_time(time)).earliest()
            && at >= from
            && at <= now
        {
            slots.insert(at.timestamp());
        }
    }
    slots
}

type Parsed<'a> = (
    &'static str,
    String,
    NaiveTime,
    [Option<NaiveDate>; 3],
    Option<String>,
    Option<&'a str>,
);

fn parse(line: &str) -> Option<Parsed<'_>> {
    let caps = CHECK.captures(line)?;
    let status = match &caps[1] {
        "x" | "X" => "DONE",
        "-" => "CANCELLED",
        "/" => "IN_PROGRESS",
        " " => "TODO",
        _ => return None,
    };
    let body = caps.get(2)?.as_str();
    let parsed_block = BLOCK.captures(body);
    let block = parsed_block
        .as_ref()
        .and_then(|m| m.get(1))
        .map(|m| m.as_str());
    let body = parsed_block
        .as_ref()
        .and_then(|m| m.get(0))
        .map_or(body, |m| &body[..m.start()]);
    let mut dates = [None; 3];
    let mut recurrence = None;
    let mut marks = MARK.find_iter(body).peekable();
    let title = &body[..marks.peek()?.start()];
    let time = TIME.find(title)?;
    let description = format!("{} {}", &title[..time.start()], &title[time.end()..]);
    let description = description.split_whitespace().collect::<Vec<_>>().join(" ");
    if description.is_empty() {
        return None;
    }
    let time = NaiveTime::parse_from_str(time.as_str(), "%H:%M").ok()?;
    while let Some(mark) = marks.next() {
        let value = body[mark.end()..marks.peek().map_or(body.len(), |next| next.start())].trim();
        let slot = match mark.as_str().chars().next()? {
            '🛫' => 0,
            '⏳' => 1,
            '📅' => 2,
            '🔁' => {
                if !value.is_empty() {
                    recurrence = Some(value.to_string());
                }
                continue;
            }
            _ => continue,
        };
        let date =
            NaiveDate::parse_from_str(DATE.captures(value)?.get(1)?.as_str(), "%Y-%m-%d").ok()?;
        if date.year() < 1000 || dates[slot].replace(date).is_some() {
            return None;
        }
    }
    if dates.iter().all(Option::is_none) {
        return None;
    }
    Some((status, description, time, dates, recurrence, block))
}

pub fn scan(path: &str, text: &str) -> Vec<Task> {
    let mut seen = HashMap::new();
    let mut fence = None;
    let mut tasks = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        if let Some(ch) = trimmed.chars().next().filter(|c| matches!(c, '`' | '~')) {
            let count = trimmed.bytes().take_while(|c| *c == ch as u8).count();
            if count >= 3 {
                match fence {
                    None => fence = Some((ch, count)),
                    Some((opener, len))
                        if ch == opener && count >= len && trimmed[count..].trim().is_empty() =>
                    {
                        fence = None
                    }
                    _ => {}
                }
                continue;
            }
        }
        if fence.is_some() {
            continue;
        }
        let Some((status, description, time, dates, recurrence, block)) = parse(line) else {
            continue;
        };
        // Distinguish duplicate tasks while avoiding dependence on physical line numbers.
        let key = match block {
            Some(b) => format!("block:{b}"),
            None => format!("description:{description}"),
        };
        let ordinal: &mut u64 = seen.entry(key.clone()).or_default();
        let mut hash = Sha256::new();
        hash.update((path.len() as u64).to_be_bytes());
        hash.update(path);
        hash.update(key);
        hash.update(ordinal.to_be_bytes());
        *ordinal += 1;
        tasks.push(Task {
            id: hash.finalize().to_vec(),
            path: path.to_owned(),
            line: index + 1,
            status,
            description,
            time,
            dates,
            recurrence,
        });
    }
    tasks
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scans_requested_statuses_and_only_valid_reminders() {
        let tasks = scan(
            "test.md",
            "- [ ] TODO 买菜 10:00 🛫 2026-06-01 ⏳ 2026-06-02 📅 2026-06-03 🔁 every week\n- [/] in progress 00:00 ⏳ 2026-06-01\n- [x] done 23:59 📅 2026-06-01\n- [X] done 10:00 📅 2026-06-01\n- [-] cancelled 10:00 📅 2026-06-01\n- [?] wrong 10:00 📅 2026-06-01\n- [ ] bad time 24:00 📅 2026-06-01\n- [ ] missing date 10:00\n- [ ] invalid date 10:00 📅 2026-02-30\n```md\n- [ ] example 10:00 📅 2026-06-01\n```\n",
        );
        assert_eq!(
            tasks.iter().map(|t| t.status).collect::<Vec<_>>(),
            ["TODO", "IN_PROGRESS", "DONE", "DONE", "CANCELLED"]
        );
        assert_eq!(tasks[0].description, "TODO 买菜");
        assert_eq!(tasks[0].dates.iter().flatten().count(), 3);
        assert_eq!(tasks[0].recurrence.as_deref(), Some("every week"));
        assert_ne!(tasks[2].id, tasks[3].id);
    }
    #[test]
    fn id_survives_status_time_and_line_changes() {
        let a = scan("a.md", "- [ ] old title 10:00 📅 2025-01-01 ^ticket");
        let b = scan("a.md", "\n- [x] new title 11:00 📅 2025-02-01 ^ticket");
        assert_eq!(a[0].id, b[0].id);
    }
    #[test]
    fn single_digit_hour_keeps_task_identity() {
        let a = scan("a.md", "- [ ] 买菜 09:00 📅 2026-06-01");
        let b = scan("a.md", "- [ ] 买菜 9:00 📅 2026-06-01");
        assert_eq!(b.len(), 1);
        assert_eq!(a[0].id, b[0].id);
        assert_eq!(a[0].time, b[0].time);
        assert_eq!(b[0].description, "买菜");
        assert!(scan("a.md", "- [ ] 买菜 9:60 📅 2026-06-01").is_empty());
    }

    #[test]
    fn next_slot_handles_multiple_dates_and_expired_one_offs() {
        let dates = [
            NaiveDate::from_ymd_opt(2026, 6, 1),
            NaiveDate::from_ymd_opt(2046, 6, 2),
            None,
        ];
        let time = NaiveTime::from_hms_opt(9, 0, 0).unwrap();
        let from = Utc.with_ymd_and_hms(2026, 6, 2, 0, 0, 0).unwrap();
        let tz = chrono_tz::Asia::Shanghai;
        assert_eq!(
            next_slot(dates, time, None, tz, from),
            Utc.with_ymd_and_hms(2046, 6, 2, 1, 0, 0).single()
        );
        assert_eq!(
            next_slot([dates[0], None, None], time, None, tz, from),
            None
        );
    }

    #[test]
    fn next_slot_skips_dst_gap_and_resumes_month_end_anchor() {
        let time = NaiveTime::from_hms_opt(2, 30, 0).unwrap();
        let from = Utc.with_ymd_and_hms(2026, 3, 8, 0, 0, 0).unwrap();
        let dates = [NaiveDate::from_ymd_opt(2026, 3, 7), None, None];
        assert_eq!(
            next_slot(
                dates,
                time,
                Repeat::parse("every day"),
                chrono_tz::America::New_York,
                from
            ),
            Utc.with_ymd_and_hms(2026, 3, 9, 6, 30, 0).single()
        );
        let dates = [NaiveDate::from_ymd_opt(2026, 1, 31), None, None];
        let from = Utc.with_ymd_and_hms(2026, 2, 28, 2, 30, 1).unwrap();
        assert_eq!(
            next_slot(
                dates,
                time,
                Repeat::parse("every month"),
                chrono_tz::UTC,
                from
            ),
            Utc.with_ymd_and_hms(2026, 3, 31, 2, 30, 0).single()
        );
    }

    #[test]
    fn monthly_clamps_and_deduplicates_dates() {
        let day = NaiveDate::from_ymd_opt(2026, 1, 31);
        let feb = NaiveDate::from_ymd_opt(2026, 2, 28);
        let time = NaiveTime::from_hms_opt(10, 0, 0).unwrap();
        let at = Utc.with_ymd_and_hms(2026, 2, 28, 2, 0, 0).unwrap();
        let slots = due_slots(
            [day, feb, day],
            time,
            Repeat::parse("every month"),
            chrono_tz::Asia::Shanghai,
            at - chrono::Duration::seconds(1),
            at,
        );
        assert_eq!(slots, [at.timestamp()].into());
    }
    #[test]
    fn skips_nonexistent_dst_time() {
        let day = NaiveDate::from_ymd_opt(2026, 3, 8);
        let time = NaiveTime::from_hms_opt(2, 30, 0).unwrap();
        let at = Utc.with_ymd_and_hms(2026, 3, 8, 9, 0, 0).unwrap();
        assert!(
            due_slots(
                [day, None, None],
                time,
                None,
                chrono_tz::America::New_York,
                at - chrono::Duration::hours(3),
                at
            )
            .is_empty()
        );
    }
}
