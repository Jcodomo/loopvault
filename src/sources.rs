//! GIF search providers. Each provider turns its own response shape into `Gif`.
//!
//! Giphy, Tenor and Bing work without any key by reading their public search pages
//! (Giphy switches to its official API when a key is set). Google Images goes through
//! SerpApi, Klipy and Reddit through their APIs; those three need keys.

use serde::Serialize;
use serde_json::Value;
use std::net::IpAddr;

#[derive(Serialize, Clone, Debug)]
pub struct Gif {
    pub source: String,
    pub id: String,
    pub title: String,
    /// Full-size GIF.
    pub url: String,
    /// GIF shown in the results grid (smaller when the source offers one).
    pub preview: String,
    /// A still frame shown until the mouse goes over the GIF, when the source has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub still: Option<String>,
    /// 0 when the source doesn't say.
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SafeSearch {
    Strict,
    Moderate,
    Off,
}

impl SafeSearch {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "strict" => Some(Self::Strict),
            "moderate" => Some(Self::Moderate),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Moderate => "moderate",
            Self::Off => "off",
        }
    }
}

#[derive(Clone)]
pub struct Sources {
    pub http: reqwest::Client,
    pub giphy_key: Option<String>,
    pub klipy_key: Option<String>,
    pub serpapi_key: Option<String>,
    /// Reddit "script" app id and secret; Reddit refuses searches without them.
    pub reddit_app: Option<(String, String)>,
    pub reddit_token: std::sync::Arc<std::sync::Mutex<Option<(String, std::time::Instant)>>>,
    /// Google results by (query, safe search, page), kept a day so repeat searches don't use SerpApi credits.
    pub google_cache: std::sync::Arc<std::sync::Mutex<GoogleCache>>,
}

