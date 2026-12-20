//! Optional news, in its own window (no AI, no telemetry).
//!
//! OFF by default: nothing here runs and no request is made until it is switched on in Settings. When on, a
//! low-priority thread reads the public pages of the chosen sources (Telegram channels through their public web
//! preview, RSS / Atom feeds) on a timer and keeps the newest posts. Nothing is sent anywhere, there is no account,
//! and nothing here touches the alert thread, its socket or its sound.
//!
//! "Hot" is a plain rule, not a model: a post must name a war / Israel keyword (or one of the operator's own boost
//! words), and posts are ordered newest half-hour first, then by how many keywords they match, how recent they are
//! and how many views they drew. Mute words hide posts.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Telegram,
    Rss,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    /// A Telegram channel handle, or a feed URL.
    pub locator: String,
    pub enabled: bool,
}

/// The default news sources.
pub fn default_sources() -> Vec<Source> {
    let s = |id: &str, name: &str, kind: Kind, locator: &str| Source { id: id.into(), name: name.into(), kind, locator: locator.into(), enabled: true };
    vec![
        s("src-defenderdome", "DefenderDome", Kind::Telegram, "DefenderDome"),
        s("src-red-alert-il", "Red Alert IL", Kind::Telegram, "red_alert_il"),
        s("src-mako-mil", "Mako \u{b7} \u{5e6}\u{5d1}\u{5d0}/\u{5d1}\u{5d9}\u{5d8}\u{5d7}\u{5d5}\u{5df}", Kind::Rss, "https://rcs.mako.co.il/rss/news-military.xml"),
        s("src-mako-israel", "Mako \u{b7} \u{5d7}\u{5d3}\u{5e9}\u{5d5}\u{5ea} \u{5d1}\u{5d0}\u{5e8}\u{5e5}", Kind::Rss, "https://rcs.mako.co.il/rss/news-israel.xml"),
        s("src-toi", "Times of Israel", Kind::Rss, "https://www.timesofisrael.com/feed/"),
    ]
}

/// What the operator typed into "add a source": a feed URL, a t.me link, or a bare channel handle.
pub fn source_from_input(input: &str) -> Option<Source> {
    let t = input.trim();
    if t.is_empty() {
        return None;
    }
    let tg = |handle: &str| {
        let h: String = handle.trim_matches(['/', '@', ' ']).split(['/', '?']).next().unwrap_or("").to_string();
        (h.len() >= 3 && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).then(|| Source { id: format!("src-tg-{}", h.to_lowercase()), name: h.clone(), kind: Kind::Telegram, locator: h, enabled: true })
    };
    for prefix in ["https://t.me/s/", "http://t.me/s/", "https://t.me/", "http://t.me/", "t.me/s/", "t.me/"] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return tg(rest);
        }
    }
    if t.starts_with("https://") || t.starts_with("http://") {
        let host = t.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("").trim_start_matches("www.").to_string();
        if host.is_empty() || !host.contains('.') {
            return None;
        }
        let mut h: u64 = 1469598103934665603;
        for b in t.bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(1099511628211);
        }
        return Some(Source { id: format!("src-rss-{h:x}"), name: host, kind: Kind::Rss, locator: t.to_string(), enabled: true });
    }
    tg(t)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub source_id: String,
    pub source_name: String,
    pub text: String,
    pub link: String,
    pub published_ms: Option<i64>,
    pub views: u64,
}

// ------------------------------------------------------------------ parsing

/// Text between `open` and `close` after `from` (the first pair), with where it ended.
fn between<'a>(hay: &'a str, from: usize, open: &str, close: &str) -> Option<(&'a str, usize)> {
    let a = hay.get(from..)?.find(open)? + from + open.len();
    let b = hay.get(a..)?.find(close)? + a;
    Some((&hay[a..b], b + close.len()))
}

/// Tags out, entities decoded, `<br>` and block ends as line breaks, blank runs squeezed.
pub fn plain_text(html: &str) -> String {
    let mut s = html.replace("<![CDATA[", "").replace("]]>", "");
    for br in ["<br>", "<br/>", "<br />", "</p>", "</div>", "</li>"] {
        s = s.replace(br, "\n");
    }
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let out = decode_entities(&out);
    let lines: Vec<&str> = out.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines.join("\n")
}

fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let end = tail.find(';').filter(|e| *e <= 10);
        let decoded = end.and_then(|e| {
            let name = &tail[1..e];
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                _ => name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")).and_then(|h| u32::from_str_radix(h, 16).ok()).or_else(|| name.strip_prefix('#').and_then(|d| d.parse().ok())).and_then(char::from_u32),
            };
            c.map(|c| (c, e + 1))
        });
        match decoded {
            Some((c, used)) => {
                out.push(c);
                rest = &tail[used..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Lines that are a channel's own promotion (a bare link, "join the channel", "share on WhatsApp") are dropped.
const PROMO: &[&str] = &["שתף", "לווטסאפ", "לפני כולם", "הצטרפו", "הצטרף", "לערוץ", "share", "whatsapp", "subscribe", "join", "follow us", "channel link"];

pub fn strip_promo(text: &str) -> String {
    text.lines()
        .filter(|line| {
            let l = line.to_lowercase();
            !(l.contains("http://") || l.contains("https://") || l.contains("t.me/") || PROMO.iter().any(|m| l.contains(m)))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// "12.3K" / "1.2M" / "845" views.
fn parse_views(s: &str) -> u64 {
    let t = s.trim().to_uppercase();
    let (num, mul) = match t.chars().last() {
        Some('K') => (&t[..t.len() - 1], 1_000.0),
        Some('M') => (&t[..t.len() - 1], 1_000_000.0),
        _ => (t.as_str(), 1.0),
    };
    num.trim().parse::<f64>().map(|v| (v * mul) as u64).unwrap_or(0)
}

/// The posts of a Telegram channel's public preview page (`t.me/s/<handle>`).
pub fn parse_telegram(html: &str, source: &Source) -> Vec<Item> {
    let mut out = Vec::new();
    let marks: Vec<usize> = html.match_indices("data-post=\"").map(|(i, _)| i).collect();
    for (k, &start) in marks.iter().enumerate() {
        let end = marks.get(k + 1).copied().unwrap_or(html.len());
        let chunk = &html[start..end];
        let Some((post_id, _)) = between(chunk, 0, "data-post=\"", "\"") else { continue };
        // the text block: from its opening tag to the footer that follows every message
        let text = chunk
            .find("tgme_widget_message_text")
            .and_then(|i| {
                let body_start = chunk[i..].find('>')? + i + 1;
                let body_end = chunk[body_start..].find("tgme_widget_message_footer").or_else(|| chunk[body_start..].find("tgme_widget_message_info")).map(|e| e + body_start).unwrap_or(chunk.len());
                Some(strip_promo(&plain_text(&chunk[body_start..body_end])))
            })
            .unwrap_or_default();
        let media = chunk.contains("tgme_widget_message_photo_wrap") || chunk.contains("tgme_widget_message_video");
        if text.is_empty() && !media {
            continue; // a service row (a join, a pin)
        }
        let published_ms = between(chunk, 0, "datetime=\"", "\"").and_then(|(d, _)| chrono::DateTime::parse_from_rfc3339(d).ok()).map(|t| t.timestamp_millis());
        let views = between(chunk, 0, "tgme_widget_message_views\">", "<").map(|(v, _)| parse_views(v)).unwrap_or(0);
        out.push(Item { id: format!("{}:{post_id}", source.id), source_id: source.id.clone(), source_name: source.name.clone(), text, link: format!("https://t.me/{post_id}"), published_ms, views });
    }
    out
}

/// The entries of an RSS (`<item>`) or Atom (`<entry>`) feed.
pub fn parse_feed(xml: &str, source: &Source) -> Vec<Item> {
    let mut out = Vec::new();
    for (open, close) in [("<item", "</item>"), ("<entry", "</entry>")] {
        let mut at = 0;
        while let Some((body, next)) = between(xml, at, open, close) {
            at = next;
            let field = |tag: &str| between(body, 0, &format!("<{tag}"), &format!("</{tag}>")).map(|(v, _)| v.split_once('>').map(|x| x.1).unwrap_or(v)).map(plain_text).unwrap_or_default();
            let title = field("title");
            // a description is often HTML escaped inside the XML: unescape, then take the tags out
            let mut summary = plain_text(&field("description"));
            if summary.is_empty() {
                summary = plain_text(&field("summary"));
            }
            let mut link = field("link");
            if link.is_empty() {
                link = between(body, 0, "<link", ">").and_then(|(attrs, _)| between(attrs, 0, "href=\"", "\"")).map(|(h, _)| h.to_string()).unwrap_or_default();
            }
            let date = [field("pubDate"), field("published"), field("updated"), field("dc:date")].into_iter().find(|d| !d.is_empty()).unwrap_or_default();
            let published_ms = chrono::DateTime::parse_from_rfc2822(&date).or_else(|_| chrono::DateTime::parse_from_rfc3339(&date)).ok().map(|t| t.timestamp_millis());
            let text = if summary.is_empty() || summary == title { title.clone() } else { format!("{title}\n{summary}") };
            if text.trim().is_empty() {
                continue;
            }
            let key = if link.is_empty() { title.clone() } else { link.clone() };
            out.push(Item { id: format!("{}:{key}", source.id), source_id: source.id.clone(), source_name: source.name.clone(), text, link, published_ms, views: 0 });
        }
    }
    out
}

// ------------------------------------------------------------------ Hot: a plain rule

pub const HOT_KEYWORDS: &[&str] = &[
    "israel", "israeli", "idf", "iran", "iranian", "hamas", "hezbollah", "hizbollah", "lebanon", "lebanese", "gaza", "syria", "syrian", "houthi", "yemen", "west bank", "jerusalem", "tel aviv",
    "beirut", "tehran", "damascus", "netanyahu", "middle east", "jihad", "militant", "hostage", "missile", "rocket", "ballistic", "drone", "uav", "airstrike", "air strike", "strike", "shelling",
    "explosion", "interception", "iron dome", "war", "military", "nuclear", "ceasefire", "terror", "attack", "killed", "casualt", "mobiliz", "offensive", "siren", "evacuat",
    "\u{5d9}\u{5e9}\u{5e8}\u{5d0}\u{5dc}", "\u{5e6}\u{5d4}\u{5f4}\u{5dc}", "\u{5e6}\u{5d4}\u{5dc}", "\u{5d0}\u{5d9}\u{5e8}\u{5d0}\u{5df}", "\u{5d7}\u{5de}\u{5d0}\u{5e1}", "\u{5d7}\u{5d9}\u{5d6}\u{5d1}\u{5d0}\u{5dc}\u{5dc}\u{5d4}",
    "\u{5dc}\u{5d1}\u{5e0}\u{5d5}\u{5df}", "\u{5e2}\u{5d6}\u{5d4}", "\u{5e1}\u{5d5}\u{5e8}\u{5d9}\u{5d4}", "\u{5d8}\u{5d9}\u{5dc}", "\u{5e8}\u{5e7}\u{5d8}\u{5d4}", "\u{5de}\u{5dc}\u{5f4}\u{5d8}", "\u{5de}\u{5dc}\u{5d8}",
    "\u{5ea}\u{5e7}\u{5d9}\u{5e4}\u{5d4}", "\u{5de}\u{5dc}\u{5d7}\u{5de}\u{5d4}", "\u{5e4}\u{5d9}\u{5d2}\u{5d5}\u{5e2}", "\u{5d7}\u{5d8}\u{5d5}\u{5e3}", "\u{5d0}\u{5d6}\u{5e2}\u{5e7}\u{5d4}", "\u{5d9}\u{5d9}\u{5e8}\u{5d5}\u{5d8}",
];

fn words(list: &str) -> Vec<String> {
    list.split([',', '\n']).map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).collect()
}

/// The post names a war / Israel keyword or one of the operator's boost words.
pub fn is_hot(item: &Item, boost: &[String]) -> bool {
    let hay = item.text.to_lowercase();
    !hay.is_empty() && (HOT_KEYWORDS.iter().any(|k| hay.contains(k)) || boost.iter().any(|k| hay.contains(k.as_str())))
}

/// Keywords matched (a boost word counts 2.5), recency (1 now, 0 at 48 h) x 2.2, views (log, 1M = 1) x 1.4.
pub fn hot_score(item: &Item, boost: &[String], now_ms: i64) -> f64 {
    let hay = item.text.to_lowercase();
    if hay.is_empty() {
        return 0.0;
    }
    let relevance = HOT_KEYWORDS.iter().filter(|k| hay.contains(*k)).count() as f64 + 2.5 * boost.iter().filter(|k| hay.contains(k.as_str())).count() as f64;
    let recency = item.published_ms.map_or(0.0, |t| ((48.0 - (now_ms - t) as f64 / 3_600_000.0) / 48.0).clamp(0.0, 1.0));
    let views = if item.views > 0 { ((item.views as f64).log10() / 6.0).min(1.0) } else { 0.0 };
    relevance + recency * 2.2 + views * 1.4
}

/// Which posts a list shows: `tab` is "hot", "all", or a source id. Mute words hide a post everywhere.
pub fn select(items: &[Item], tab: &str, boost: &str, mute: &str, now_ms: i64) -> Vec<Item> {
    let (boost, mute) = (words(boost), words(mute));
    let shown = |i: &&Item| {
        let hay = i.text.to_lowercase();
        !mute.iter().any(|m| hay.contains(m.as_str()))
    };
    let newest_first = |a: &&Item, b: &&Item| b.published_ms.unwrap_or(0).cmp(&a.published_ms.unwrap_or(0)).then(a.id.cmp(&b.id));
    let mut list: Vec<&Item> = items.iter().filter(shown).collect();
    match tab {
        "hot" => {
            list.retain(|i| is_hot(i, &boost));
            // newest half-hour first; inside a half-hour, the hotter post first
            let band = |i: &Item| i.published_ms.map_or(i64::MAX, |t| ((now_ms - t).max(0)) / (30 * 60_000));
            list.sort_by(|a, b| band(a).cmp(&band(b)).then(hot_score(b, &boost, now_ms).total_cmp(&hot_score(a, &boost, now_ms))).then(a.id.cmp(&b.id)));
        }
        "all" => list.sort_by(newest_first),
        source => {
            list.retain(|i| i.source_id == source);
            list.sort_by(newest_first);
        }
    }
    list.into_iter().take(200).cloned().collect()
}

/// "just now" / "5 min" / "3 h" / "2 d": how old a post is.
pub fn age(now_ms: i64, published_ms: Option<i64>) -> String {
    let Some(t) = published_ms else { return String::new() };
    let m = ((now_ms - t).max(0)) / 60_000;
    match m {
        0 => "now".into(),
        1..=59 => format!("{m} min"),
        60..=1439 => format!("{} h", m / 60),
        _ => format!("{} d", m / 1440),
    }
}

// ------------------------------------------------------------------ settings (news.json)

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub enabled: bool,
    pub refresh_s: u32,
    pub boost: String,
    pub mute: String,
    pub sources: Vec<Source>,
}

impl Default for Config {
    fn default() -> Self {
        Self { enabled: false, refresh_s: 120, boost: String::new(), mute: String::new(), sources: default_sources() }
    }
}

fn file(data: &Path) -> PathBuf {
    data.join("news.json")
}

pub fn load(data: &Path) -> Config {
    let Some(v) = crate::safety::read_json(&file(data)).and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else { return Config::default() };
    let text = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let sources: Vec<Source> = v
        .get("sources")
        .and_then(|s| s.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|s| {
                    let f = |k: &str| s.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let kind = if f("kind") == "telegram" { Kind::Telegram } else { Kind::Rss };
                    (!f("id").is_empty() && !f("locator").is_empty()).then(|| Source { id: f("id"), name: f("name"), kind, locator: f("locator"), enabled: s.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true) })
                })
                .collect()
        })
        .unwrap_or_else(default_sources);
    Config { enabled: v.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false), refresh_s: v.get("refreshS").and_then(|x| x.as_u64()).unwrap_or(120).clamp(30, 3600) as u32, boost: text("boost"), mute: text("mute"), sources }
}

