//! `fetch` — one HTTP request through CrabPort's own client, optionally via
//! a proxy URL (a dynamic tunnel's socks5h endpoint is the usual case).

use std::io::Read;

use crate::limits::FETCH_TIMEOUT;
use crate::text::cap_tool_result_head;

/// Most bytes of an HTTP body a `fetch` reads before capping. Bounds the
/// memory the read holds; the result is capped again for the model.
const FETCH_BODY_LIMIT: u64 = 256 * 1024;

/// Send one HTTP request with CrabPort's own HTTP client, optionally through
/// a proxy URL, and return the text to hand back to the model. Never fails:
/// every problem becomes readable text.
pub fn fetch_url(url: &str, proxy: Option<&str>, method: &str, body: Option<&str>) -> String {
    let mut builder = reqwest::blocking::Client::builder().timeout(FETCH_TIMEOUT);
    if let Some(proxy_url) = proxy {
        match reqwest::Proxy::all(proxy_url) {
            Ok(proxy) => builder = builder.proxy(proxy),
            Err(err) => return format!("invalid proxy url: {err}"),
        }
    }
    let client = match builder.build() {
        Ok(c) => c,
        Err(err) => return format!("failed to build HTTP client: {err}"),
    };

    let req = match method {
        "POST" => client.post(url).body(body.unwrap_or_default().to_owned()),
        "PUT" => client.put(url).body(body.unwrap_or_default().to_owned()),
        "DELETE" => client.delete(url),
        "HEAD" => client.head(url),
        _ => client.get(url),
    };
    match req.send() {
        Ok(resp) => {
            let mut text = format!("HTTP {}\n", resp.status());
            for (name, value) in resp.headers() {
                text.push_str(&format!("{name}: {}\n", value.to_str().unwrap_or("…")));
            }
            let mut body_text = String::new();
            match resp.take(FETCH_BODY_LIMIT).read_to_string(&mut body_text) {
                Ok(_) => {
                    text.push('\n');
                    text.push_str(&cap_tool_result_head(body_text.trim_end()));
                }
                Err(err) => text.push_str(&format!("\n(body unreadable: {err})")),
            }
            text
        }
        Err(err) => format!("request failed: {err}"),
    }
}
