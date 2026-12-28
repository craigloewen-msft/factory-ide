//! How a moment is written, everywhere the user reads one.
//!
//! One rule for the whole app, in the browser's own timezone: today reads
//! `14:05`, earlier this year `3 Jun 14:05`, another year `3 Jun 2024`, and
//! hovering over any of them gives the date and time in full. A moment that
//! was never recorded draws nothing.
//!
//! A log keeps a bare `14:05` on each row ([`Clock`]) and names the day on a
//! line of its own where it changes ([`day_lines`], [`DayLine`]).
//!
//! Only the browser knows the user's timezone, so on the server every one of
//! these is empty. The app is drawn only once a folder is open, which only
//! becomes true on the client, so an empty time never reaches him.

use super::factory::{rail_clock, since};
use factory_core::range::{civil, iso};
use factory_core::Timestamp;
use leptos::prelude::*;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// A moment on a wall clock: the day, counted from 1970-01-01, and the second
/// of that day.
#[derive(Clone, Copy)]
struct Wall {
    day: i64,
    second: i64,
}

impl Wall {
    /// `ahead` is how many minutes the timezone was ahead of UTC at `at`.
    fn new(at: Timestamp, ahead: i64) -> Self {
        let seconds = at.0.div_euclid(1_000) + ahead * 60;
        Self {
            day: seconds.div_euclid(86_400),
            second: seconds.rem_euclid(86_400),
        }
    }

    fn clock(self) -> String {
        format!("{:02}:{:02}", self.second / 3_600, self.second / 60 % 60)
    }

    fn short(self, today: Option<i64>) -> String {
        if today == Some(self.day) {
            return self.clock();
        }
        let day = day_month(self.day);
        match other_year(self.day, today) {
            Some(year) => format!("{day} {year}"),
            None => format!("{day} {}", self.clock()),
        }
    }

    fn full(self) -> String {
        format!(
            "{} {} {}, {}:{:02}",
            weekday(self.day),
            day_month(self.day),
            civil(self.day).0,
            self.clock(),
            self.second % 60
        )
    }
}

/// A day number as "3 Jun".
pub(crate) fn day_month(day: i64) -> String {
    let (_, month, date) = civil(day);
    format!("{date} {}", MONTHS[month as usize - 1])
}

fn weekday(day: i64) -> &'static str {
    // 1970-01-01 was a Thursday.
    WEEKDAYS[(day + 4).rem_euclid(7) as usize]
}

/// The year of `day`, when it is not this one.
fn other_year(day: i64, today: Option<i64>) -> Option<i64> {
    let year = civil(day).0;
    today.is_some_and(|t| civil(t).0 != year).then_some(year)
}

/// A day line's words: "Tue 3 Jun", with the year when it is not this one.
fn day_name(day: i64, today: Option<i64>) -> String {
    let name = format!("{} {}", weekday(day), day_month(day));
    match other_year(day, today) {
        Some(year) => format!("{name} {year}"),
        None => name,
    }
}

/// How far ahead of UTC the user's clock was at `at`, in minutes. Asked for
/// each moment, because a clock change moves it.
fn minutes_ahead(at: Timestamp) -> Option<i64> {
    #[cfg(feature = "hydrate")]
    {
        let date = js_sys::Date::new(&wasm_bindgen::JsValue::from_f64(at.0 as f64));
        Some(-(date.get_timezone_offset() as i64))
    }
    #[cfg(not(feature = "hydrate"))]
    {
        let _ = at;
        None
    }
}

fn wall(at: Timestamp) -> Option<Wall> {
    minutes_ahead(at).map(|ahead| Wall::new(at, ahead))
}

/// The date and time in full, for hover text: "Tue 3 Jun 2025, 14:05:09".
pub(crate) fn full(at: Timestamp) -> String {
    wall(at).map(Wall::full).unwrap_or_default()
}

/// A moment by the rule above, for a sentence built as text. Read `today` from
/// [`today`].
pub(crate) fn short(at: Option<Timestamp>, today: Option<i64>) -> String {
    at.and_then(wall)
        .map(|w| w.short(today))
        .unwrap_or_default()
}

/// The user's current day, shared by everything that draws a time. It changes
/// only at midnight, so a page left open overnight stays right and nothing is
/// redrawn in between.
#[derive(Clone, Copy)]
struct Today(Memo<Option<i64>>);

/// Starts the shared day. Called once, by the app.
pub(crate) fn provide_today() {
    let now = rail_clock();
    let day = Memo::new(move |_| now.get().and_then(wall).map(|w| w.day));
    provide_context(Today(day));
}

pub(crate) fn today() -> Memo<Option<i64>> {
    use_context::<Today>().map_or_else(|| Memo::new(|_| None), |t| t.0)
}

fn stamp(at: Timestamp, text: impl Fn() -> String + Send + Sync + 'static) -> impl IntoView {
    let utc = Wall::new(at, 0);
    let machine = format!("{}T{}Z", iso(utc.day), utc.clock());
    view! { <time class="when" datetime=machine title=full(at)>{text}</time> }
}

/// A moment, by the rule at the top of this file.
#[component]
pub(crate) fn When(at: Option<Timestamp>) -> impl IntoView {
    let today = today();
    at.map(|at| stamp(at, move || short(Some(at), today.get())))
}

/// A log row's time, whose day is on the line above.
#[component]
pub(crate) fn Clock(at: Option<Timestamp>) -> impl IntoView {
    at.map(|at| stamp(at, move || wall(at).map(Wall::clock).unwrap_or_default()))
}