type GoogleCache = std::collections::HashMap<(String, &'static str, u32), (std::time::Instant, Vec<Gif>)>;
const GOOGLE_CACHE_FOR: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// Each Google page is one SerpApi search (100 results), so stop after this many.
const GOOGLE_PAGES: u32 = 2;

pub const ALL: [&str; 7] = ["giphy", "tenor", "imgur", "google", "bing", "klipy", "reddit"];
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";

impl Sources {
    pub fn enabled(&self) -> Vec<&'static str> {
        ALL.iter()
            .copied()
            .filter(|s| match *s {
                "google" => self.serpapi_key.is_some(),
                "klipy" => self.klipy_key.is_some(),
                "reddit" => self.reddit_app.is_some(),
                _ => true,
            })
            .collect()
    }

    /// One page of results; `page` starts at 0. An empty page means that source has no more.
    pub async fn search(&self, source: &str, q: &str, safe: SafeSearch, page: u32) -> Result<Vec<Gif>, String> {
        match source {
            "giphy" if self.giphy_key.is_some() => self.giphy_api(q, safe, page).await,
            // The search pages these read from only hold a first page.
            "giphy" | "tenor" | "reddit" if page > 0 => Ok(Vec::new()),
            "giphy" => self.giphy_web(q).await,
            "tenor" => self.tenor_web(q).await,
            "bing" => self.bing(q, safe, page).await,
            "imgur" => self.imgur(q, page).await,
            "google" => self.google_cached(q, safe, page).await,
            "klipy" => self.klipy(q, safe, page).await,
            "reddit" => self.reddit(q, safe).await,
            other => Err(format!("unknown source {other}")),
        }
    }

    /// Search suggestions for what has been typed so far, from Google's suggest service (no key).
    pub async fn suggest(&self, q: &str) -> Result<Vec<String>, String> {
        let url = url::Url::parse_with_params(
            "https://suggestqueries.google.com/complete/search",
            &[("client", "firefox"), ("ds", "i"), ("hl", "en"), ("q", q)],
        )
        .map_err(|e| e.to_string())?;
        let v = self.get_json(url, None).await?;
        Ok(v[1].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).take(8).collect())
    }

    async fn get_json(&self, url: url::Url, bearer: Option<&str>) -> Result<Value, String> {
        let mut req = self.http.get(url);
        if let Some(t) = bearer {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.json().await.map_err(|e| e.to_string())
    }

    async fn get_page(&self, url: &str, cookie: Option<&str>) -> Result<String, String> {
        let mut req = self.http.get(url).header("User-Agent", BROWSER_UA).header("Accept-Language", "en-US,en;q=0.9");
        if let Some(c) = cookie {
            req = req.header("Cookie", c);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        resp.text().await.map_err(|e| e.to_string())
    }

    async fn giphy_api(&self, q: &str, safe: SafeSearch, page: u32) -> Result<Vec<Gif>, String> {
        let key = self.giphy_key.as_deref().ok_or("no GIPHY_API_KEY set")?;
        // R is the least restricted rating Giphy has.
        let rating = match safe {
            SafeSearch::Strict => "g",
            SafeSearch::Moderate => "pg-13",
            SafeSearch::Off => "r",
        };
        let url = url::Url::parse_with_params(
            "https://api.giphy.com/v1/gifs/search",
            &[("api_key", key), ("q", q), ("limit", "40"), ("offset", &(page * 40).to_string()), ("rating", rating)],
        )
        .map_err(|e| e.to_string())?;
        let v = self.get_json(url, None).await?;
        Ok(v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| {
                let orig = &g["images"]["original"];
                let small = &g["images"]["fixed_width"];
                Some(Gif {
                    source: "giphy".into(),
                    id: g["id"].as_str()?.into(),
                    title: g["title"].as_str().unwrap_or("").into(),
                    url: orig["url"].as_str()?.into(),
                    preview: small["url"].as_str().or(orig["url"].as_str())?.into(),
                    still: g["images"]["fixed_width_still"]["url"].as_str().map(String::from),
                    width: num(&small["width"]).or(num(&orig["width"])).unwrap_or(0),
                    height: num(&small["height"]).or(num(&orig["height"])).unwrap_or(0),
                })
            })
            .collect())
    }

    /// Reads GIF ids from giphy.com's search page. Giphy's site applies its own rating filter.
    async fn giphy_web(&self, q: &str) -> Result<Vec<Gif>, String> {
        let page = self.get_page(&format!("https://giphy.com/search/{}", slug(q)), None).await?;
        Ok(giphy_ids(&page)
            .into_iter()
            .take(40)
            .map(|id| Gif {
                source: "giphy".into(),
                url: format!("https://media.giphy.com/media/{id}/giphy.gif"),
                preview: format!("https://media.giphy.com/media/{id}/200w.gif"),
                still: Some(format!("https://media.giphy.com/media/{id}/200w_s.gif")),
                id,
                title: q.to_string(),
                width: 0,
                height: 0,
            })
            .collect())
    }

    /// Reads imgur.com's own search page, filtered to animated posts. Imgur hides mature posts from signed-out visitors.
    async fn imgur(&self, q: &str, page: u32) -> Result<Vec<Gif>, String> {
        let url = url::Url::parse_with_params(
            &format!("https://imgur.com/search/score/all/page/{page}"),
            &[("scrolled", ""), ("q", q), ("q_type", "anigif")],
        )
        .map_err(|e| e.to_string())?;
        Ok(imgur_results(&self.get_page(url.as_str(), None).await?))
    }

    /// Reads results from the data tenor.com embeds in its search page (Tenor's API was shut down).
    async fn tenor_web(&self, q: &str) -> Result<Vec<Gif>, String> {
        let page = self.get_page(&format!("https://tenor.com/search/{}-gifs", slug(q)), None).await?;
        Ok(tenor_results(&page))
    }

    async fn bing(&self, q: &str, safe: SafeSearch, page: u32) -> Result<Vec<Gif>, String> {
        let adlt = match safe {
            SafeSearch::Strict => "strict",
            SafeSearch::Moderate => "moderate",
            SafeSearch::Off => "off",
        };
        // The first page is the normal results page; later ones come from the page's own "load more" address.
        let first = (page * 35 + 1).to_string();
        let url = if page == 0 {
            url::Url::parse_with_params(
                "https://www.bing.com/images/search",
                &[("q", q), ("qft", "+filterui:photo-animatedgif"), ("form", "IRFLTR"), ("first", "1"), ("count", "35"), ("adlt", adlt)],
            )
        } else {
            url::Url::parse_with_params(
                "https://www.bing.com/images/async",
                &[("q", q), ("qft", "+filterui:photo-animatedgif"), ("first", &first), ("count", "35"), ("adlt", adlt), ("mmasync", "1")],
            )
        }
        .map_err(|e| e.to_string())?;
        let cookie = format!("SRCHHPGUSR=ADLT={}", adlt.to_uppercase());
        let page = self.get_page(url.as_str(), Some(&cookie)).await?;
        Ok(bing_results(&page))
    }

    async fn google_cached(&self, q: &str, safe: SafeSearch, page: u32) -> Result<Vec<Gif>, String> {
        if page >= GOOGLE_PAGES {
            return Ok(Vec::new());
        }
        let key = (q.trim().to_lowercase(), safe.as_str(), page);
        if let Ok(cache) = self.google_cache.lock() {
            if let Some((at, gifs)) = cache.get(&key) {
                if at.elapsed() < GOOGLE_CACHE_FOR {
                    return Ok(gifs.clone());
                }
            }
        }
        let gifs = self.google(q, safe, page).await?;
        if let Ok(mut cache) = self.google_cache.lock() {
            cache.retain(|_, (at, _)| at.elapsed() < GOOGLE_CACHE_FOR);
            cache.insert(key, (std::time::Instant::now(), gifs.clone()));
        }
        Ok(gifs)
    }

    async fn google(&self, q: &str, safe: SafeSearch, page: u32) -> Result<Vec<Gif>, String> {
        let key = self.serpapi_key.as_deref().ok_or("no SERPAPI_KEY set")?;
        let safe = if safe == SafeSearch::Off { "off" } else { "active" };
        let url = url::Url::parse_with_params(
            "https://serpapi.com/search.json",
            &[("engine", "google_images"), ("q", q), ("tbs", "itp:animated"), ("safe", safe), ("ijn", &page.to_string()), ("api_key", key)],
        )
        .map_err(|e| e.to_string())?;
        let v = self.get_json(url, None).await?;
        if let Some(e) = v["error"].as_str() {
            return Err(e.to_string());
        }
        Ok(v["images_results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| {
                let url = g["original"].as_str()?.to_string();
                Some(Gif {
                    source: "google".into(),
                    id: short_hash(&url),
                    title: g["title"].as_str().unwrap_or("").into(),
                    preview: url.clone(),
                    url,
                    still: None,
                    width: num(&g["original_width"]).unwrap_or(0),
                    height: num(&g["original_height"]).unwrap_or(0),
                })
            })
            .collect())
    }

    async fn klipy(&self, q: &str, safe: SafeSearch, page: u32) -> Result<Vec<Gif>, String> {
        let key = self.klipy_key.as_deref().ok_or("no KLIPY_API_KEY set")?;
        let filter = match safe {
            SafeSearch::Strict => "high",
            SafeSearch::Moderate => "medium",
            SafeSearch::Off => "off",
        };
        let url = url::Url::parse_with_params(
            &format!("https://api.klipy.com/api/v1/{key}/gifs/search"),
            &[("q", q), ("per_page", "30"), ("page", &(page + 1).to_string()), ("content_filter", filter)],
        )
        .map_err(|e| e.to_string())?;
        let v = self.get_json(url, None).await?;
        Ok(v["data"]["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| {
                let file = &g["file"];
                let full = &file["hd"]["gif"];
                let full = if full["url"].is_string() { full } else { &file["md"]["gif"] };
                let small = &file["sm"]["gif"];
                let small = if small["url"].is_string() { small } else { full };
                Some(Gif {
                    source: "klipy".into(),
                    id: g["slug"].as_str().map(String::from).or_else(|| g["id"].as_i64().map(|i| i.to_string()))?,
                    title: g["title"].as_str().unwrap_or("").into(),
                    url: full["url"].as_str()?.into(),
                    preview: small["url"].as_str()?.into(),
                    still: None,
                    width: num(&small["width"]).unwrap_or(0),
                    height: num(&small["height"]).unwrap_or(0),
                })
            })
            .collect())
    }

    /// App-only OAuth token, reused until shortly before it expires.
    async fn reddit_access(&self) -> Result<String, String> {
        if let Ok(guard) = self.reddit_token.lock() {
            if let Some((tok, until)) = guard.as_ref() {
                if std::time::Instant::now() < *until {
                    return Ok(tok.clone());
                }
            }
        }
        let (id, secret) = self.reddit_app.as_ref().ok_or("no REDDIT_CLIENT_ID set")?;
        let resp = self
            .http
            .post("https://www.reddit.com/api/v1/access_token")
            .basic_auth(id, Some(secret))
            .form(&[("grant_type", "client_credentials")])
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("Reddit sign-in HTTP {}", resp.status()));
        }
        let v: Value = resp.json().await.map_err(|e| e.to_string())?;
        let tok = v["access_token"].as_str().ok_or("Reddit gave no token")?.to_string();
        let secs = v["expires_in"].as_u64().unwrap_or(3600).saturating_sub(120);
        if let Ok(mut guard) = self.reddit_token.lock() {
            *guard = Some((tok.clone(), std::time::Instant::now() + std::time::Duration::from_secs(secs)));
        }
        Ok(tok)
    }

    async fn reddit(&self, q: &str, safe: SafeSearch) -> Result<Vec<Gif>, String> {
        let token = self.reddit_access().await?;
        let nsfw = if safe == SafeSearch::Off { "on" } else { "off" };
        let url = url::Url::parse_with_params(
            "https://oauth.reddit.com/r/gifs+reactiongifs+HighQualityGifs+gif/search",
            &[("q", q), ("restrict_sr", "1"), ("limit", "60"), ("sort", "relevance"), ("raw_json", "1"), ("include_over_18", nsfw)],
        )
        .map_err(|e| e.to_string())?;
        let v = self.get_json(url, Some(&token)).await?;
        Ok(v["data"]["children"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| {
                let d = &c["data"];
                if safe != SafeSearch::Off && d["over_18"].as_bool() == Some(true) {
                    return None;
                }
                let gif_variant = &d["preview"]["images"][0]["variants"]["gif"];
                let link = d["url"].as_str().unwrap_or("");
                let url = if link.ends_with(".gif") {
                    link.to_string()
                } else if link.contains("imgur.com") && link.ends_with(".gifv") {
                    link.trim_end_matches('v').to_string()
                } else {
                    gif_variant["source"]["url"].as_str()?.to_string()
                };
                let res = gif_variant["resolutions"].as_array();
                let small = res
                    .and_then(|r| r.iter().find(|x| num(&x["width"]).unwrap_or(0) >= 300).or(r.last()))
                    .unwrap_or(&gif_variant["source"]);
                Some(Gif {
                    source: "reddit".into(),
                    id: d["id"].as_str()?.into(),
                    title: d["title"].as_str().unwrap_or("").into(),
                    preview: small["url"].as_str().map(String::from).unwrap_or_else(|| url.clone()),
                    url,
                    still: None,
                    width: num(&small["width"]).unwrap_or(0),
                    height: num(&small["height"]).unwrap_or(0),
                })
            })
            .collect())
    }
}