pub fn save(data: &Path, c: &Config) {
    let sources: Vec<serde_json::Value> = c.sources.iter().map(|s| serde_json::json!({ "id": s.id, "name": s.name, "kind": if s.kind == Kind::Telegram { "telegram" } else { "rss" }, "locator": s.locator, "enabled": s.enabled })).collect();
    let v = serde_json::json!({ "enabled": c.enabled, "refreshS": c.refresh_s, "boost": c.boost, "mute": c.mute, "sources": sources });
    let _ = crate::safety::write_atomic(&file(data), &serde_json::to_vec_pretty(&v).unwrap_or_default());
}

// ------------------------------------------------------------------ the worker

/// What the worker shares with the window.
#[derive(Default)]
pub struct Feed {
    pub items: Vec<Item>,
    /// Bumped whenever `items` or `status` changed.
    pub rev: u64,
    /// The last round in words: "5 sources, 143 posts" or which source failed.
    pub failed: Vec<String>,
    pub last_ok_ms: i64,
}

/// Newer posts join the ones already held (by id); posts older than 48 h and anything past 600 are dropped.
pub fn merge(held: &mut Vec<Item>, fresh: Vec<Item>, now_ms: i64) -> bool {
    let before = held.len();
    let mut changed = false;
    for item in fresh {
        match held.iter_mut().find(|h| h.id == item.id) {
            Some(h) if *h != item => {
                *h = item;
                changed = true;
            }
            Some(_) => {}
            None => held.push(item),
        }
    }
    held.retain(|i| i.published_ms.is_none_or(|t| now_ms - t < 48 * 3_600_000));
    held.sort_by(|a, b| b.published_ms.unwrap_or(0).cmp(&a.published_ms.unwrap_or(0)).then(a.id.cmp(&b.id)));
    held.truncate(600);
    changed || held.len() != before
}

