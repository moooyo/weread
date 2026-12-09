//! Local reading statistics derived from persisted reading sessions, books,
//! and annotations in UTC+8 (Asia/Shanghai) calendar buckets.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Datelike, Duration, FixedOffset, Months, NaiveDate, Utc};

use crate::domain::{Annotation, Book, ReadingSession};

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub period_label: String,
    pub seconds: u64,
    pub days: u32,
    pub average_seconds: u64,
    pub finished: u32,
    pub annotations: u32,
    pub bars: Vec<Bar>,
    pub ranking: Vec<Rank>,
    pub calendar: Vec<i32>,
    pub calendar_offset: usize,
    pub calendar_label: String,
    pub preferences: Vec<Preference>,
    pub range_start: i64,
    pub range_end: i64,
    pub offset: i32,
}

#[derive(Clone, Debug, Default)]
pub struct Bar {
    pub label: String,
    pub seconds: u64,
    pub future: bool,
    pub available: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Rank {
    pub book_id: String,
    pub title: String,
    pub seconds: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Preference {
    pub category: String,
    pub seconds: u64,
    pub percent: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Period {
    Week,
    Month,
    Year,
    Total,
}

impl Period {
    fn parse(raw: &str) -> Self {
        match raw {
            "month" => Self::Month,
            "year" => Self::Year,
            "total" => Self::Total,
            _ => Self::Week,
        }
    }
}

fn shanghai_offset() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).expect("valid UTC+8 offset")
}

fn local_date(instant: DateTime<Utc>, tz: FixedOffset) -> NaiveDate {
    instant.with_timezone(&tz).date_naive()
}

fn midnight(date: NaiveDate, tz: FixedOffset) -> i64 {
    date.and_hms_opt(0, 0, 0)
        .expect("valid midnight")
        .and_local_timezone(tz)
        .single()
        .map_or(0, |dt| dt.timestamp())
}

fn month_start(date: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap_or(date)
}

fn shift_months(date: NaiveDate, delta: i32) -> NaiveDate {
    if delta >= 0 {
        date.checked_add_months(Months::new(delta as u32))
            .unwrap_or(date)
    } else {
        date.checked_sub_months(Months::new(delta.unsigned_abs()))
            .unwrap_or(date)
    }
}

fn resolve_bounds(
    period: Period,
    offset: i32,
    today: NaiveDate,
    sessions: &[ReadingSession],
    annotations: &[Annotation],
    tz: FixedOffset,
) -> (NaiveDate, NaiveDate) {
    match period {
        Period::Week => {
            let monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
            let start = monday + Duration::weeks(i64::from(offset));
            (start, start + Duration::days(7))
        }
        Period::Month => {
            let start = shift_months(month_start(today), offset);
            (start, shift_months(start, 1))
        }
        Period::Year => {
            let year = today.year().saturating_add(offset);
            let start = NaiveDate::from_ymd_opt(year, 1, 1).unwrap_or(today);
            let end = NaiveDate::from_ymd_opt(year.saturating_add(1), 1, 1)
                .unwrap_or(start + Duration::days(366));
            (start, end)
        }
        Period::Total => {
            let earliest_ts = sessions
                .iter()
                .map(|s| s.started_at)
                .chain(annotations.iter().map(|a| a.created_at))
                .min();
            let start = earliest_ts
                .and_then(|ts| DateTime::from_timestamp(ts, 0))
                .map(|dt| local_date(dt, tz).min(today))
                .unwrap_or(today);
            (start, today.succ_opt().unwrap_or(today))
        }
    }
}

/// Summarize local reading sessions, books, and annotations into a [`Report`].
///
/// Sessions crossing midnight are allocated proportionally by integer arithmetic
/// across calendar days so total seconds are conserved.
pub fn summarize(
    period: &str,
    offset: i32,
    now: DateTime<Utc>,
    sessions: &[ReadingSession],
    books: &[Book],
    annotations: &[Annotation],
) -> Report {
    let period = Period::parse(period);
    let tz = shanghai_offset();
    let today = local_date(now, tz);
    let (start, end) = resolve_bounds(period, offset, today, sessions, annotations, tz);
    let range_start = midnight(start, tz);
    let range_end = midnight(end, tz).min(now.timestamp());

    // Deduplicate identical sessions by (book_id, started_at, ended_at, seconds).
    let mut seen = HashSet::with_capacity(sessions.len());
    let deduped: Vec<&ReadingSession> = sessions
        .iter()
        .filter(|s| seen.insert((s.book_id.as_str(), s.started_at, s.ended_at, s.seconds)))
        .collect();

    let (daily, per_book) = aggregate(&deduped, range_start, range_end, tz);
    let seconds: u64 = daily.values().copied().fold(0u64, u64::saturating_add);
    let days = daily.len().min(u32::MAX as usize) as u32;
    let elapsed_days = (today.succ_opt().unwrap_or(today).min(end) - start)
        .num_days()
        .max(1) as u64;
    let average_basis = if matches!(period, Period::Week | Period::Month) {
        elapsed_days
    } else {
        u64::from(days.max(1))
    };

    let catalog: HashMap<&str, &Book> = books.iter().map(|b| (b.id.as_str(), b)).collect();
    let mut ranking: Vec<Rank> = per_book
        .iter()
        .map(|(book_id, secs)| Rank {
            book_id: book_id.clone(),
            title: catalog
                .get(book_id.as_str())
                .map_or_else(|| book_id.clone(), |b| b.title.clone()),
            seconds: *secs,
        })
        .collect();
    ranking.sort_by(|a, b| b.seconds.cmp(&a.seconds).then_with(|| a.book_id.cmp(&b.book_id)));

    let finished = books
        .iter()
        .filter(|b| b.finished && per_book.contains_key(&b.id))
        .count()
        .min(u32::MAX as usize) as u32;
    let annotation_count = annotations
        .iter()
        .filter(|a| a.created_at >= range_start && a.created_at < range_end)
        .count()
        .min(u32::MAX as usize) as u32;

    let mut categories = BTreeMap::<String, u64>::new();
    for (book_id, dur) in &per_book {
        let cat = catalog
            .get(book_id.as_str())
            .map(|b| b.category.as_str())
            .filter(|c| !c.trim().is_empty())
            .unwrap_or("uncategorized");
        let entry = categories.entry(cat.to_owned()).or_default();
        *entry = entry.saturating_add(*dur);
    }
    let mut preferences: Vec<Preference> = categories
        .into_iter()
        .map(|(category, dur)| Preference {
            category,
            seconds: dur,
            percent: if seconds == 0 {
                0
            } else {
                (u128::from(dur) * 100 / u128::from(seconds)) as u32
            },
        })
        .collect();
    preferences.sort_by(|a, b| {
        b.seconds
            .cmp(&a.seconds)
            .then_with(|| a.category.cmp(&b.category))
    });

    let calendar_date = if matches!(period, Period::Year | Period::Total) {
        end.pred_opt().unwrap_or(start).min(today)
    } else {
        start
    };
    let cal_start = month_start(calendar_date);
    let cal_end = shift_months(cal_start, 1);
    let (cal_daily, _) = aggregate(
        &deduped,
        midnight(cal_start, tz),
        midnight(cal_end, tz).min(now.timestamp()),
        tz,
    );
    let calendar = cal_start
        .iter_days()
        .take_while(|d| *d < cal_end)
        .map(|d| match cal_daily.get(&d).copied().unwrap_or(0) {
            0 => 0,
            1..=2699 => 1,
            2700..=5999 => 2,
            _ => 3,
        })
        .collect();

    let bars = build_bars(period, start, end, today, &daily);
    let period_label = match period {
        Period::Week => format!(
            "{} – {}",
            start.format("%Y-%m-%d"),
            end.pred_opt().unwrap_or(start).format("%Y-%m-%d")
        ),
        Period::Month => start.format("%Y-%m").to_string(),
        Period::Year => start.format("%Y").to_string(),
        Period::Total => format!("{} – {}", start.format("%Y-%m-%d"), today.format("%Y-%m-%d")),
    };

    Report {
        period_label,
        seconds,
        days,
        average_seconds: seconds / average_basis,
        finished,
        annotations: annotation_count,
        bars,
        ranking,
        calendar,
        calendar_offset: cal_start.weekday().num_days_from_monday() as usize,
        calendar_label: cal_start.format("%Y-%m").to_string(),
        preferences,
        range_start,
        range_end,
        offset,
    }
}

fn aggregate(
    sessions: &[&ReadingSession],
    start: i64,
    end: i64,
    tz: FixedOffset,
) -> (BTreeMap<NaiveDate, u64>, HashMap<String, u64>) {
    let mut daily = BTreeMap::<NaiveDate, u64>::new();
    let mut per_book = HashMap::<String, u64>::new();
    for session in sessions {
        let Some(elapsed) = session.ended_at.checked_sub(session.started_at) else {
            continue;
        };
        if elapsed <= 0 || session.seconds == 0 {
            continue;
        }
        let elapsed_u64 = elapsed as u64;
        let active = session.seconds.min(elapsed_u64);
        let mut cursor = session.started_at.max(start);
        let upper = session.ended_at.min(end);
        let mut assigned_total = 0u64;
        while cursor < upper {
            let Some(instant) = DateTime::from_timestamp(cursor, 0) else {
                break;
            };
            let date = local_date(instant, tz);
            let Some(next_date) = date.succ_opt() else {
                break;
            };
            let next_mid = midnight(next_date, tz);
            let slice_end = next_mid.min(upper);
            if slice_end <= cursor {
                break;
            }
            let prev_done = (cursor - session.started_at) as u64;
            let next_done = (slice_end - session.started_at) as u64;
            let cum_prev = (u128::from(active) * u128::from(prev_done) / u128::from(elapsed_u64)) as u64;
            let cum_next = (u128::from(active) * u128::from(next_done) / u128::from(elapsed_u64)) as u64;
            let slice_sec = cum_next.saturating_sub(cum_prev);
            if slice_sec > 0 {
                let entry = daily.entry(date).or_default();
                *entry = entry.saturating_add(slice_sec);
                assigned_total = assigned_total.saturating_add(slice_sec);
            }
            cursor = slice_end;
        }
        if assigned_total > 0 {
            let entry = per_book.entry(session.book_id.clone()).or_default();
            *entry = entry.saturating_add(assigned_total);
        }
    }
    (daily, per_book)
}

fn build_bars(
    period: Period,
    start: NaiveDate,
    end: NaiveDate,
    today: NaiveDate,
    daily: &BTreeMap<NaiveDate, u64>,
) -> Vec<Bar> {
    match period {
        Period::Week => start
            .iter_days()
            .take(7)
            .map(|day| Bar {
                label: day.format("%m-%d").to_string(),
                seconds: daily.get(&day).copied().unwrap_or(0),
                future: day > today,
                available: true,
            })
            .collect(),
        Period::Month => start
            .iter_days()
            .take_while(|day| *day < end)
            .map(|day| Bar {
                label: day.format("%d").to_string(),
                seconds: daily.get(&day).copied().unwrap_or(0),
                future: day > today,
                available: true,
            })
            .collect(),
        Period::Year => (1..=12u32)
            .filter_map(|m| NaiveDate::from_ymd_opt(start.year(), m, 1))
            .map(|m_start| {
                let m_end = shift_months(m_start, 1);
                let secs: u64 = daily
                    .range(m_start..m_end)
                    .map(|(_, v)| *v)
                    .fold(0u64, u64::saturating_add);
                Bar {
                    label: format!("{m_start}", m_start = m_start.format("%m")),
                    seconds: secs,
                    future: m_start > today,
                    available: true,
                }
            })
            .collect(),
        Period::Total => {
            let mut by_year = BTreeMap::<i32, u64>::new();
            for (day, secs) in daily {
                let entry = by_year.entry(day.year()).or_default();
                *entry = entry.saturating_add(*secs);
            }
            by_year
                .into_iter()
                .map(|(year, secs)| Bar {
                    label: year.to_string(),
                    seconds: secs,
                    future: year > today.year(),
                    available: true,
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarizes_weekly_sessions_ranking_and_annotations() {
        let now = DateTime::from_timestamp(1_760_000_000, 0).unwrap();
        let book = Book {
            id: "b1".into(),
            title: "Test Book".into(),
            category: "Tech".into(),
            finished: true,
            ..Book::default()
        };
        let session = ReadingSession {
            id: "s1".into(),
            book_id: "b1".into(),
            started_at: now.timestamp() - 1800,
            ended_at: now.timestamp() - 600,
            seconds: 1200,
        };
        let note = Annotation {
            id: "a1".into(),
            book_id: "b1".into(),
            created_at: now.timestamp() - 1000,
            ..Annotation::default()
        };
        let report = summarize("week", 0, now, &[session], &[book], &[note]);
        assert_eq!(report.seconds, 1200);
        assert_eq!(report.days, 1);
        assert_eq!(report.finished, 1);
        assert_eq!(report.annotations, 1);
        assert_eq!(report.bars.len(), 7);
        assert_eq!(report.ranking.len(), 1);
        assert_eq!(report.ranking[0].title, "Test Book");
    }
}