// ---------- page parsers (kept separate so they can be tested on saved pages) ----------

/// Unique Giphy ids in page order, from media URLs such as `media0.giphy.com/media/v1.X/ID/200w.gif`.
/// Posts on an imgur.com search page: the cover image id comes from its thumbnail (`//i.imgur.com/<id>b.jpg`).
pub fn imgur_results(page: &str) -> Vec<Gif> {
    let mut out = Vec::new();
    for post in page.split("class=\"post\"").skip(1) {
        let Some(at) = post.find("src=\"//i.imgur.com/") else { continue };
        let rest = &post[at + 19..];
        let Some(end) = rest.find(['.', '"']) else { continue };
        let thumb = &rest[..end];
        // The thumbnail adds one size letter to the image id.
        if thumb.len() < 6 || !thumb.bytes().all(|b| b.is_ascii_alphanumeric()) {
            continue;
        }
        let id = &thumb[..thumb.len() - 1];
        let title = post
            .find("alt=\"")
            .and_then(|i| post[i + 5..].split('"').next())
            .map(unescape_html)
            .unwrap_or_default();
        if out.iter().any(|g: &Gif| g.id == id) {
            continue;
        }
        out.push(Gif {
            source: "imgur".into(),
            id: id.to_string(),
            title,
            url: format!("https://i.imgur.com/{id}.gif"),
            // Imgur's GIFs can be hundreds of MB; its MP4 copy plays the same and is far smaller.
            preview: format!("https://i.imgur.com/{id}.mp4"),
            still: Some(format!("https://i.imgur.com/{id}m.jpg")),
            width: 0,
            height: 0,
        });
    }
    out
}

