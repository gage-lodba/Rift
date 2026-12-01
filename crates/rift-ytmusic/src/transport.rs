//! HTTP plumbing shared by the crate's transports.
//!
//! The metadata client (`client.rs`) and the stream resolver (`player.rs`) talk
//! to different hosts as different innertube clients, and the anonymous session
//! behind both is scraped from the home page twice (`context.rs` for the client
//! version, `identity.rs` for the visitor id). What surrounds each of those
//! requests is the same, and lives here once: the user agent the session is
//! scraped with, the home-page request itself, the size-bounded body read, and
//! the way a non-success answer becomes an [`Error::Api`].
//!
//! These were separate copies, and the copies had drifted: the client-version
//! scrape went out without the consent cookie its twin in `identity.rs` sent
//! (which broke it in every consent-gated region), and of the four size-bounded
//! body readers one never looked at the declared length before reading.

use reqwest::header;
use serde_json::Value;

use crate::context::home;
use crate::error::{Error, Result};

/// The desktop Firefox user agent the anonymous session is scraped with, and
/// the metadata client sends.
///
/// One constant because the two transports must present the same browser: the
/// visitor pool is shared between them, so an id scraped as one user agent is
/// used by the other.
pub(crate) const FIREFOX_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:128.0) Gecko/20100101 Firefox/128.0";

/// Google's consent cookie sent with anonymous requests.
pub(crate) const CONSENT_COOKIE: &str = "SOCS=CAISAiAD";

// ---------------------------------------------------------------------------
// The home page
// ---------------------------------------------------------------------------

/// Largest home-page body a scrape will buffer.
///
/// The page is a few hundred kilobytes; this is a generous ceiling that still
/// stops a broken (or hostile) response from growing the scrape buffer for as
/// long as it keeps sending. The request's own 30 s timeout bounds time, not
/// bytes. Tests shrink the constant so the streaming bound can be exercised
/// without moving megabytes through loopback.
#[cfg(not(test))]
pub(crate) const HOME_PAGE_MAX_BYTES: u64 = 2 * 1024 * 1024;
#[cfg(test)]
pub(crate) const HOME_PAGE_MAX_BYTES: u64 = 4 * 1024;

/// `GET` the home page the way both scrapes need it, failing on a non-success
/// status.
///
/// The consent cookie is part of the request, not of either caller: without it
/// a consent-gated region is redirected to the consent interstitial, which
/// carries neither a client version nor a usable visitor id. A non-success page
/// cannot carry them either, so the status is reported instead of a scrape of
/// an error page.
///
/// # Errors
///
/// Returns [`Error::Http`] when the request fails or the page answers with a
/// non-success status.
pub(crate) async fn get_home_page(
    http: &reqwest::Client,
    user_agent: &str,
) -> Result<reqwest::Response> {
    Ok(http
        .get(home())
        .header(header::USER_AGENT, user_agent)
        .header(header::COOKIE, CONSENT_COOKIE)
        .send()
        .await?
        .error_for_status()?)
}