/// How long ago it was, where age is the point: "6m ago".
#[component]
pub(crate) fn Ago(at: Option<Timestamp>, now: Memo<Option<Timestamp>>) -> impl IntoView {
    at.map(|at| stamp(at, move || since(now.get(), Some(at))))
}

/// For each row of a log, the day to name above it, if any.
///
/// The reader takes an unmarked row to be from today, so the first line comes
/// at the first row that is not. It works for either order, and a row with no
/// time is passed over.
fn breaks(days: impl Iterator<Item = Option<i64>>, today: Option<i64>) -> Vec<Option<i64>> {
    let mut named = today;
    days.map(|day| {
        let day = day?;
        (named.replace(day) != Some(day)).then_some(day)
    })
    .collect()
}

/// [`breaks`] for the times a log shows.
pub(crate) fn day_lines(
    times: impl Iterator<Item = Option<Timestamp>>,
    today: Option<i64>,
) -> Vec<Option<i64>> {
    breaks(times.map(|at| at.and_then(wall).map(|w| w.day)), today)
}

/// The thin line that names a day in a log.
#[component]
pub(crate) fn DayLine(day: Option<i64>) -> impl IntoView {
    let today = today();
    day.map(|day| view! { <div class="day-line">{move || day_name(day, today.get())}</div> })
}

/// A short dated list, such as what happened to a request.
#[component]
pub(crate) fn Moments(list: Vec<(Timestamp, String)>) -> impl IntoView {
    view! {
        <ul class="moments">
            {list
                .into_iter()
                .map(|(at, what)| view! { <li><When at=Some(at)/><span>{what}</span></li> })
                .collect_view()}
        </ul>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use factory_core::range::{days_from_civil, parse_rfc3339_ms};

    fn at(utc: &str) -> Timestamp {
        Timestamp(parse_rfc3339_ms(utc).unwrap())
    }

    fn day(y: i64, m: u32, d: u32) -> Option<i64> {
        Some(days_from_civil(y, m, d))
    }

    #[test]
    fn a_moment_says_no_more_than_the_day_it_is_read_on_needs() {
        let w = Wall::new(at("2025-06-03T14:05:09Z"), 0);
        assert_eq!(w.short(day(2025, 6, 3)), "14:05");
        assert_eq!(w.short(day(2025, 6, 4)), "3 Jun 14:05", "yesterday");
        assert_eq!(w.short(day(2026, 1, 1)), "3 Jun 2025");
        assert_eq!(w.short(None), "3 Jun 14:05");
        assert_eq!(w.full(), "Tue 3 Jun 2025, 14:05:09");
    }

    #[test]
    fn the_day_is_the_users_own() {
        let today = day(2025, 6, 3);
        let before = Wall::new(at("2025-06-03T23:59:59Z"), 0);
        let after = Wall::new(at("2025-06-04T00:00:00Z"), 0);
        assert_eq!(before.short(today), "23:59");
        assert_eq!(after.short(today), "4 Jun 00:00");
        // The same moment is already tomorrow in India and still today in New York.
        let late = at("2025-06-03T20:00:00Z");
        assert_eq!(Wall::new(late, 330).short(today), "4 Jun 01:30");
        assert_eq!(Wall::new(late, -240).short(today), "16:00");
        // Behind UTC at the turn of a year, and before 1970.
        let new_year = Wall::new(at("2025-01-01T03:00:00Z"), -300);
        assert_eq!(new_year.full(), "Tue 31 Dec 2024, 22:00:00");
        assert_eq!(
            Wall::new(Timestamp(-1), 0).full(),
            "Wed 31 Dec 1969, 23:59:59"
        );
    }

    /// London's clocks go back at 01:00 UTC on 26 Oct 2025, so two moments an
    /// hour apart read the same. Each is written with its own offset.
    #[test]
    fn a_clock_change_moves_the_hour() {
        let summer = Wall::new(at("2025-10-26T00:30:00Z"), 60);
        let winter = Wall::new(at("2025-10-26T01:30:00Z"), 0);
        assert_eq!((summer.clock(), summer.day), (winter.clock(), winter.day));
        assert_eq!(summer.clock(), "01:30");
    }

    #[test]
    fn a_log_names_a_day_only_where_it_changes() {
        let lines = |days: &[Option<i64>]| breaks(days.iter().copied(), Some(9));
        assert_eq!(lines(&[Some(9), Some(9)]), [None, None], "all today");
        // Oldest first, then newest first.
        assert_eq!(
            lines(&[Some(7), Some(7), Some(8), Some(9)]),
            [Some(7), None, Some(8), Some(9)]
        );
        assert_eq!(
            lines(&[Some(9), Some(8), Some(8), Some(7)]),
            [None, Some(8), None, Some(7)]
        );
        // A row with no time neither gets a line nor ends the day.
        assert_eq!(
            lines(&[None, Some(8), None, Some(8)]),
            [None, Some(8), None, None]
        );
    }

    #[test]
    fn a_day_line_gives_the_year_only_when_it_is_another() {
        let d = days_from_civil(2024, 2, 29);
        assert_eq!(day_name(d, day(2024, 3, 1)), "Thu 29 Feb");
        assert_eq!(day_name(d, day(2025, 3, 1)), "Thu 29 Feb 2024");
    }

    #[test]
    fn a_time_never_recorded_draws_nothing() {
        Owner::new().with(|| {
            assert!(!view! { <When at=None/> }.to_html().contains("time"));
            let drawn = view! { <When at=Some(at("2025-06-03T14:05:09Z"))/> }.to_html();
            assert!(drawn.contains("2025-06-03T14:05Z"), "{drawn}");
        });
    }
}
