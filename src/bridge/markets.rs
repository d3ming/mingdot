//! Optional desk data. This thread shares no client, executor, queue or
//! network deadline with the bridge. The WS writer can only try-read one frame.
use crate::config::{MarketsConfig, resolve_optional_secret};
use jiff::{
    Timestamp, Zoned,
    civil::{Date, Time, Weekday},
    tz::TimeZone,
};
use reqwest::{
    Client, RequestBuilder,
    header::{HeaderMap, HeaderValue},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

mod alpha;

type Slot = Mutex<Option<Arc<str>>>;
#[derive(Clone, Default)]
pub(super) struct Feed(Arc<Slot>);

impl Feed {
    pub fn newer_than(&self, last: Option<&Arc<str>>) -> Option<Arc<str>> {
        let guard = self.0.try_lock().ok()?;
        let frame = guard.as_ref()?;
        if last.is_some_and(|v| Arc::ptr_eq(frame, v)) {
            return None;
        }
        Some(frame.clone())
    }
    pub(super) fn publish(&self, value: String) {
        if value.len() <= 512
            && let Ok(mut slot) = self.0.lock()
        {
            *slot = Some(value.into());
        }
    }
}

fn valid(cfg: &MarketsConfig) -> bool {
    matches!(cfg.feed.as_str(), "iex" | "sip" | "alpha")
        && cfg.tickers.len() == 3
        && cfg.tickers.iter().enumerate().all(|(i, s)| {
            (1..=5).contains(&s.len())
                && s.bytes().all(|b| b.is_ascii_uppercase())
                && !cfg.tickers[..i].contains(s)
        })
}

pub(super) fn spawn(cfg: &MarketsConfig, dotenv: Option<&Path>) -> Option<Feed> {
    if !cfg.enabled {
        return None;
    }
    if !valid(cfg) {
        tracing::warn!("Desk markets disabled: invalid feed or ticker list");
        return None;
    }
    let feed = Feed::default();
    let slot = Arc::downgrade(&feed.0);
    let cfg = cfg.clone();
    let path = dotenv.map(Path::to_owned);
    let started = std::thread::Builder::new()
        .name("desk-markets".into())
        .spawn(move || {
            if cfg.feed == "alpha" {
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    runtime.block_on(alpha::run(cfg, slot));
                }
                return;
            }
            let Some(client) = market_client(path.as_deref()) else {
                tracing::warn!(
                    "Desk markets unavailable: check bridge quote credentials and HTTP client"
                );
                return;
            };
            let (Ok(zone), Ok(runtime)) = (
                TimeZone::get("America/New_York"),
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build(),
            ) else {
                tracing::warn!("Desk markets unavailable: check time zone data and worker runtime");
                return;
            };
            runtime.block_on(run(cfg, client, zone, slot));
        });
    if started.is_err() {
        tracing::warn!("Could not start desk markets worker");
        return None;
    }
    Some(feed)
}

fn market_client(path: Option<&Path>) -> Option<Client> {
    let mut headers = HeaderMap::new();
    for (header, key) in [
        ("apca-api-key-id", "APCA_API_KEY_ID"),
        ("apca-api-secret-key", "APCA_API_SECRET_KEY"),
    ] {
        let mut v = HeaderValue::from_str(&resolve_optional_secret(key, path)?).ok()?;
        v.set_sensitive(true);
        headers.insert(header, v);
    }
    Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .ok()
}