/// Read a home-page response as text, bounded by [`HOME_PAGE_MAX_BYTES`].
///
/// # Errors
///
/// Returns [`Error::ResponseTooLarge`] for a page over the ceiling and
/// [`Error::Http`] when the body cannot be read.
pub(crate) async fn read_home_page(resp: reqwest::Response) -> Result<String> {
    let body = read_body(resp, HOME_PAGE_MAX_BYTES).await?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

// ---------------------------------------------------------------------------
// Bodies
// ---------------------------------------------------------------------------

/// Read a response body, refusing to buffer more than `max_bytes`.
///
/// `reqwest` has no body limit of its own, and the request timeout bounds how
/// *long* a slow server may trickle, not how much it can make the client
/// buffer. The ceiling is enforced twice:
///
/// * a *declared* length over it is refused before the first byte is read;
/// * the bytes actually received are counted as they arrive, because a chunked
///   or automatically decompressed response declares no length at all
///   (`Response::content_length` is `None` for it) and a server can lie about
///   the one it does declare.
///
/// # Errors
///
/// Returns [`Error::ResponseTooLarge`] with the declared size, or with the
/// byte count that crossed the ceiling, and [`Error::Http`] when the body
/// cannot be read.
pub(crate) async fn read_body(mut resp: reqwest::Response, max_bytes: u64) -> Result<Vec<u8>> {
    if let Some(declared) = resp.content_length() {
        if declared > max_bytes {
            return Err(Error::ResponseTooLarge { size: declared });
        }
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let received = body.len() as u64 + chunk.len() as u64;
        if received > max_bytes {
            return Err(Error::ResponseTooLarge { size: received });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Longest excerpt of a non-JSON error body copied into an error message.
pub(crate) const MAX_ERROR_EXCERPT_CHARS: usize = 200;

/// Longest server-provided text copied into a user-facing error.
///
/// Innertube error messages are a sentence or two; a broken or hostile endpoint
/// must not be able to put an arbitrarily large string (or embedded newlines)
/// into a user-facing error. The cap is deliberately larger than a normal
/// message so the actionable part survives.
pub(crate) const MAX_API_MESSAGE_CHARS: usize = 300;

/// The [`Error::Api`] for a non-success `status` and the body that came with
/// it.
///
/// The server's own `error.message` when the body is the usual JSON error
/// object, and a short excerpt of the body when it is not: an HTML block page
/// or a proxy's error text is an HTTP-level refusal, and reporting it as "could
/// not parse" would hide both the status and the server's words — the two
/// things the caller can act on.
pub(crate) fn api_error(status: reqwest::StatusCode, body: &[u8]) -> Error {
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .map(|parsed| api_message(&parsed))
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| body_excerpt(body));
    Error::Api {
        status: status.as_u16(),
        message,
    }
}

/// The server-provided `error.message` from a parsed error body, if any.
fn api_message(parsed: &Value) -> String {
    parsed
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map(|message| single_line_excerpt(message, MAX_API_MESSAGE_CHARS))
        .unwrap_or_default()
}

/// A short, single-line excerpt of a non-JSON response body, for an error
/// message.
fn body_excerpt(body: &[u8]) -> String {
    single_line_excerpt(&String::from_utf8_lossy(body), MAX_ERROR_EXCERPT_CHARS)
}

/// Collapse whitespace and truncate `text` to `max` characters.
///
/// One pass over `chars()` with a `pending_space` flag: no `Vec<&str>` of the
/// whole body (which would transiently allocate ~250 MB for a 32 MiB body) and
/// no intermediate flattened `String` either. Output is bounded at
/// `max + 1` chars (the extra is the ellipsis), and the walk stops as soon as
/// the bound is reached, so a huge repetitive body costs almost nothing.
pub(crate) fn single_line_excerpt(text: &str, max: usize) -> String {
    let mut excerpt = String::with_capacity(max.saturating_add(1).min(text.len()));
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count == max {
                excerpt.push('…');
                return excerpt;
            }
            excerpt.push(' ');
            count += 1;
            pending_space = false;
        }
        if count == max {
            excerpt.push('…');
            return excerpt;
        }
        excerpt.push(ch);
        count += 1;
    }
    excerpt
}

/// Loopback plumbing for tests that need a real [`reqwest::Response`].
#[cfg(test)]
pub(crate) mod loopback {
    /// Serve `body` once, with an optional declared `Content-Length`, and
    /// return the response a `GET` of it produces.
    ///
    /// With no declared length the body is close-delimited, so `reqwest` cannot
    /// learn its size from the headers: the streamed byte count is the only
    /// bound (the same shape as a chunked response).
    pub(crate) async fn response_with(body: Vec<u8>, declared: Option<u64>) -> reqwest::Response {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
        let port = listener.local_addr().expect("bound address").port();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while head.len() < 16 * 1024 && !head.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => head.extend_from_slice(&buf[..n]),
                }
            }
            let length = declared.map_or_else(String::new, |n| format!("Content-Length: {n}\r\n"));
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n{length}\
                 Connection: close\r\n\r\n"
            );
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        });
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build test client")
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .expect("loopback response")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::loopback::response_with;
    use super::*;

    /// The server-provided `error.message` is user-facing text: a huge or
    /// multi-line value is capped and flattened instead of being copied whole.
    #[test]
    fn a_huge_server_error_message_is_capped_to_one_line() {
        let huge = format!("first line\n{}", "x".repeat(10_000));
        let parsed = json!({ "error": { "message": huge } });

        let message = api_message(&parsed);
        assert_eq!(
            message.chars().count(),
            MAX_API_MESSAGE_CHARS + 1,
            "the message is capped plus the ellipsis"
        );
        assert!(message.starts_with("first line x"));
        assert!(message.ends_with('…'));
        assert!(!message.contains('\n'), "the message must be one line");
    }

    /// A huge non-JSON error body must not materialise every word before
    /// truncating: the excerpt is one bounded pass (see `single_line_excerpt`).
    #[test]
    fn body_excerpt_is_bounded_on_a_large_repetitive_body() {
        let body = vec![b'x'; 8 * 1024 * 1024];
        let excerpt = body_excerpt(&body);
        assert_eq!(
            excerpt.chars().count(),
            MAX_ERROR_EXCERPT_CHARS + 1,
            "a repetitive body yields at most the excerpt plus the ellipsis"
        );
        assert!(excerpt.ends_with('…'));
    }

    #[test]
    fn single_line_excerpt_collapses_whitespace_at_the_boundary() {
        assert_eq!(single_line_excerpt("  a \n\t b  ", 8), "a b");
        assert_eq!(single_line_excerpt("a b c", 3), "a b…");
        assert_eq!(single_line_excerpt("a b", 3), "a b");
        assert_eq!(single_line_excerpt("a b", 2), "a …");
    }

    /// The one mapping both transports use for a non-success answer: the
    /// server's own message when the body is its JSON error object, an excerpt
    /// of the body when it is anything else, and the status either way.
    #[test]
    fn a_non_success_answer_keeps_the_status_and_the_servers_words() {
        let status = reqwest::StatusCode::BAD_REQUEST;

        let json_body = json!({ "error": { "message": "Request contains an invalid argument." } });
        match api_error(status, json_body.to_string().as_bytes()) {
            Error::Api { status, message } => {
                assert_eq!(status, 400);
                assert_eq!(message, "Request contains an invalid argument.");
            }
            other => panic!("expected Error::Api, got {other:?}"),
        }

        // Not JSON at all, and JSON without a message: the body itself is all
        // there is to show.
        for body in [
            "<html><body>Bad\n  Gateway</body></html>",
            r#"{"error":{}}"#,
        ] {
            match api_error(reqwest::StatusCode::BAD_GATEWAY, body.as_bytes()) {
                Error::Api { status, message } => {
                    assert_eq!(status, 502);
                    assert!(
                        !message.is_empty() && !message.contains('\n'),
                        "{message:?}"
                    );
                }
                other => panic!("expected Error::Api, got {other:?}"),
            }
        }
    }

    /// A home-page scrape is a `GET` of a page the client does not control, so
    /// it needs a body ceiling. A declared length over the cap is refused
    /// before any of the body is buffered.
    #[tokio::test]
    async fn an_oversized_declared_home_page_is_refused() {
        let declared = HOME_PAGE_MAX_BYTES + 1;
        let resp = response_with(Vec::new(), Some(declared)).await;
        match read_home_page(resp).await {
            Err(Error::ResponseTooLarge { size }) => {
                assert_eq!(size, declared, "the declared size is what is reported");
            }
            other => panic!("a declared oversized page must not be buffered: {other:?}"),
        }
    }

    /// A response that declares no length (chunked or close-delimited) is the
    /// case where `Response::text()` used to grow without bound; the streamed
    /// count must stop it instead.
    #[tokio::test]
    async fn an_oversized_streamed_home_page_is_refused() {
        let cap = usize::try_from(HOME_PAGE_MAX_BYTES).expect("cap fits usize");
        let resp = response_with(vec![b'x'; cap + 64], None).await;
        match read_home_page(resp).await {
            Err(Error::ResponseTooLarge { size }) => assert!(
                size > HOME_PAGE_MAX_BYTES,
                "the byte count that crossed the ceiling is reported: {size}"
            ),
            other => panic!("the streamed body count must enforce the cap: {other:?}"),
        }
    }

    /// A page under the cap is read whole, at exactly the cap as well as below
    /// it.
    #[tokio::test]
    async fn a_home_page_within_the_ceiling_is_read_whole() {
        let html = r#"<script>window["ytcfg"].set({"X":"y"});</script>"#;
        let resp = response_with(html.as_bytes().to_vec(), None).await;
        assert_eq!(read_home_page(resp).await.expect("a small page"), html);

        let cap = usize::try_from(HOME_PAGE_MAX_BYTES).expect("cap fits usize");
        let resp = response_with(vec![b'x'; cap], Some(HOME_PAGE_MAX_BYTES)).await;
        assert_eq!(
            read_home_page(resp)
                .await
                .expect("a page of exactly the cap")
                .len(),
            cap
        );
    }
}