/// The HTTP client: the system's TLS (the same as the updater), 15 s for a whole request.
fn agent() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).root_certs(ureq::tls::RootCerts::PlatformVerifier).build();
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(15))).tls_config(tls).build().into()
}

fn fetch(agent: &ureq::Agent, source: &Source) -> Result<Vec<Item>, String> {
    let url = match source.kind {
        Kind::Telegram => format!("https://t.me/s/{}", source.locator),
        Kind::Rss => source.locator.clone(),
    };
    let mut res = agent.get(&url).header("User-Agent", "Mozilla/5.0 (news reader)").call().map_err(|e| e.to_string())?;
    let body = res.body_mut().with_config().limit(4 * 1024 * 1024).read_to_string().map_err(|e| e.to_string())?;
    Ok(match source.kind {
        Kind::Telegram => parse_telegram(&body, source),
        Kind::Rss => parse_feed(&body, source),
    })
}

/// Start the worker. It idles (no request at all) while news is off. `kick` asks for a round now.
pub fn spawn(config: Arc<Mutex<Config>>, feed: Arc<Mutex<Feed>>, kick: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new().name("warroom-news".into()).spawn(move || {
        let agent = agent();
        let mut next = std::time::Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(500));
            let cfg = match config.lock() {
                Ok(c) => c.clone(),
                Err(_) => return,
            };
            if !cfg.enabled {
                next = std::time::Instant::now();
                continue;
            }
            if !kick.swap(false, Ordering::Relaxed) && std::time::Instant::now() < next {
                continue;
            }
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
            let (mut fresh, mut failed) = (Vec::new(), Vec::new());
            for s in cfg.sources.iter().filter(|s| s.enabled) {
                match fetch(&agent, s) {
                    Ok(items) => fresh.extend(items),
                    Err(_) => failed.push(s.name.clone()),
                }
            }
            if let Ok(mut f) = feed.lock() {
                // posts of a source that was removed or switched off go
                let on: Vec<&str> = cfg.sources.iter().filter(|s| s.enabled).map(|s| s.id.as_str()).collect();
                let before = f.items.len();
                f.items.retain(|i| on.contains(&i.source_id.as_str()));
                let changed = merge(&mut f.items, fresh, now) || f.items.len() != before || f.failed != failed;
                f.failed = failed;
                f.last_ok_ms = now;
                if changed {
                    f.rev += 1;
                }
            }
            next = std::time::Instant::now() + Duration::from_secs(u64::from(cfg.refresh_s.max(30)));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(kind: Kind) -> Source {
        Source { id: "s1".into(), name: "Chan".into(), kind, locator: "chan".into(), enabled: true }
    }

    const TG: &str = r#"<div class="tgme_widget_message_wrap"><div class="tgme_widget_message" data-post="chan/101">
<div class="tgme_widget_message_text js-message_text" dir="auto">Rocket fire toward <b>Tel Aviv</b><br/>Sirens &amp; interceptions</div>
<div class="tgme_widget_message_footer"><span class="tgme_widget_message_views">12.5K</span><time datetime="2026-11-30T10:00:00+00:00" class="time">10:00</time></div></div></div>
<div class="tgme_widget_message_wrap"><div class="tgme_widget_message service_message" data-post="chan/102"><div class="tgme_widget_message_footer"></div></div></div>
<div class="tgme_widget_message_wrap"><div class="tgme_widget_message" data-post="chan/103">
<a class="tgme_widget_message_photo_wrap" style="background-image:url('https://x/y.jpg')"></a>
<div class="tgme_widget_message_footer"><span class="tgme_widget_message_views">845</span><time datetime="2026-11-30T10:05:00+00:00">10:05</time></div></div></div>"#;

    #[test]
    fn a_telegram_preview_page_gives_its_posts_and_skips_service_rows() {
        let items = parse_telegram(TG, &src(Kind::Telegram));
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(items[0].text, "Rocket fire toward Tel Aviv\nSirens & interceptions");
        assert_eq!(items[0].link, "https://t.me/chan/101");
        assert_eq!(items[0].views, 12_500);
        assert_eq!(items[0].published_ms, Some(chrono::DateTime::parse_from_rfc3339("2026-11-30T10:00:00+00:00").unwrap().timestamp_millis()));
        assert_eq!((items[1].text.as_str(), items[1].views), ("", 845), "a photo post without text is kept");
        assert_eq!(strip_promo("Launch from Iran detected\nJoin the channel now\nhttps://t.me/x\nSirens in the north"), "Launch from Iran detected\nSirens in the north");
    }

    #[test]
    fn rss_and_atom_feeds_give_title_summary_link_and_time() {
        let rss = r#"<rss><channel><title>Feed</title>
<item><title><![CDATA[IDF strikes in Lebanon]]></title><link>https://n.example/a</link><description>&lt;p&gt;Details &amp;amp; more&lt;/p&gt;</description><pubDate>Mon, 30 Nov 2026 09:30:00 +0200</pubDate></item>
<item><title>Weather</title><link>https://n.example/b</link><pubDate>Mon, 30 Nov 2026 08:00:00 +0200</pubDate></item></channel></rss>"#;
        let items = parse_feed(rss, &src(Kind::Rss));
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].text, "IDF strikes in Lebanon\nDetails & more");
        assert_eq!(items[0].link, "https://n.example/a");
        assert_eq!(items[0].published_ms, Some(chrono::DateTime::parse_from_rfc2822("Mon, 30 Nov 2026 09:30:00 +0200").unwrap().timestamp_millis()));
        assert_eq!(items[1].text, "Weather");
        let atom = r#"<feed><entry><title>Drone alert</title><link href="https://a.example/1"/><summary>UAV over the north</summary><updated>2026-11-30T07:00:00Z</updated></entry></feed>"#;
        let items = parse_feed(atom, &src(Kind::Rss));
        assert_eq!((items[0].text.as_str(), items[0].link.as_str()), ("Drone alert\nUAV over the north", "https://a.example/1"));
        assert!(items[0].published_ms.is_some());
        assert!(parse_feed("not a feed", &src(Kind::Rss)).is_empty());
    }

    fn item(id: &str, text: &str, mins_ago: i64, views: u64) -> Item {
        Item { id: id.into(), source_id: if id.starts_with('b') { "s2".into() } else { "s1".into() }, source_name: "S".into(), text: text.into(), link: String::new(), published_ms: Some(NOW - mins_ago * 60_000), views }
    }
    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn hot_keeps_only_on_topic_posts_newest_half_hour_first_then_the_hotter_one() {
        let items = vec![
            item("a1", "Weather will be sunny", 2, 900_000),
            item("a2", "Rocket and missile attack on Tel Aviv, sirens", 50, 100),
            item("a3", "IDF statement", 10, 0),
            item("b1", "Missile strike, interception over Jerusalem, Iron Dome", 12, 50_000),
            item("b2", "My local football club won", 1, 0),
        ];
        let hot: Vec<String> = select(&items, "hot", "", "", NOW).into_iter().map(|i| i.id).collect();
        assert_eq!(hot, ["b1", "a3", "a2"], "off-topic posts are out; the first half-hour before the older one; the hotter first inside it");
        // a boost word makes a post on-topic and lifts it; a mute word hides a post everywhere
        let boosted: Vec<String> = select(&items, "hot", "football", "", NOW).into_iter().map(|i| i.id).collect();
        assert!(boosted.contains(&"b2".to_string()) && !hot.contains(&"b2".to_string()), "{boosted:?}");
        let muted: Vec<String> = select(&items, "all", "", "football, weather", NOW).into_iter().map(|i| i.id).collect();
        assert_eq!(muted, ["a3", "b1", "a2"], "newest first, without the muted ones");
        let one: Vec<String> = select(&items, "s2", "", "", NOW).into_iter().map(|i| i.id).collect();
        assert_eq!(one, ["b2", "b1"]);
        assert_eq!((age(NOW, Some(NOW - 30_000)), age(NOW, Some(NOW - 5 * 60_000)), age(NOW, Some(NOW - 3 * 3_600_000)), age(NOW, None)), ("now".into(), "5 min".into(), "3 h".into(), String::new()));
    }

    /// `cargo test --release -p warroom the_default_sources_can_be_read -- --ignored --nocapture`: reads the real
    /// sources once and prints what came back. Run by hand (it uses the network).
    #[test]
    #[ignore]
    fn the_default_sources_can_be_read() {
        let agent = agent();
        for s in default_sources() {
            match fetch(&agent, &s) {
                Ok(items) => {
                    let dated = items.iter().filter(|i| i.published_ms.is_some()).count();
                    let sample: String = items.first().map(|i| i.text.chars().take(70).collect()).unwrap_or_default();
                    println!("NEWS {:16} {:3} posts, {dated} dated | {}", s.id, items.len(), sample.lines().collect::<Vec<_>>().join(" / "));
                }
                Err(e) => println!("NEWS {:16} FAILED {e}", s.id),
            }
        }
    }

    #[test]
    fn new_posts_join_the_held_ones_and_old_ones_leave() {
        let mut held = vec![item("a1", "one", 10, 5), item("a2", "old", 49 * 60, 0)];
        let changed = merge(&mut held, vec![item("a1", "one", 10, 9), item("a3", "new", 1, 0)], NOW);
        assert!(changed);
        assert_eq!(held.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["a3", "a1"], "newest first; the 49 h old one is gone");
        assert_eq!(held[1].views, 9, "a post seen again is updated");
        assert!(!merge(&mut held, vec![item("a3", "new", 1, 0)], NOW), "nothing new: no change");
    }

    #[test]
    fn a_source_is_a_feed_url_a_tme_link_or_a_channel_handle_and_settings_round_trip() {
        let rss = source_from_input(" https://www.ynet.co.il/Integration/StoryRss2.xml ").unwrap();
        assert_eq!((rss.kind, rss.name.as_str()), (Kind::Rss, "ynet.co.il"));
        for t in ["https://t.me/s/red_alert_il", "t.me/red_alert_il", "@red_alert_il", "red_alert_il"] {
            let s = source_from_input(t).unwrap();
            assert_eq!((s.kind, s.locator.as_str(), s.id.as_str()), (Kind::Telegram, "red_alert_il", "src-tg-red_alert_il"), "{t}");
        }
        for bad in ["", "ab", "has space", "http://", "https://nodot"] {
            assert!(source_from_input(bad).is_none(), "{bad}");
        }
        let d = std::env::temp_dir().join(format!("warroom-news-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(load(&d), Config::default());
        assert!(!Config::default().enabled, "news is off until it is switched on");
        let mut c = Config { enabled: true, refresh_s: 60, boost: "haifa".into(), mute: "sport".into(), ..Config::default() };
        c.sources.push(rss);
        c.sources[0].enabled = false;
        save(&d, &c);
        assert_eq!(load(&d), c);
        let _ = std::fs::remove_dir_all(&d);
    }
}