// Never log an upstream URL, response body or request headers.
async fn get<T: DeserializeOwned>(request: RequestBuilder) -> Option<T> {
    let mut response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > 65536 {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

#[derive(Deserialize)]
struct TradingDay {
    date: String,
    open: String,
    close: String,
}

struct Hours {
    previous: Date,
    open: i64,
    close: i64,
    end: i64,
}
fn at(date: Date, time: Time, zone: &TimeZone) -> Option<i64> {
    Some(
        date.to_datetime(time)
            .to_zoned(zone.clone())
            .ok()?
            .timestamp()
            .as_second(),
    )
}

fn hours(days: &[TradingDay], today: Date, zone: &TimeZone) -> Option<Hours> {
    let day = days.iter().find(|d| d.date == today.to_string())?;
    let previous = days
        .iter()
        .filter_map(|d| d.date.parse::<Date>().ok())
        .filter(|d| *d < today)
        .max()?;
    let open = at(today, day.open.parse().ok()?, zone)?;
    let close = at(today, day.close.parse().ok()?, zone)?;
    let end = close + 4 * 3600;
    if close <= open {
        return None;
    }
    Some(Hours {
        previous,
        open,
        close,
        end,
    })
}

fn weekday(date: Date) -> bool {
    !matches!(date.weekday(), Weekday::Saturday | Weekday::Sunday)
}
fn boundary(now: &Zoned, h: i8) -> i64 {
    now.date()
        .at(h, 0, 0, 0)
        .to_zoned(now.time_zone().clone())
        .expect("daytime New York")
        .timestamp()
        .as_second()
}
fn next_pre(now: &Zoned) -> i64 {
    let mut day = now.date();
    if now.timestamp().as_second() >= boundary(now, 4) {
        day = day.tomorrow().expect("next date")
    }
    while !weekday(day) {
        day = day.tomorrow().expect("next date")
    }
    day.at(4, 0, 0, 0)
        .to_zoned(now.time_zone().clone())
        .expect("04:00 New York")
        .timestamp()
        .as_second()
}
fn calendar_needed(now: &Zoned) -> bool {
    weekday(now.date()) && (4..20).contains(&now.hour())
}

impl Hours {
    fn phase(&self, t: i64) -> Option<(&'static str, i64)> {
        if t < self.open {
            Some(("PRE", self.open))
        } else if t < self.close {
            Some(("LIVE", self.close))
        } else if t < self.end {
            Some(("AH", self.end))
        } else {
            None
        }
    }
}

#[derive(Deserialize)]
struct Trade {
    p: f64,
    t: String,
}
#[derive(Deserialize)]
struct Bar {
    c: f64,
    t: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    latest_trade: Option<Trade>,
    daily_bar: Option<Bar>,
    prev_daily_bar: Option<Bar>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Row {
    ticker: String,
    cents: i64,
    change_bp: i64,
}

fn quote(ticker: &str, s: &Snapshot, now: &Zoned, previous: Date) -> Option<(Row, i64)> {
    let trade = s.latest_trade.as_ref()?;
    let ts = trade.t.parse::<Timestamp>().ok()?;
    let age = now.timestamp().as_second() - ts.as_second();
    if !(-5..=180).contains(&age) || ts.to_zoned(now.time_zone().clone()).date() != now.date() {
        return None;
    }
    // Before the open dailyBar can still refer to the preceding session.
    let base = [s.daily_bar.as_ref(), s.prev_daily_bar.as_ref()]
        .into_iter()
        .flatten()
        .find(|b| {
            b.t.parse::<Timestamp>()
                .is_ok_and(|t| t.to_zoned(now.time_zone().clone()).date() == previous)
        })?
        .c;
    if !base.is_finite() || base <= 0.0 || !trade.p.is_finite() {
        return None;
    }
    let cents = (trade.p * 100.0).round() as i64;
    let change_bp = ((trade.p / base - 1.0) * 10000.0).round() as i64;
    if !(1..=9999999).contains(&cents) || !(-10000..=99999).contains(&change_bp) {
        return None;
    }
    Some((
        Row {
            ticker: ticker.to_owned(),
            cents,
            change_bp,
        },
        ts.as_second() + 181,
    ))
}

type Snapshots = HashMap<String, Snapshot>;
fn rows(
    names: &[String],
    data: &Snapshots,
    now: &Zoned,
    previous: Date,
) -> (Vec<Row>, Option<i64>) {
    let mut expires = None;
    let values = names
        .iter()
        .map(|ticker| {
            if let Some((row, until)) = data
                .get(ticker)
                .and_then(|s| quote(ticker, s, now, previous))
            {
                expires = Some(expires.map_or(until, |v: i64| v.min(until)));
                row
            } else {
                Row {
                    ticker: ticker.clone(),
                    cents: 0,
                    change_bp: 0,
                }
            }
        })
        .collect();
    (values, expires)
}

fn frame(session: &str, until: i64, rows: &[Row]) -> String {
    serde_json::json!({"type":"desk_markets","session":session,"until":until,"rows":rows})
        .to_string()
}

struct Desk {
    config: MarketsConfig,
    calendar: Option<(Date, Option<Hours>)>,
    last: Vec<Row>,
}

impl Desk {
    fn new(config: MarketsConfig) -> Self {
        let last = config
            .tickers
            .iter()
            .map(|s| Row {
                ticker: s.clone(),
                cents: 0,
                change_bp: 0,
            })
            .collect();
        Self {
            config,
            calendar: None,
            last,
        }
    }

    // One calendar lookup per weekday, including holidays. Never infer a
    // regular session from a missing, failed or malformed calendar response.
    async fn load_day(&mut self, now: &Zoned, calendar: RequestBuilder) {
        let today = now.date();
        if self.calendar.as_ref().is_some_and(|(day, _)| *day == today) {
            return;
        }
        let Ok(start) = today.checked_sub(jiff::Span::new().days(14)) else {
            return;
        };
        let req = calendar.query(&[("start", start.to_string()), ("end", today.to_string())]);
        let Some(days) = get::<Vec<TradingDay>>(req).await else {
            return;
        };
        if days.is_empty() || days.iter().any(|d| d.date.parse::<Date>().is_err()) {
            return;
        }
        let h = hours(&days, today, now.time_zone());
        if h.is_some() || days.iter().all(|d| d.date != today.to_string()) {
            self.calendar = Some((today, h));
        }
    }

    // Returns the small wire frame and the absolute time to poll again.
    async fn poll(
        &mut self,
        now: &Zoned,
        calendar: RequestBuilder,
        prices: RequestBuilder,
    ) -> (String, i64) {
        let t = now.timestamp().as_second();
        let next_open = next_pre(now);
        let closed = || (frame("CLOSED", next_open, &self.last), next_open);
        if !calendar_needed(now) {
            return closed();
        }
        self.load_day(now, calendar).await;
        let Some((_, day)) = self.calendar.as_ref().filter(|(d, _)| *d == now.date()) else {
            return (frame("STALE", t + 60, &self.last), t + 60);
        };
        let Some((previous, (phase, limit))) =
            day.as_ref().and_then(|h| Some((h.previous, h.phase(t)?)))
        else {
            return (frame("CLOSED", next_open, &self.last), next_open);
        };
        let next = (t + 60).min(limit);
        let req = prices.query(&[
            ("symbols", self.config.tickers.join(",")),
            ("feed", self.config.feed.clone()),
        ]);
        if let Some(data) = get::<Snapshots>(req).await {
            let (fresh, expiration) = rows(&self.config.tickers, &data, now, previous);
            if let Some(expiry) = expiration {
                self.last = fresh;
                return (
                    frame(phase, limit.min(t + 150).min(expiry), &self.last),
                    next,
                );
            }
        }
        (frame("STALE", next, &self.last), next)
    }
}

async fn run(cfg: MarketsConfig, client: Client, zone: TimeZone, slot: Weak<Slot>) {
    let mut desk = Desk::new(cfg);
    while slot.strong_count() > 0 {
        let now = Timestamp::now().to_zoned(zone.clone());
        let (frame, next) = desk
            .poll(
                &now,
                client.get("https://paper-api.alpaca.markets/v2/calendar"),
                client.get("https://data.alpaca.markets/v2/stocks/snapshots"),
            )
            .await;
        let Some(feed) = slot.upgrade() else { return };
        Feed(feed).publish(frame);
        // Off hours have no HTTP traffic. Periodically notice bridge shutdown.
        while slot.strong_count() > 0 {
            let delay = next - Timestamp::now().as_second();
            if delay <= 0 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(delay.min(60) as u64)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ny(s: &str) -> Zoned {
        s.parse::<Timestamp>()
            .unwrap()
            .to_zoned(TimeZone::get("America/New_York").unwrap())
    }

    #[test]
    fn off_by_default_and_invalid_settings_are_inert() {
        let mut cfg = MarketsConfig::default();
        assert!(valid(&cfg));
        assert!(spawn(&cfg, None).is_none());
        cfg.enabled = true;
        for bad in ["SPY", "../x", "abcdef", "", "AAA+", "AAAAAA"] {
            cfg.tickers[1] = bad.to_owned();
            assert!(spawn(&cfg, None).is_none());
        }
        cfg.tickers = vec!["A".into(), "B".into(), "C".into()];
        cfg.feed = "sip".into();
        assert!(valid(&cfg));
        cfg.feed = "invalid".into();
        assert!(!valid(&cfg));
    }

    #[test]
    fn weekends_dst_and_calendar_early_close() {
        let fri = ny("2026-03-07T01:00:00Z"); // Friday 20:00 EST
        let mon = ny("2026-03-09T08:00:00Z"); // Monday 04:00 EDT
        assert!(!calendar_needed(&fri));
        assert!(!calendar_needed(&ny("2026-03-08T18:00:00Z")));
        assert!(!calendar_needed(&ny("2026-03-09T07:59:59Z")));
        assert!(calendar_needed(&mon));
        assert_eq!(next_pre(&fri), mon.timestamp().as_second());
        let days:Vec<TradingDay>=serde_json::from_str(r#"[{"date":"2026-11-25","open":"09:30","close":"16:00"},{"date":"2026-11-27","open":"09:30","close":"13:00"}]"#).unwrap();
        let t = ny("2026-11-27T14:30:00Z");
        let zone = t.time_zone();
        assert!(hours(&days, t.date().yesterday().unwrap(), zone).is_none());
        let h = hours(&days, t.date(), zone).unwrap();
        let open = t.timestamp().as_second();
        assert_eq!(h.previous.to_string(), "2026-11-25");
        assert_eq!(h.phase(open - 1), Some(("PRE", open)));
        assert_eq!(h.phase(open), Some(("LIVE", open + 12600)));
        assert_eq!(h.phase(open + 12600), Some(("AH", open + 27000)));
        assert_eq!(h.phase(open + 27000), None);
    }

    #[test]
    fn snapshot_uses_correct_previous_session_and_expires_without_false_zeroes() {
        let now = ny("2026-12-14T16:00:00Z");
        let data:Snapshots=serde_json::from_str(r#"{
            "SPY":{"latestTrade":{"p":101.25,"t":"2026-12-14T15:59:50.010101101Z"},"dailyBar":{"c":101,"t":"2026-12-14T05:00:00Z"},"prevDailyBar":{"c":100,"t":"2026-12-11T05:00:00Z"}},
            "QQQ":{"latestTrade":{"p":199,"t":"2026-12-14T15:59:59Z"},"dailyBar":{"c":200,"t":"2026-12-11T05:00:00Z"}},
            "SMH":{"latestTrade":{"p":15,"t":"2026-12-14T15:56:59Z"},"prevDailyBar":{"c":10,"t":"2026-12-11T05:00:00Z"}}
        }"#).unwrap();
        let names = MarketsConfig::default().tickers;
        let (values, expiry) = rows(&names, &data, &now, "2026-12-11".parse().unwrap());
        assert_eq!(expiry, Some(now.timestamp().as_second() + 171));
        assert_eq!(values[0].cents, 10125);
        assert_eq!(values[0].change_bp, 125);
        assert_eq!(values[1].change_bp, -50);
        assert_eq!(values[2].cents, 0);
        assert!(
            rows(&names, &data, &now, "2026-12-10".parse().unwrap())
                .1
                .is_none()
        );
        let payload = frame("LIVE", expiry.unwrap(), &values);
        assert!(payload.len() <= 512);
        let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(json["type"], "desk_markets");
        assert_eq!(json["rows"][1]["ticker"], "QQQ");
        assert_eq!(json["rows"][1]["change_bp"], -50);
        assert_eq!(json.as_object().unwrap().len(), 4);
    }

    #[test]
    fn feed_skips_contention_and_coalesces() {
        let feed = Feed::default();
        let held = feed.0.lock().unwrap();
        assert!(feed.newer_than(None).is_none());
        drop(held);
        feed.publish("first".into());
        feed.publish("new".into());
        feed.publish("x".repeat(513));
        let last = feed.newer_than(None).unwrap();
        assert_eq!(last.as_ref(), "new");
        assert!(feed.newer_than(Some(&last)).is_none());
    }

    #[tokio::test]
    async fn polls_one_batch_per_minute_keeps_last_on_outage_and_sleeps_after_close() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let cal = || client.get(format!("http://{addr}/calendar"));
        let prices = || client.get(format!("http://{addr}/prices"));
        let provider = tokio::spawn(async move {
            for (target, status, body) in [
                (
                    "/calendar?start=2026-11-30&end=2026-12-14",
                    "200 OK",
                    r#"[{"date":"2026-12-11","open":"09:30","close":"16:00"},{"date":"2026-12-14","open":"09:30","close":"16:00"}]"#,
                ),
                (
                    "/prices?symbols=SPY%2CQQQ%2CSMH&feed=iex",
                    "200 OK",
                    r#"{"SPY":{"latestTrade":{"p":99.25,"t":"2026-12-14T16:00:00Z"},"prevDailyBar":{"c":100,"t":"2026-12-11T05:00:00Z"}}}"#,
                ),
                (
                    "/prices?symbols=SPY%2CQQQ%2CSMH&feed=iex",
                    "503 Unavailable",
                    "{}",
                ),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut req = vec![];
                while !req.ends_with(b"\r\n\r\n") {
                    req.push(stream.read_u8().await.unwrap());
                }
                assert!(
                    String::from_utf8(req)
                        .unwrap()
                        .starts_with(&format!("GET {target} "))
                );
                stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            }
            listener
        });
        let mut desk = Desk::new(MarketsConfig::default());
        let now = ny("2026-12-14T16:00:00Z");
        let (live, next) = desk.poll(&now, cal(), prices()).await;
        assert_eq!(next, now.timestamp().as_second() + 60);
        assert!(live.contains("\"LIVE\"") && live.contains("\"cents\":9925"));
        let (stale, _) = desk
            .poll(&ny("2026-12-14T16:01:00Z"), cal(), prices())
            .await;
        assert!(stale.contains("\"STALE\"") && stale.contains("\"cents\":9925"));
        let listener = provider.await.unwrap();
        let night = ny("2026-12-15T01:00:00Z");
        let (closed, next) = desk.poll(&night, cal(), prices()).await;
        assert!(closed.contains("\"CLOSED\""));
        assert_eq!(next, ny("2026-12-15T09:00:00Z").timestamp().as_second());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
    }
}
