//! Remote image loading: `http:`/`https:` destinations in Markdown.
//!
//! Fetching is blocking, so callers run it off the UI thread (docp uses the
//! same rayon pool as heading/diagram rasterisation). Responses are capped
//! and time-limited: a broken URL must not pin a worker or eat memory.

use anyhow::{bail, Context, Result};
use image::DynamicImage;
use std::io::Read;
use std::time::Duration;

/// Largest payload accepted, in bytes.
const MAX_BYTES: u64 = 64 << 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REDIRECTS: u32 = 5;

/// Whether `url` is an absolute `http:`/`https:` URL docp can fetch.
pub fn is_remote(url: &str) -> bool {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            !rest.is_empty()
                && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        }
        None => false,
    }
}

/// Download `url` and decode it into an image.
pub fn load_url(url: &str) -> Result<DynamicImage> {
    let body = download(url)?;
    crate::load_bytes(&body).with_context(|| format!("decode {url}"))
}

/// Download `url`, returning the raw bytes.
pub fn download(url: &str) -> Result<Vec<u8>> {
    if !is_remote(url) {
        bail!("not an http(s) URL: {url}");
    }
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout(TIMEOUT)
        .redirects(MAX_REDIRECTS)
        .user_agent(concat!("docp/", env!("CARGO_PKG_VERSION")))
        .build();
    let resp = agent
        .get(url)
        .call()
        .with_context(|| format!("fetch {url}"))?;
    let mut body = Vec::new();
    resp.into_reader()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut body)
        .with_context(|| format!("read {url}"))?;
    if body.len() as u64 > MAX_BYTES {
        bail!("{url} is larger than {} MiB", MAX_BYTES >> 20);
    }
    if body.is_empty() {
        bail!("{url} returned no data");
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_http_urls() {
        assert!(is_remote("http://example.com/a.png"));
        assert!(is_remote("HTTPS://example.com/a.png"));
        assert!(!is_remote("https://"));
        assert!(!is_remote("ftp://example.com/a.png"));
        assert!(!is_remote("data:image/png;base64,AAAA"));
        assert!(!is_remote("a.png"));
    }
}