/// Width and height from the start of a GIF or PNG file, when the bytes are one.
pub fn image_size(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() >= 10 && (b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a")) {
        let w = u16::from_le_bytes([b[6], b[7]]) as u32;
        let h = u16::from_le_bytes([b[8], b[9]]) as u32;
        return (w > 0 && h > 0).then_some((w, h));
    }
    if b.len() >= 24 && b.starts_with(b"\x89PNG") {
        let w = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
        let h = u32::from_be_bytes([b[20], b[21], b[22], b[23]]);
        return (w > 0 && h > 0).then_some((w, h));
    }
    None
}

pub fn giphy_ids(page: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut rest = page;
    while let Some(i) = rest.find(".giphy.com/media/") {
        rest = &rest[i + ".giphy.com/media/".len()..];
        let mut parts = rest.split('/');
        let mut id = parts.next().unwrap_or("");
        if id.starts_with("v1.") {
            id = parts.next().unwrap_or("");
        }
        let ok = id.len() >= 6 && id.len() <= 40 && id.chars().all(|c| c.is_ascii_alphanumeric());
        if ok && seen.insert(id.to_string()) {
            out.push(id.to_string());
        }
    }
    out
}

pub fn tenor_results(page: &str) -> Vec<Gif> {
    let Some(start) = page.find("<script id=\"store-cache\"") else { return Vec::new() };
    let after = &page[start..];
    let Some(open) = after.find('>') else { return Vec::new() };
    let Some(close) = after.find("</script>") else { return Vec::new() };
    let Ok(data) = serde_json::from_str::<Value>(&after[open + 1..close]) else { return Vec::new() };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    collect_tenor(&data, &mut out, &mut seen);
    out
}

