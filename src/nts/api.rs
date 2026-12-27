//! NTS live schedule: polls /api/v2/live and keeps "what is on now" per channel.
//! Shows change on hour boundaries; we re-read shortly after the current
//! show's end_timestamp and otherwise every `schedule_poll_seconds`.
//! Readers check a per-channel revision counter (one atomic load) and only
//! copy the strings when it changed.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::log;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NowPlaying {
    pub show: String,
    pub location: String,
}

pub struct Schedule {
    channels: [Mutex<NowPlaying>; 2],
    /// 0 until the first answer; bumps whenever a channel's show changes.
    revisions: [AtomicU32; 2],
    pub stop: AtomicBool,
}

impl Schedule {
    pub fn revision(&self, channel: u8) -> u32 {
        self.revisions[(channel.clamp(1, 2) - 1) as usize].load(Ordering::Relaxed)
    }

    pub fn now(&self, channel: u8) -> NowPlaying {
        let idx = (channel.clamp(1, 2) - 1) as usize;
        self.channels[idx].lock().map(|g| g.clone()).unwrap_or_default()
    }
}

#[derive(Deserialize)]
struct LiveResponse {
    results: Vec<ChannelEntry>,
}

#[derive(Deserialize)]
struct ChannelEntry {
    channel_name: String,
    now: Option<Slot>,
}

#[derive(Deserialize)]
struct Slot {
    broadcast_title: Option<String>,
    end_timestamp: Option<String>,
    embeds: Option<Embeds>,
}

#[derive(Deserialize)]
struct Embeds {
    details: Option<Details>,
}

#[derive(Deserialize)]
struct Details {
    name: Option<String>,
    location_long: Option<String>,
    location_short: Option<String>,
}

pub fn start(api_url: String, poll_seconds: u64) -> Arc<Schedule> {
    let schedule = Arc::new(Schedule {
        channels: [Mutex::new(NowPlaying::default()), Mutex::new(NowPlaying::default())],
        revisions: [AtomicU32::new(0), AtomicU32::new(0)],
        stop: AtomicBool::new(false),
    });
    let s2 = schedule.clone();
    let _ = std::thread::Builder::new().name("nts-schedule".into()).spawn(move || run(&api_url, poll_seconds, s2));
    schedule
}

