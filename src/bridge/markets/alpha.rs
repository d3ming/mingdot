//! Run only the local research quote reader, in its own environment. None
//! of the bridge's credentials or the provider's credentials cross the pipe.
use super::{Feed, MarketsConfig, Row, Slot, Timestamp, Weak};
use serde::Deserialize;
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

#[derive(Deserialize)]
struct Price {
    #[serde(flatten)]
    row: Row,
    at: i64,
}

#[derive(Deserialize)]
struct Snapshot {
    session: String,
    #[serde(default)]
    rows: Vec<Price>,
    next_open: Option<i64>,
}

async fn read(tickers: &[String]) -> Option<Snapshot> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    if !home.is_absolute() {
        return None;
    }
    let root = home.join("projects/alpha");
    let mut child = Command::new(root.join(".venv/bin/python"))
        .current_dir(&root)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("OPENBLAS_NUM_THREADS", "1")
        .args(["-IB", "-c", include_str!("alpha.py")])
        .args(tickers)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()?
        .take(2049)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() > 2048 || !child.wait().await.ok()?.success() {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

struct Board {
    rows: Vec<Row>,
    as_of: i64,
}

impl Board {
    fn tick(&mut self, input: Option<Snapshot>, now: i64) -> (String, i64) {
        let mut phase = "STALE";
        let mut next = now + 60;
        let mut until = next;
        if let Some(s) = &input {
            if s.session == "CLOSED" {
                if let Some(open) = s.next_open.filter(|t| *t > now && *t <= now + 14 * 86400) {
                    phase = "CLOSED";
                    next = open;
                    until = open;
                }
            } else if matches!(s.session.as_str(), "LIVE" | "AH" | "PRE" | "STALE")
                && s.rows.len() == 3
                && s.rows.iter().zip(&self.rows).all(|(q, r)| {
                    q.row.ticker == r.ticker
                        && (1..=9999999).contains(&q.row.cents)
                        && (-10000..=99999).contains(&q.row.change_bp)
                        && q.at <= now + 15
                        && q.at >= now - 4 * 86400
                })
            {
                let oldest = s.rows.iter().map(|q| q.at).min().unwrap_or(0);
                if oldest >= self.as_of {
                    self.rows = s.rows.iter().map(|q| q.row.clone()).collect();
                    self.as_of = oldest;
                    if oldest + 180 > now {
                        phase = &s.session;
                        until = (now + 150).min(oldest + 180);
                    }
                }
            }
        }
        let mut data = serde_json::json!({"type":"desk_markets","session":phase,"until":until,"rows":self.rows});
        if self.as_of > 0 {
            data["feed"] = "FMP".into();
            data["as_of"] = self.as_of.into();
        }
        tracing::info!(phase, as_of = self.as_of, "Desk FMP poll");
        (data.to_string(), next)
    }
}

pub(super) async fn run(cfg: MarketsConfig, slot: Weak<Slot>) {
    let mut board = Board {
        rows: super::Desk::new(cfg.clone()).last,
        as_of: 0,
    };
    while slot.strong_count() > 0 {
        let start = Timestamp::now().as_second();
        let input = timeout(Duration::from_secs(24), read(&cfg.tickers))
            .await
            .ok()
            .flatten();
        let now = Timestamp::now().as_second();
        let (message, next) = board.tick(input, now);
        let Some(feed) = slot.upgrade() else { return };
        Feed(feed).publish(message);
        let deadline = if next == now + 60 { start + 60 } else { next };
        while slot.strong_count() > 0 {
            let seconds = deadline - Timestamp::now().as_second();
            if seconds <= 0 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(seconds.min(60) as u64)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quote_only_labels_fail_stale_and_sleep_closed() {
        let mut board = Board {
            rows: super::super::Desk::new(MarketsConfig::default()).last,
            as_of: 0,
        };
        let ts = 1_800_000_000;
        let good = || Snapshot {
            session: "AH".to_owned(),
            next_open: None,
            rows: ["SPY", "QQQ", "SMH"]
                .into_iter()
                .enumerate()
                .map(|(i, ticker)| Price {
                    row: Row {
                        ticker: ticker.into(),
                        cents: 21300,
                        change_bp: -25,
                    },
                    at: ts - i as i64,
                })
                .collect(),
        };
        let (wire, next) = board.tick(Some(good()), ts);
        assert_eq!(next, ts + 60);
        assert!(wire.len() <= 512);
        let s: serde_json::Value = serde_json::from_str(&wire).unwrap();
        assert_eq!(s["session"], "AH");
        assert_eq!(s["feed"], "FMP");
        assert_eq!(s["as_of"], ts - 2);
        assert_eq!(s["until"], ts + 150);
        assert!(board.tick(None, ts + 60).0.contains("STALE"));
        assert!(board.tick(Some(good()), ts + 181).0.contains("STALE"));
        let mut wrong = good();
        wrong.rows.swap(1, 2);
        assert!(board.tick(Some(wrong), ts + 1).0.contains("STALE"));
        let mut future = good();
        future.rows[1].at = ts + 300;
        assert!(board.tick(Some(future), ts + 1).0.contains("STALE"));
        let (closed, sleep) = board.tick(
            Some(Snapshot {
                session: "CLOSED".into(),
                rows: vec![],
                next_open: Some(ts + 86400),
            }),
            ts + 300,
        );
        assert!(closed.contains("CLOSED") && closed.contains("21300"));
        assert_eq!(sleep, ts + 86400);
    }
}