fn collect_tenor(v: &Value, out: &mut Vec<Gif>, seen: &mut std::collections::HashSet<String>) {
    match v {
        Value::Object(o) => {
            if let (Some(id), Some(formats)) = (o.get("id").and_then(Value::as_str), o.get("media_formats")) {
                let full = formats["gif"]["url"].as_str().or(formats["mediumgif"]["url"].as_str());
                if let Some(full) = full {
                    if seen.insert(id.to_string()) {
                        let small = &formats["tinygif"];
                        let dims = small["dims"].as_array();
                        let title = o.get("content_description").and_then(Value::as_str).filter(|s| !s.is_empty());
                        out.push(Gif {
                            source: "tenor".into(),
                            id: id.to_string(),
                            title: title.or(o.get("title").and_then(Value::as_str)).unwrap_or("").trim().to_string(),
                            url: full.to_string(),
                            preview: small["url"].as_str().unwrap_or(full).to_string(),
                            still: formats["gifpreview"]["url"].as_str().map(String::from),
                            width: dims.and_then(|d| num(&d[0])).unwrap_or(0),
                            height: dims.and_then(|d| num(&d[1])).unwrap_or(0),
                        });
                    }
                }
                return;
            }
            for child in o.values() {
                collect_tenor(child, out, seen);
            }
        }
        Value::Array(a) => a.iter().for_each(|c| collect_tenor(c, out, seen)),
        _ => {}
    }
}