fn run(api_url: &str, poll_seconds: u64, schedule: Arc<Schedule>) {
    crate::win::lower_thread_priority();
    let agent = ureq::Agent::config_builder()
        .tls_config(ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build())
        .timeout_global(Some(Duration::from_secs(20)))
        .user_agent(concat!("nts_radio-gta6/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent();
    let mut next_poll = Instant::now();
    let mut etag: Option<String> = None;
    let mut soonest_end: Option<u64> = None;
    let mut failures = 0u32;
    while !schedule.stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now < next_poll {
            std::thread::sleep((next_poll - now).min(Duration::from_secs(1)));
            continue;
        }
        match fetch(&agent, api_url, etag.as_deref()) {
            Ok(fetched) => {
                failures = 0;
                if let Fetched::Body(text, new_etag) = fetched {
                    etag = new_etag;
                    match serde_json::from_str::<LiveResponse>(&text) {
                        Ok(live) => soonest_end = apply(&schedule, live),
                        Err(e) => log::warn(&format!("NTS schedule JSON: {e}")),
                    }
                }
                let now_unix = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                next_poll = Instant::now() + Duration::from_secs(next_wait(soonest_end, now_unix, poll_seconds));
            }
            Err(e) => {
                failures += 1;
                if failures <= 3 || failures % 20 == 0 {
                    log::warn(&format!("NTS schedule: {e}"));
                }
                next_poll = Instant::now() + Duration::from_secs((15 * failures as u64).min(120));
            }
        }
    }
}

/// Stores what is on now; returns when the soonest current show ends (unix seconds).
fn apply(schedule: &Schedule, live: LiveResponse) -> Option<u64> {
    let mut soonest_end: Option<u64> = None;
    for entry in live.results {
        let idx = match entry.channel_name.trim() {
            "1" => 0,
            "2" => 1,
            _ => continue,
        };
        let (np, ends_at) = from_slot(entry.now.as_ref());
        if let Some(end) = ends_at {
            soonest_end = Some(soonest_end.map_or(end, |s| s.min(end)));
        }
        let Ok(mut current) = schedule.channels[idx].lock() else { continue };
        if *current != np || schedule.revisions[idx].load(Ordering::Relaxed) == 0 {
            log::info(&format!("NTS {}: now \"{}\" ({})", idx + 1, np.show, np.location));
            *current = np;
            schedule.revisions[idx].fetch_add(1, Ordering::Relaxed);
        }
    }
    soonest_end
}

/// Seconds until the next read: 20 s after the soonest show end (the answer is
/// cached upstream for a moment), every minute while a show is past its end
/// and the new one has not appeared yet, otherwise every `poll_seconds`.
fn next_wait(soonest_end: Option<u64>, now_unix: u64, poll_seconds: u64) -> u64 {
    let regular = poll_seconds.max(60);
    let wait = match soonest_end {
        Some(end) if end + 20 > now_unix => (end + 20 - now_unix).min(regular),
        Some(_) => 60,
        None => regular,
    };
    wait.max(15)
}

enum Fetched {
    NotModified,
    Body(String, Option<String>),
}

fn fetch(agent: &ureq::Agent, url: &str, etag: Option<&str>) -> Result<Fetched, String> {
    let mut req = agent.get(url).header("Accept", "application/json");
    if let Some(tag) = etag {
        req = req.header("If-None-Match", tag);
    }
    let response = req.call().map_err(|e| e.to_string())?;
    if response.status().as_u16() == 304 {
        return Ok(Fetched::NotModified);
    }
    let new_etag = response.headers().get("etag").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
    let text = response.into_body().read_to_string().map_err(|e| e.to_string())?;
    Ok(Fetched::Body(text, new_etag))
}

pub fn parse_rfc3339_utc(ts: &str) -> Option<u64> {
    // "2026-12-18T02:00:00Z" (NTS always sends whole seconds, UTC)
    if ts.len() < 19 || !ts.is_char_boundary(19) {
        return None;
    }
    let num = |s: &str| s.parse::<u64>().ok();
    let y = num(&ts[0..4])?;
    let mo = num(&ts[5..7])?;
    let d = num(&ts[8..10])?;
    let h = num(&ts[11..13])?;
    let mi = num(&ts[14..16])?;
    let s = num(&ts[17..19])?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    // days from civil (Howard Hinnant)
    let (y2, m2) = if mo <= 2 { (y as i64 - 1, mo as i64 + 9) } else { (y as i64, mo as i64 - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((days * 86400 + h as i64 * 3600 + mi as i64 * 60 + s as i64) as u64)
}

/// What a slot says is on, and when it ends (unix seconds).
fn from_slot(slot: Option<&Slot>) -> (NowPlaying, Option<u64>) {
    let Some(slot) = slot else {
        return (NowPlaying { show: "NTS".into(), location: String::new() }, None);
    };
    let details = slot.embeds.as_ref().and_then(|e| e.details.as_ref());
    let title = details
        .and_then(|d| d.name.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| slot.broadcast_title.clone())
        .unwrap_or_else(|| "NTS".into());
    let location = details
        .and_then(|d| d.location_long.clone().filter(|s| !s.trim().is_empty()).or_else(|| d.location_short.clone()))
        .map(|s| tidy(&s))
        .unwrap_or_default();
    (NowPlaying { show: tidy(&title), location }, slot.end_timestamp.as_deref().and_then(parse_rfc3339_utc))
}

fn tidy(s: &str) -> String {
    let mut t = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.len() > 60 {
        let mut cut = 57;
        while !t.is_char_boundary(cut) {
            cut -= 1;
        }
        t.truncate(cut);
        t.push_str("...");
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_json_shape() {
        let text = r#"{"results":[{"channel_name":"1","now":{"broadcast_title":"AN1MA W/ MOLINARO (R) ","start_timestamp":"2026-12-18T02:00:00Z","end_timestamp":"2026-12-18T03:00:00Z","embeds":{"details":{"status":"pending","name":"An1ma W/ MOLINARO","location_long":"Indonesia","genres":[{"id":"x","value":"Ambient"}],"media":{"picture_medium":"https://media.ntslive.co.uk/x.jpg"}}}}},{"channel_name":"2","now":{"broadcast_title":"Rap Vacation w/ KLUSE","end_timestamp":"2026-12-18T04:00:00Z","embeds":{"details":{"name":"Rap Vacation w/ KLUSE","location_long":"Los Angeles","location_short":"LA"}}}}],"links":[]}"#;
        let live: LiveResponse = serde_json::from_str(text).unwrap();
        let (np, ends) = from_slot(live.results[0].now.as_ref());
        assert_eq!(np.show, "An1ma W/ MOLINARO");
        assert_eq!(np.location, "Indonesia");
        assert_eq!(ends, Some(1797562800));
        let (np2, _) = from_slot(live.results[1].now.as_ref());
        assert_eq!(np2.location, "Los Angeles");
    }

    #[test]
    fn a_missing_slot_still_names_the_station() {
        let (np, ends) = from_slot(None);
        assert_eq!(np.show, "NTS");
        assert_eq!(ends, None);
    }

    #[test]
    fn a_changed_show_bumps_the_revision_once() {
        let schedule = Schedule {
            channels: [Mutex::new(NowPlaying::default()), Mutex::new(NowPlaying::default())],
            revisions: [AtomicU32::new(0), AtomicU32::new(0)],
            stop: AtomicBool::new(false),
        };
        let text = r#"{"results":[{"channel_name":"1","now":{"broadcast_title":"A","end_timestamp":"2026-12-18T03:00:00Z"}},{"channel_name":"2","now":{"broadcast_title":"B","end_timestamp":"2026-12-18T04:00:00Z"}}]}"#;
        let soonest = apply(&schedule, serde_json::from_str(text).unwrap());
        assert_eq!(soonest, Some(1797562800));
        assert_eq!((schedule.revision(1), schedule.revision(2)), (1, 1));
        assert_eq!(schedule.now(2).show, "B");
        // The same answer again changes nothing.
        apply(&schedule, serde_json::from_str(text).unwrap());
        assert_eq!((schedule.revision(1), schedule.revision(2)), (1, 1));
        let next = text.replace("\"A\"", "\"C\"");
        apply(&schedule, serde_json::from_str(&next).unwrap());
        assert_eq!((schedule.revision(1), schedule.revision(2)), (2, 1));
        assert_eq!(schedule.now(1).show, "C");
    }

    #[test]
    fn polls_right_after_a_show_ends_and_rarely_otherwise() {
        assert_eq!(next_wait(Some(1000), 400, 300), 300, "far from the end: the regular cadence");
        assert_eq!(next_wait(Some(1000), 900, 300), 120, "20 s after the end");
        assert_eq!(next_wait(Some(1000), 1015, 300), 15, "never tighter than 15 s");
        assert_eq!(next_wait(Some(1000), 1100, 300), 60, "past the end, new show not listed yet");
        assert_eq!(next_wait(None, 1100, 300), 300);
        assert_eq!(next_wait(None, 1100, 5), 60, "a tiny poll setting is raised to a minute");
    }

    #[test]
    fn rfc3339() {
        assert_eq!(parse_rfc3339_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_utc("2000-03-01T00:00:00Z"), Some(951868800));
        assert_eq!(parse_rfc3339_utc("garbage"), None);
    }
}
