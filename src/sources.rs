//! GIF search providers. Each provider turns its own API shape into `Gif`.

use serde::Serialize;
use serde_json::Value;

#[derive(Serialize, Clone, Debug)]
pub struct Gif {
    pub source: String,
    pub id: String,
    pub title: String,
    /// Full-size GIF.
    pub url: String,
    /// Smaller GIF for the results grid.
    pub preview: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone)]
pub struct Sources {
    pub http: reqwest::Client,
    pub giphy_key: Option<String>,
    pub klipy_key: Option<String>,
    /// Reddit "script" app id and secret; Reddit refuses searches without them.
    pub reddit_app: Option<(String, String)>,
    pub reddit_token: std::sync::Arc<std::sync::Mutex<Option<(String, std::time::Instant)>>>,
}

pub const ALL: [&str; 3] = ["giphy", "klipy", "reddit"];

impl Sources {
    pub fn enabled(&self) -> Vec<&'static str> {
        ALL.iter()
            .copied()
            .filter(|s| match *s {
                "giphy" => self.giphy_key.is_some(),
                "klipy" => self.klipy_key.is_some(),
                "reddit" => self.reddit_app.is_some(),
                _ => false,
            })
            .collect()
    }

    pub async fn search(&self, source: &str, q: &str) -> Result<Vec<Gif>, String> {
        match source {
            "giphy" => self.giphy(q).await,
            "klipy" => self.klipy(q).await,
            "reddit" => self.reddit(q).await,
            other => Err(format!("unknown source {other}")),
        }
    }

    async fn get_json(&self, url: url::Url) -> Result<Value, String> {
        self.get_json_auth(url, None).await
    }

    async fn get_json_auth(&self, url: url::Url, bearer: Option<&str>) -> Result<Value, String> {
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

    async fn giphy(&self, q: &str) -> Result<Vec<Gif>, String> {
        let key = self.giphy_key.as_deref().ok_or("no GIPHY_API_KEY set")?;
        let url = url::Url::parse_with_params(
            "https://api.giphy.com/v1/gifs/search",
            &[("api_key", key), ("q", q), ("limit", "30"), ("rating", "pg-13")],
        )
        .map_err(|e| e.to_string())?;
        let v = self.get_json(url).await?;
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
                    width: num(&small["width"]).or(num(&orig["width"])).unwrap_or(200),
                    height: num(&small["height"]).or(num(&orig["height"])).unwrap_or(200),
                })
            })
            .collect())
    }

    async fn klipy(&self, q: &str) -> Result<Vec<Gif>, String> {
        let key = self.klipy_key.as_deref().ok_or("no KLIPY_API_KEY set")?;
        let url = url::Url::parse_with_params(
            &format!("https://api.klipy.com/api/v1/{key}/gifs/search"),
            &[("q", q), ("per_page", "30")],
        )
        .map_err(|e| e.to_string())?;
        let v = self.get_json(url).await?;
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
                    width: num(&small["width"]).unwrap_or(200),
                    height: num(&small["height"]).unwrap_or(200),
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

    async fn reddit(&self, q: &str) -> Result<Vec<Gif>, String> {
        let token = self.reddit_access().await?;
        let url = url::Url::parse_with_params(
            "https://oauth.reddit.com/r/gifs+reactiongifs+HighQualityGifs+gif/search",
            &[("q", q), ("restrict_sr", "1"), ("limit", "60"), ("sort", "relevance"), ("raw_json", "1")],
        )
        .map_err(|e| e.to_string())?;
        let v = self.get_json_auth(url, Some(&token)).await?;
        Ok(v["data"]["children"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| {
                let d = &c["data"];
                if d["over_18"].as_bool() == Some(true) {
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
                    width: num(&small["width"]).unwrap_or(300),
                    height: num(&small["height"]).unwrap_or(300),
                })
            })
            .collect())
    }
}

fn num(v: &Value) -> Option<u32> {
    v.as_u64()
        .map(|n| n as u32)
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// Hosts the download proxy may fetch from, so it can't be used to reach anything else.
pub fn allowed_download_host(host: &str) -> bool {
    const HOSTS: [&str; 6] = ["giphy.com", "klipy.com", "klipy.co", "redd.it", "redditmedia.com", "imgur.com"];
    HOSTS.iter().any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_hosts() {
        assert!(allowed_download_host("media2.giphy.com"));
        assert!(allowed_download_host("i.redd.it"));
        assert!(!allowed_download_host("evilgiphy.com"));
        assert!(!allowed_download_host("localhost"));
    }
}