/// Bing keeps each result's data in an HTML-escaped `m="{...}"` attribute.
pub fn bing_results(page: &str) -> Vec<Gif> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut rest = page;
    while let Some(i) = rest.find(" m=\"{") {
        rest = &rest[i + 4..];
        let Some(end) = rest.find('"') else { break };
        let raw = unescape_html(&rest[..end]);
        rest = &rest[end..];
        let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
        let Some(url) = v["murl"].as_str() else { continue };
        let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
        if !url.starts_with("https://") || !path.ends_with(".gif") || !seen.insert(url.to_string()) {
            continue;
        }
        out.push(Gif {
            source: "bing".into(),
            id: v["mid"].as_str().map(String::from).unwrap_or_else(|| short_hash(url)),
            title: v["t"].as_str().unwrap_or("").into(),
            url: url.to_string(),
            preview: url.to_string(),
            still: None,
            width: 0,
            height: 0,
        });
    }
    out
}

fn unescape_html(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// Words joined with dashes, the form Giphy and Tenor use in search page addresses.
fn slug(q: &str) -> String {
    let words: Vec<String> = q
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| url::form_urlencoded::byte_serialize(w.to_lowercase().as_bytes()).collect())
        .collect();
    if words.is_empty() { "gif".into() } else { words.join("-") }
}

fn short_hash(s: &str) -> String {
    // FNV-1a: a stable id for sources that don't give one.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn num(v: &Value) -> Option<u32> {
    v.as_u64()
        .map(|n| n as u32)
        .or_else(|| v.as_f64().map(|n| n as u32))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// True for addresses on the public internet; the download proxy refuses everything else
/// so it can't be used to reach this machine or its network.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (64..128).contains(&o[1]))
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_ips() {
        for bad in ["127.0.0.1", "10.1.2.3", "192.168.1.1", "169.254.169.254", "100.64.0.1", "::1", "fd00::1", "fe80::1", "::ffff:127.0.0.1"] {
            assert!(!is_public_ip(bad.parse().unwrap()), "{bad}");
        }
        for good in ["151.101.1.1", "2606:4700::1111"] {
            assert!(is_public_ip(good.parse().unwrap()), "{good}");
        }
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("Happy Dance!"), "happy-dance");
        assert_eq!(slug("  "), "gif");
    }

    #[test]
    fn sizes() {
        assert_eq!(image_size(b"GIF89a\xe0\x01\x0e\x01rest"), Some((480, 270)));
        assert_eq!(image_size(b"not an image at all"), None);
    }

    #[test]
    fn giphy_page() {
        let page = r#"x https://media0.giphy.com/media/v1.Y2lk/Bl10664xbIVkk/100.gif y "https://media2.giphy.com/media/Bl10664xbIVkk/200w.gif" https://media.giphy.com/media/AbCdEf12/giphy.gif"#;
        assert_eq!(giphy_ids(page), vec!["Bl10664xbIVkk", "AbCdEf12"]);
    }

    #[test]
    fn tenor_page() {
        let page = r#"<script id="store-cache" type="text/x-cache">{"a":{"results":[{"id":"1","title":"","content_description":"dog dancing","media_formats":{"gif":{"url":"https://media.tenor.com/a/x.gif"},"tinygif":{"url":"https://media.tenor.com/b/x.gif","dims":[220,235]}}}]}}</script>"#;
        let r = tenor_results(page);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].title, "dog dancing");
        assert_eq!((r[0].width, r[0].height), (220, 235));
    }

    #[test]
    fn imgur_page() {
        let page = r#"<div id="JXbsDMP" class="post"><a href="/gallery/JXbsDMP"><img alt="Paco &amp; dance" src="//i.imgur.com/AbCdEfGb.jpg" /></a></div>
            <div id="x" class="post"><img alt="bad" src="//example.com/x.jpg" /></div>"#;
        let r = imgur_results(page);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].id, "AbCdEfG");
        assert_eq!(r[0].title, "Paco & dance");
        assert_eq!(r[0].preview, "https://i.imgur.com/AbCdEfG.mp4");
    }

    #[test]
    fn bing_page() {
        let page = r#"<a m="{&quot;murl&quot;:&quot;https://media.tenor.com/X/love.gif&quot;,&quot;t&quot;:&quot;Love &amp; joy&quot;,&quot;mid&quot;:&quot;975C&quot;}"></a><a m="{&quot;murl&quot;:&quot;https://x.com/a.jpg&quot;}">"#;
        let r = bing_results(page);
        assert_eq!(r.len(), 1, "only real GIFs");
        assert_eq!(r[0].title, "Love & joy");
    }
}
