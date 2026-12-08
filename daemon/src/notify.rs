//! Discord webhook delivery with the local alarm as failover.
use std::{
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::json;
use tokio::{
    sync::mpsc::{UnboundedReceiver, unbounded_channel},
    time::sleep,
};
use tracing::warn;

use crate::config::Notify;

#[derive(Debug, Clone)]
pub struct Alert {
    /// WARNING, CRITICAL, HEALTH, RECOVERED, FOUND (a task found what it looked for) or DONE
    pub level: &'static str,
    pub title: String,
    pub fields: Vec<(&'static str, String)>,
    /// Post it this many times (1 = once).
    pub repeat: u32,
}

type Alarm = Arc<Mutex<Option<Child>>>;

pub async fn run(mut rx: UnboundedReceiver<Alert>, cfg: Notify) {
    let url = std::env::var("TAZZY_WEBHOOK")
        .unwrap_or_else(|_| cfg.discord_webhook.clone());
    let alarm: Alarm = Default::default();
    // Posting has a queue of its own: a webhook that is slow or down must never hold up the alarm.
    let (to_post, posts) = unbounded_channel::<Alert>();
    tokio::spawn(post_all(posts, url.clone(), cfg.clone(), alarm.clone()));
    while let Some(a) = rx.recv().await {
        warn!("{}: {} {:?}", a.level, a.title, a.fields);
        if a.level == "CRITICAL" {
            sound(&cfg.alarm_cmd, &alarm);
        }
        if !url.is_empty() {
            let _ = to_post.send(a);
        }
    }
}

async fn post_all(mut posts: UnboundedReceiver<Alert>, url: String, cfg: Notify, alarm: Alarm) {
    let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().expect("http client");
    while let Some(a) = posts.recv().await {
        // An alert Discord did not take would otherwise be silent; critical ones have sounded already.
        if !post(&http, &url, &a, &cfg.mention, 1).await && a.level != "CRITICAL" {
            sound(&cfg.alarm_cmd, &alarm);
        }
        // The repeats go out on their own, so they never hold up the next alert.
        if a.repeat > 1 {
            let (http, url, mention, gap) = (http.clone(), url.clone(), cfg.mention.clone(), Duration::from_secs_f64(cfg.repeat_gap_secs));
            tokio::spawn(async move {
                for nth in 2..=a.repeat {
                    sleep(gap).await;
                    post(&http, &url, &a, &mention, nth).await;
                }
            });
        }
    }
}

/// Discord refuses a message with an over-long title or field; cut it rather than lose the alert.
fn fit(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    text.chars().take(limit - 1).chain(['…']).collect()
}

fn body(a: &Alert, mention: &str, nth: u32) -> serde_json::Value {
    let color = match a.level {
        "CRITICAL" => 0xE74C3C,
        "WARNING" => 0xF1C40F,
        "HEALTH" => 0xE67E22,
        _ => 0x2ECC71,
    };
    let fields: Vec<_> = a
        .fields
        .iter()
        .take(25)
        .map(|(k, v)| json!({"name": k, "value": if v.is_empty() { "-".to_string() } else { fit(v, 1024) }, "inline": true}))
        .collect();
    // The count goes after the cut, so "2/3" is never what gets cut off.
    let count = if a.repeat > 1 { format!(" · {nth}/{}", a.repeat) } else { String::new() };
    let title = fit(&format!("{}: {}", a.level, a.title), 256 - count.chars().count()) + &count;
    let mut body = json!({"embeds": [{"title": title, "color": color, "fields": fields}]});
    // A find is what the operator waits for, so it pings too (without the local alarm).
    if matches!(a.level, "CRITICAL" | "FOUND") && !mention.is_empty() {
        body["content"] = json!(fit(mention, 2000));
    }
    body
}

async fn post(http: &reqwest::Client, url: &str, a: &Alert, mention: &str, nth: u32) -> bool {
    let body = body(a, mention, nth);
    // Being told to slow down is not a failure: wait as asked, for up to a minute in all.
    let (mut tries, give_up) = (0, Instant::now() + Duration::from_secs(60));
    while tries < 3 && Instant::now() < give_up {
        // Errors are logged without the URL: it is the secret.
        let wait = match http.post(url).json(&body).send().await {
            Ok(r) if r.status().is_success() => return true,
            Ok(r) if r.status().as_u16() == 429 => r.json::<serde_json::Value>().await.ok().and_then(|v| v["retry_after"].as_f64()).unwrap_or(1.0).clamp(0.2, 10.0),
            Ok(r) => {
                warn!("webhook answered {}", r.status());
                tries += 1;
                2.0
            }
            Err(e) => {
                warn!("webhook failed: {}", e.without_url());
                tries += 1;
                2.0
            }
        };
        sleep(Duration::from_secs_f64(wait)).await;
    }
    false
}

fn sound(cmd: &[String], running: &Alarm) {
    let Some((program, args)) = cmd.split_first() else { return };
    let mut running = running.lock().unwrap();
    if let Some(child) = running.as_mut()
        && matches!(child.try_wait(), Ok(None))
    {
        return;
    }
    *running = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| warn!("alarm command failed: {e}"))
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_cut_to_what_discord_accepts() {
        let a = Alert { level: "HEALTH", title: "x".repeat(400), fields: vec![("reason", "y".repeat(3000)), ("empty", String::new())], repeat: 3 };
        let b = body(&a, "", 2);
        let title = b["embeds"][0]["title"].as_str().unwrap();
        assert_eq!(title.chars().count(), 256);
        assert!(title.starts_with("HEALTH: xxx") && title.ends_with("… · 2/3"));
        assert_eq!(b["embeds"][0]["fields"][0]["value"].as_str().unwrap().chars().count(), 1024);
        assert_eq!(b["embeds"][0]["fields"][1]["value"], "-");
        assert!(b.get("content").is_none());
        // a short one is left alone, and a critical one carries the mention
        let f = body(&Alert { level: "FOUND", title: "allay near alt-01".into(), fields: vec![], repeat: 1 }, "<@1>", 1);
        assert_eq!(f["content"], "<@1>");
        let d = body(&Alert { level: "DONE", title: "task ended".into(), fields: vec![], repeat: 1 }, "<@1>", 1);
        assert!(d.get("content").is_none());
        let c = body(&Alert { level: "CRITICAL", title: "Steve near alt-01".into(), fields: vec![], repeat: 1 }, "<@1>", 1);
        assert_eq!(c["embeds"][0]["title"], "CRITICAL: Steve near alt-01");
        assert_eq!(c["content"], "<@1>");
    }
}
