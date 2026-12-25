//! High-level client: request transport + typed metadata endpoints.

use std::sync::Arc;
use std::time::Duration;

use reqwest::header;
use rift_types::{AlbumPage, AlbumSummary, ArtistPage, ArtistRef, ArtistSummary, Playlist, Track};
use serde_json::{json, Value};
use tracing::debug;

use crate::context::{self, CLIENT_NAME_ID};
use crate::error::{Error, Result};
use crate::identity;
use crate::params::SearchFilter;
use crate::parse;
use crate::transport::{self, CONSENT_COOKIE, FIREFOX_USER_AGENT};
use crate::wait::pause;

/// The largest innertube response body the client will buffer.
///
/// Real metadata pages are a few megabytes at most, so this is a deliberately
/// generous ceiling; it exists because [`reqwest::Response`] has no ceiling of
/// its own, and a broken (or hostile) endpoint could otherwise grow a buffer for
/// as long as it keeps sending. Innertube JSON is read whole by design — the
/// parsers walk a complete [`serde_json::Value`] — so "do not buffer it at all"
/// is not an option here; bounding the buffer is (`transport::read_body`).
///
/// Tests shrink the constant: the streaming bound can only be exercised
/// end-to-end if a response is allowed to exceed it, and moving tens of
/// megabytes per test through loopback would cost the suite more than the
/// bound is worth. The shipped value is 32 MiB; only the constant is
/// substituted under `cfg(test)`.
#[cfg(not(test))]
const MAX_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;
#[cfg(test)]
const MAX_RESPONSE_BYTES: u64 = 16 * 1024;

/// A `YouTube` Music innertube client.
///
/// Cheap to clone: clones share the HTTP connection pool. The scraped client
/// version and the visitor-data pool are process-wide caches in the crate's
/// private `context` and `identity` modules rather than per-client state, so every
/// clone and every separate `Client` in the process sees the same session.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    http: reqwest::Client,
}

impl Client {
    /// Build an anonymous client. Does no network I/O; the session bootstraps
    /// lazily on the first request.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Http`] only if the underlying [`reqwest::Client`] cannot
    /// be constructed (for example a TLS backend that fails to initialize). No
    /// request is made here, so there is no network error to report yet.
    pub fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(FIREFOX_USER_AGENT)
            .gzip(true)
            .brotli(true)
            // reqwest's default is no timeout at all, which turns a half-open
            // socket into a permanently hung metadata command (the UI's only
            // affordance is a spinner with no cancel). Innertube responses are
            // small, so a short ceiling costs nothing legitimate.
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(30))
            // The client-version/visitor scrape hits the same home page as the
            // resolver, so it needs the same raised h2 receive limit: the
            // default 16 KiB rejects ~half of the oversized responses (see
            // [`crate::MAX_H2_RESPONSE_HEADER_LIST_BYTES`]).
            .http2_max_header_list_size(crate::MAX_H2_RESPONSE_HEADER_LIST_BYTES)
            .build()?;
        Ok(Self {
            inner: Arc::new(Inner { http }),
        })
    }

    /// Search `YouTube` Music for audio tracks.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Http`] on a transport failure (DNS, TLS, timeout,
    /// reset), [`Error::Api`] when innertube answers with a non-success status,
    /// [`Error::Bootstrap`] when no anonymous visitor identity can be
    /// established, [`Error::ResponseTooLarge`] for an oversized response, and
    /// [`Error::Parse`] when the body is not JSON.
    pub async fn search_tracks(&self, query: &str) -> Result<Vec<Track>> {
        let resp = self.search_raw(SearchFilter::Tracks, query).await?;
        Ok(parse::tracks(&resp))
    }

    /// Search `YouTube` Music for artists.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Http`] on a transport failure, [`Error::Api`] when
    /// innertube answers with a non-success status, [`Error::Bootstrap`] when no
    /// anonymous visitor identity can be established, [`Error::ResponseTooLarge`]
    /// for an oversized response, and [`Error::Parse`] when the body is not JSON.
    pub async fn search_artists(&self, query: &str) -> Result<Vec<ArtistSummary>> {
        let resp = self.search_raw(SearchFilter::Artists, query).await?;
        Ok(parse::artists(&resp))
    }

    /// Search `YouTube` Music for albums.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Http`] on a transport failure, [`Error::Api`] when
    /// innertube answers with a non-success status, [`Error::Bootstrap`] when no
    /// anonymous visitor identity can be established, [`Error::ResponseTooLarge`]
    /// for an oversized response, and [`Error::Parse`] when the body is not JSON.
    pub async fn search_albums(&self, query: &str) -> Result<Vec<AlbumSummary>> {
        let resp = self.search_raw(SearchFilter::Albums, query).await?;
        Ok(parse::albums(&resp))
    }

    /// Fetch a full album page (header + track list) by its browse id.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Http`] on a transport failure, [`Error::Api`] when
    /// innertube answers with a non-success status, [`Error::Bootstrap`] when no
    /// anonymous visitor identity can be established, [`Error::ResponseTooLarge`]
    /// for an oversized response, and [`Error::Parse`] when the body is not JSON
    /// or the page shape is not understood.
    pub async fn album(&self, browse_id: &str) -> Result<AlbumPage> {
        let resp = self.browse_raw(browse_id).await?;
        parse::album_page(&resp, browse_id)
            .ok_or_else(|| Error::Parse("could not parse album page".to_owned()))
    }

    /// Fetch a full artist page (header + top songs + albums) by its browse id.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Http`] on a transport failure, [`Error::Api`] when
    /// innertube answers with a non-success status, [`Error::Bootstrap`] when no
    /// anonymous visitor identity can be established, [`Error::ResponseTooLarge`]
    /// for an oversized response, and [`Error::Parse`] when the body is not JSON
    /// or the page shape is not understood.
    pub async fn artist(&self, browse_id: &str) -> Result<ArtistPage> {
        let resp = self.browse_raw(browse_id).await?;
        parse::artist_page(&resp, browse_id)
            .ok_or_else(|| Error::Parse("could not parse artist page".to_owned()))
    }

    /// Fetch a playlist's name and tracks, following continuations up to `limit`.
    ///
    /// A page that yields no *tracks* is not the end of the playlist: the parser
    /// drops UGC/video/episode rows on purpose, so a page of nothing but videos
    /// still moved the walk along and the next page may hold audio. Stopping
    /// there truncated the import at the first video-only page — the rest of the
    /// playlist silently missing, with no error to show for it.
    ///
    /// What does end the walk, in order: the caller's `limit`; the absence of a
    /// continuation token; the request budget (below), which is what keeps a run
    /// of track-less pages from making the walk unbounded; a page that carried no
    /// items at all; and a token that comes back unchanged, which is the spin the
    /// old track-based guard was actually protecting against — a page with no
    /// rows and a token that never advances. A page whose token does not advance
    /// still contributes the tracks it carried: the guard ends the walk, it does
    /// not invalidate the content already parsed.
    ///
    /// `playlist_id` is a bare playlist id (`PL…`, `OLAK5uy_…`); a leading `VL`
    /// browse prefix is accepted and stripped, so callers that copied a browse
    /// id are not silently broken by a double prefix. The returned
    /// [`Playlist::id`] is that bare `YouTube` id — not a library id; the two
    /// meanings of the field are spelled out on the type.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Http`] on a transport failure, [`Error::Api`] when
    /// innertube answers with a non-success status, [`Error::Bootstrap`] when no
    /// anonymous visitor identity can be established, [`Error::ResponseTooLarge`]
    /// for an oversized response, and [`Error::Parse`] when a page body is not
    /// JSON. A failure on the first page or on any continuation request fails the
    /// whole call — after the one retry every request gets for a transient
    /// failure, so a single dropped connection or 5xx on page seven does not
    /// throw away pages one to six. Only the `limit` and uninterrupted-token
    /// bounds return partial results: a silently shortened playlist is worse
    /// than an error the user can retry.
    pub async fn playlist(&self, playlist_id: &str, limit: usize) -> Result<Playlist> {
        // Callers normally pass a bare id (the artist page strips the prefix
        // itself), but a pasted browse id can carry it; the request needs
        // exactly one `VL`.
        let playlist_id = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
        let first = self.browse_raw(&format!("VL{playlist_id}")).await?;
        let page = parse::playlist_page(&first);
        let name = page.name.unwrap_or_default();
        let mut tracks = page.tracks;
        let mut continuation = page.continuation;
        // Continuation requests this call may still make.
        //
        // A page that yields tracks advances `tracks` by at least one, so those
        // pages are already bounded by `limit`. What that bound does not cover is
        // a page whose rows were all filtered out: it advances nothing, so the
        // walk would keep going for exactly as long as the server keeps handing
        // out *fresh* tokens — one round trip per page, with no ceiling at all.
        // Budgeting `limit` requests for the whole call makes it finite without
        // inventing a constant: a caller asking for N tracks is also a caller
        // agreeing to wait for at most N round trips, and a playlist whose pages
        // each carry real tracks needs far fewer than that. Hitting the budget
        // returns what was found so far, exactly as running out of tokens does.
        let mut requests_left = limit;

        while tracks.len() < limit {
            let Some(token) = continuation else { break };
            if requests_left == 0 {
                break;
            }
            requests_left -= 1;
            let next = self.browse_continuation_raw(&token).await?;
            let page = parse::playlist_page(&next);
            // A page whose rows were all filtered out is explained, not empty:
            // keep following its token, budget permitting.
            if page.items_seen == 0 {
                break;
            }
            // Keep the rows *before* testing the token: a token that does not
            // advance ends the walk, but the page that carried it was a real
            // page and its tracks are not made invalid by the server repeating
            // itself.
            tracks.extend(page.tracks);
            // ... but only continue while the token actually advances. Following
            // a token that comes back unchanged would spin, and it is not the
            // budget's job to notice that.
            if page.continuation.as_deref() == Some(token.as_str()) {
                break;
            }
            continuation = page.continuation;
        }
        tracks.truncate(limit);

        Ok(Playlist {
            id: playlist_id.to_owned(),
            name,
            tracks,
        })
    }

    /// Fetch per-artist credits and album info for a track (for enrichment).
    ///
    /// `video_id` is passed through to the parser, which matches the byline to
    /// that exact queue entry — a substituted video must not contribute another
    /// song's artists.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Http`] on a transport failure, [`Error::Api`] when
    /// innertube answers with a non-success status, [`Error::Bootstrap`] when no
    /// anonymous visitor identity can be established, [`Error::ResponseTooLarge`]
    /// for an oversized response, and [`Error::Parse`] when the body is not JSON
    /// or the response does not carry the requested `video_id`.
    pub async fn track_credits(
        &self,
        video_id: &str,
    ) -> Result<(Vec<ArtistRef>, Option<String>, Option<String>)> {
        let resp = self.next_raw(video_id).await?;
        parse::track_credits(&resp, video_id)
            .ok_or_else(|| Error::Parse("could not parse track credits".to_owned()))
    }

    /// The raw, unparsed search response for a given filter (debugging/tests).
    #[doc(hidden)]
    pub async fn search_raw(&self, filter: SearchFilter, query: &str) -> Result<Value> {
        self.post(
            "search",
            json!({ "query": query, "params": filter.params() }),
        )
        .await
    }

    /// The raw, unparsed `/browse` response for a browse id (debugging/tests).
    #[doc(hidden)]
    pub async fn browse_raw(&self, browse_id: &str) -> Result<Value> {
        self.post("browse", json!({ "browseId": browse_id })).await
    }

    /// The raw, unparsed `/browse` response for a continuation token
    /// (debugging/tests, and the page walk in [`Client::playlist`]).
    #[doc(hidden)]
    pub async fn browse_continuation_raw(&self, token: &str) -> Result<Value> {
        self.post("browse", json!({ "continuation": token })).await
    }

    /// The raw, unparsed `/next` response for a video id (debugging/tests).
    #[doc(hidden)]
    pub async fn next_raw(&self, video_id: &str) -> Result<Value> {
        self.post(
            "next",
            json!({
                "videoId": video_id,
                "enablePersistentPlaylistPanel": true,
                "isAudioOnly": true,
                "tunerSettingValue": "AUTOMIX_SETTING_NORMAL",
            }),
        )
        .await
    }

    /// POST to an innertube endpoint, merging the session context into the body.
    ///
    /// One request, plus at most one repeat for each of two unrelated reasons,
    /// so three requests at the very most and never a loop:
    ///
    /// * **A 403** is the visitor-data rejection: the rejected id is evicted
    ///   from the identity pool and the request goes out once more with the id
    ///   the pool then hands out. A second 403 gives up.
    /// * **A transient failure** ([`is_transient`]: the transport failed, or the
    ///   server answered 429 or 5xx) is repeated once after
    ///   [`TRANSIENT_RETRY_DELAY`]. These requests are reads, so repeating one
    ///   is safe. If the repeat fails that way too, the caller gets the *first*
    ///   failure: it is the one an un-retried request would have reported, and
    ///   the retry is not the caller's concern.
    ///
    /// Every other outcome is final. The two budgets are separate on purpose: a
    /// reset connection must not cost the request its visitor rotation, and a
    /// rejected visitor must not cost it its retry.
    async fn post(&self, endpoint: &str, extra: Value) -> Result<Value> {
        let mut rotated = false;
        // The failure the one transient retry was spent on.
        let mut retried: Option<Error> = None;
        loop {
            let error = match self.attempt(endpoint, &extra).await {
                Ok(Attempt::Answered(parsed)) => return Ok(parsed),
                Ok(Attempt::VisitorRejected) => {
                    if rotated {
                        return Err(Error::Api {
                            status: 403,
                            message: "forbidden after rotating visitor data".to_owned(),
                        });
                    }
                    rotated = true;
                    continue;
                }
                Err(error) => error,
            };
            if !is_transient(&error) {
                return Err(error);
            }
            if let Some(original) = retried.take() {
                return Err(original);
            }
            debug!(endpoint, %error, "transient innertube failure; retrying once");
            retried = Some(error);
            pause(TRANSIENT_RETRY_DELAY).await;
        }
    }

    /// Send the request once and classify the answer; [`Client::post`] decides
    /// what happens next.
    ///
    /// The 403 is handled before the body is parsed: `YouTube` has answered a
    /// flagged visitor with an HTML block page as well as JSON, and "the body is
    /// not JSON" must not turn the rotation path into a `Parse` error. For the
    /// same reason a non-JSON body on any other non-success status is reported as
    /// [`Error::Api`] with a short excerpt, not as a parse failure — the status is
    /// what the caller can act on.
    async fn attempt(&self, endpoint: &str, extra: &Value) -> Result<Attempt> {
        let version = context::client_version(&self.inner.http, FIREFOX_USER_AGENT).await;
        let vdata = identity::visitor_data(&self.inner.http, FIREFOX_USER_AGENT).await?;
        let mut body = extra.clone();
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "context".to_owned(),
                context::context_object(&vdata, &version),
            );
        }

        let base = context::home();
        let resp = self
            .inner
            .http
            .post(format!("{base}/youtubei/v1/{endpoint}?prettyPrint=false"))
            .header(header::CONTENT_TYPE, "application/json")
            .header("X-YouTube-Client-Name", CLIENT_NAME_ID)
            .header("X-YouTube-Client-Version", &version)
            .header("X-Goog-EOM-Visitor-Id", &vdata)
            .header(header::ORIGIN, base)
            .header(header::REFERER, base)
            .header(header::COOKIE, CONSENT_COOKIE)
            .json(&body)
            .send()
            .await?;

        let status = resp.status();
        if status == reqwest::StatusCode::FORBIDDEN {
            // Evict exactly the id this response rejected. If the request that
            // follows is rejected too, that id is evicted as well before
            // `post` gives up: one rotation is the whole budget.
            identity::ban(&vdata);
            return Ok(Attempt::VisitorRejected);
        }

        // Bounded both ways: an oversized *declared* body is refused before
        // anything is read, and the received bytes are counted while
        // streaming, because a chunked or decompressed response declares no
        // length at all.
        let raw = transport::read_body(resp, MAX_RESPONSE_BYTES).await?;

        if !status.is_success() {
            return Err(transport::api_error(status, &raw));
        }

        let parsed: Value = serde_json::from_slice(&raw)
            .map_err(|e| Error::Parse(format!("response was not JSON: {e}")))?;
        Ok(Attempt::Answered(parsed))
    }
}

/// What one request produced, before [`Client::post`]'s retry rules apply.
enum Attempt {
    /// A success status with a JSON body.
    Answered(Value),
    /// HTTP 403: the visitor id the request carried was rejected, and has
    /// already been evicted from the pool.
    VisitorRejected,
}

/// How long [`Client::post`] waits before repeating a transiently failed
/// request.
///
/// Fixed, short and used once per call. It is long enough for a dropped
/// connection to be replaced or a momentarily failing backend to come back, and
/// short enough to disappear into a round trip the user is already waiting on;
/// anything a longer or growing back-off could rescue is better reported than
/// waited for behind a spinner. Tests shrink it — only the constant is
/// substituted under `cfg(test)`, as with [`MAX_RESPONSE_BYTES`] — so the retry
/// paths run at loopback speed.
#[cfg(not(test))]
pub(crate) const TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(400);
#[cfg(test)]
pub(crate) const TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(5);

/// Whether sending the same request again could plausibly go differently.
///
/// * [`Error::Http`]: the request or its body never arrived intact — a reset or
///   refused connection, an HTTP/2 stream error, a truncated body. The
///   exceptions are a request that could not be built or was redirected in
///   circles, which will fail identically; a status the home-page scrape
///   reported, which is judged like any other status; and a **timeout**. A
///   request that timed out has already used the whole wait the client allows
///   (5 s to connect, 30 s in total), and whoever asked is looking at a
///   spinner: a second attempt against a host that is not answering would
///   double that wait for a small chance of a different answer. The failures
///   worth one repeat are the ones that fail *fast*.
/// * [`Error::Api`]: 429 and 5xx are the server saying "not now". Every other
///   4xx is its verdict on the request itself. (A 403 from innertube is not an
///   error at this point at all: it is the visitor rotation's, and only its
///   give-up is reported.)
/// * [`Error::Bootstrap`]: no visitor id could be established. That is what a
///   caller sharing someone else's failed home-page fetch is handed (see
///   `identity::visitor_data`), so it has to be repeatable for those callers to
///   get the second chance the one that fetched does.
///
/// An oversized or non-JSON answer is not transient: the server sent it on
/// purpose and will send it again.
pub(crate) fn is_transient(error: &Error) -> bool {
    match error {
        Error::Http(error) => match error.status() {
            Some(status) => is_transient_status(status.as_u16()),
            None => !(error.is_builder() || error.is_redirect() || error.is_timeout()),
        },
        Error::Api { status, .. } => is_transient_status(*status),
        Error::Bootstrap(_) => true,
        _ => false,
    }
}

/// 429 (rate limited) and the 5xx range: failures of the moment, not of the
/// request.
fn is_transient_status(status: u16) -> bool {
    status == 429 || (500..=599).contains(&status)
}

/// `client.rs` transport tests, against a real HTTP server on loopback.
///
/// A `std::net::TcpListener` on 127.0.0.1 serving canned responses exercises the
/// whole request path, so these need no mock-HTTP crate and no network. What
/// they reach that the parser fixtures cannot: the 403 retry and its visitor-id
/// rotation (H1), the request that actually gets built, pagination and its stop
/// conditions, and error mapping.
///
/// Two pieces of process-global state make these need care, and both are worth
/// knowing before adding another test here:
///
/// * `context::home()` is substituted once per process, so every test in this
///   module talks to the one server below.
/// * the visitor pool outlives a test. A test that needs a *specific* visitor on
///   its first request seeds the pool (`seed_visitor`) rather than trying to
///   arrange ordering, and holds [`visitor_gate`] so no concurrent test's
///   request is affected by that seeding.
#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex, OnceLock};

    use serde_json::{json, Value};

    use super::*;
    use crate::context;
    use crate::identity;

    /// The visitor the fake server rejects, so the retry's rotation is visible.
    const REJECTED_VISITOR: &str = "visitor-that-gets-403";
    /// The visitor the fake home page hands out, which the client caches after
    /// fetching it. Tests that do not seed the pool get this one.
    const HOME_VISITOR: &str = "visitor-from-home-cookie";
    /// Queries that make the fake search endpoint answer with a fixed status on
    /// every request, so "a failure that never clears is retried exactly once"
    /// and "a permanent 403 gives up" are testable without depending on the
    /// seeded visitor.
    const ALWAYS_429: &str = "__always_429__";
    /// A client error that is the server's verdict on the request itself.
    const ALWAYS_400: &str = "__always_400__";
    const ALWAYS_403: &str = "__always_403__";
    /// A 403 whose body is an HTML block page rather than the usual JSON error
    /// object: the rotation retry must not depend on the body being JSON.
    const ALWAYS_403_HTML: &str = "__always_403_html__";
    /// A non-success status with a non-JSON body: an HTTP error, not a parse
    /// failure.
    const ALWAYS_500_HTML: &str = "__always_500_html__";
    /// A response that declares a body larger than the client's ceiling.
    const DECLARED_TOO_LARGE: &str = "__declared_too_large__";
    /// A chunked response larger than the ceiling, which declares no length.
    const CHUNKED_TOO_LARGE: &str = "__chunked_too_large__";

    #[derive(Clone)]
    struct Request {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: Value,
    }

    impl Request {
        fn header(&self, name: &str) -> &str {
            self.headers.get(name).map_or("", String::as_str)
        }
        /// `/youtubei/v1/<endpoint>?...` -> `<endpoint>`.
        fn endpoint(&self) -> &str {
            self.path
                .split("/youtubei/v1/")
                .nth(1)
                .and_then(|rest| rest.split('?').next())
                .unwrap_or("")
        }
        fn query(&self) -> &str {
            self.body.get("query").and_then(Value::as_str).unwrap_or("")
        }
        fn browse_id(&self) -> &str {
            self.body
                .get("browseId")
                .and_then(Value::as_str)
                .unwrap_or("")
        }
        fn continuation(&self) -> &str {
            self.body
                .get("continuation")
                .and_then(Value::as_str)
                .unwrap_or("")
        }
    }

    struct Response {
        status: u16,
        /// Extra headers, e.g. the `Set-Cookie` carrying visitor data.
        headers: Vec<(String, String)>,
        body: String,
        /// Overrides the `Content-Length` the server advertises, so a response
        /// can *declare* a body larger than it sends. Exercises the client's
        /// early size rejection without moving tens of megabytes through
        /// loopback.
        declared_length: Option<u64>,
        /// Send the body with `Transfer-Encoding: chunked` instead of a
        /// `Content-Length`. A chunked response has no declared length, which is
        /// what makes the client's streaming byte count the only bound.
        chunked: bool,
        /// Close the connection without answering at all: what a reset or a
        /// dropped connection looks like to the client, which is a transport
        /// error rather than any status.
        hang_up: bool,
    }

    impl Response {
        fn json(body: Value) -> Self {
            Self {
                status: 200,
                headers: Vec::new(),
                body: body.to_string(),
                declared_length: None,
                chunked: false,
                hang_up: false,
            }
        }
        fn error(status: u16) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: json!({ "error": { "message": "rejected by the test server" } }).to_string(),
                declared_length: None,
                chunked: false,
                hang_up: false,
            }
        }
        /// A non-JSON body with an explicit status, as an HTML block page or
        /// proxy error would be.
        fn text(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: body.into(),
                declared_length: None,
                chunked: false,
                hang_up: false,
            }
        }
        /// A chunked body: the client cannot learn its size from the headers.
        fn chunked(body: impl Into<String>) -> Self {
            Self {
                status: 200,
                headers: Vec::new(),
                body: body.into(),
                declared_length: None,
                chunked: true,
                hang_up: false,
            }
        }
        /// No response: the connection is closed as soon as the request is read.
        fn hang_up() -> Self {
            Self {
                hang_up: true,
                ..Self::text(0, "")
            }
        }
        /// A body that *declares* a length different from what it sends.
        fn declared_length(body: impl Into<String>, declared: u64) -> Self {
            Self {
                status: 200,
                headers: Vec::new(),
                body: body.into(),
                declared_length: Some(declared),
                chunked: false,
                hang_up: false,
            }
        }
    }

    type Handler = Box<dyn Fn(&Request) -> Response + Send + Sync>;

    /// Loopback HTTP server, routed by path.
    struct FakeYt {
        addr: String,
        requests: Arc<Mutex<Vec<Request>>>,
    }

    /// Bind a server, move its state into the accept thread, and hand back the
    /// handle tests use to inspect what was sent.
    ///
    /// Each connection is handled on its own thread so a panic in a route cannot
    /// take the accept loop down with it. That is not defensive padding: this
    /// server is shared by every test in the binary, so a died accept loop turns
    /// one handler bug into `ConnectionRefused` in unrelated tests, which is a
    /// far more confusing failure than the original panic.
    fn spawn(routes: HashMap<String, Handler>) -> FakeYt {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = format!("http://{}", listener.local_addr().expect("local addr"));
        let requests: Arc<Mutex<Vec<Request>>> = Arc::new(Mutex::new(Vec::new()));

        let (log, routes) = (requests.clone(), Arc::new(routes));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let (log, routes) = (log.clone(), routes.clone());
                let _ = std::thread::spawn(move || serve(stream, &log, &routes));
            }
        });

        FakeYt { addr, requests }
    }

    /// Read the requests seen so far, surviving a poisoned log.
    ///
    /// A route that panics while a test holds nothing still leaves the log
    /// poisoned if the panic happened during a `lock()`. Recovering the guard
    /// keeps that from turning into a second, misleading failure.
    fn logged(requests: &Mutex<Vec<Request>>) -> Vec<Request> {
        requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|r| Request {
                method: r.method.clone(),
                path: r.path.clone(),
                headers: r.headers.clone(),
                body: r.body.clone(),
            })
            .collect()
    }

    /// Read one request, write one response. Always answers — or, when the
    /// route asks for exactly that, closes the connection — so a test cannot
    /// hang waiting on a connection that was never replied to.
    fn serve(
        mut stream: TcpStream,
        log: &Mutex<Vec<Request>>,
        routes: &HashMap<String, Handler>,
    ) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_owned();
        let path = parts.next().unwrap_or("").to_owned();

        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }

        let mut raw = String::new();
        if let Some(len) = headers.get("content-length").and_then(|v| v.parse().ok()) {
            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf)?;
            raw = String::from_utf8_lossy(&buf).into_owned();
        }

        let request = Request {
            method,
            path,
            headers,
            body: serde_json::from_str(&raw).unwrap_or(Value::Null),
        };
        let route = request.path.split('?').next().unwrap_or("").to_owned();

        // Log and release before running the handler: this server is shared by
        // every test in the binary, so a handler that panics — or a future one
        // that reaches back into the log — must not be able to poison the lock
        // for everyone else.
        log.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request.clone());

        let response = match routes.get(&route) {
            Some(handler) => handler(&request),
            None => Response {
                status: 500,
                headers: Vec::new(),
                body: json!({ "error": { "message": format!("no route for {route}") } })
                    .to_string(),
                declared_length: None,
                chunked: false,
                hang_up: false,
            },
        };
        if response.hang_up {
            // Dropping the stream closes it with nothing written: the client
            // sees its request end without a response.
            return Ok(());
        }

        let reason = match response.status {
            200 => "OK",
            403 => "Forbidden",
            429 => "Too Many Requests",
            _ => "Error",
        };
        let mut head = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nConnection: close\r\n",
            response.status
        );
        if response.chunked {
            head.push_str("Transfer-Encoding: chunked\r\n");
        } else {
            let length = response
                .declared_length
                .unwrap_or(response.body.len() as u64);
            head.push_str("Content-Length: ");
            head.push_str(&length.to_string());
            head.push_str("\r\n");
        }
        for (name, value) in &response.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes())?;
        if response.chunked {
            // Write in chunks so the client has several streaming reads to count;
            // one giant write would also work but would let a reader that only
            // checks the first chunk look correct.
            for chunk in response.body.as_bytes().chunks(8192) {
                stream.write_all(format!("{:X}\r\n", chunk.len()).as_bytes())?;
                stream.write_all(chunk)?;
                stream.write_all(b"\r\n")?;
            }
            stream.write_all(b"0\r\n\r\n")?;
        } else {
            stream.write_all(response.body.as_bytes())?;
        }
        stream.flush()
    }

    /// The version the fake home page advertises; asserted on the innertube
    /// headers, so a change here is visible in one place.
    const CLIENT_VERSION: &str = "1.20250901.00.00";

    /// Home-page requests that should answer without a client version. Set by the
    /// H2 guard and decremented as it is spent; zero for every other test, so the
    /// shared server behaves exactly as it always did.
    static HOME_SCRAPE_FAILURES: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// Home-page requests that arrived without the consent cookie. Both scrapes
    /// of that page (visitor data and client version) must send it, so this
    /// stays zero for the whole test process.
    static HOME_WITHOUT_CONSENT: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// Home-page requests that should get no answer at all: the connection is
    /// closed, which is the transport failure either scrape can meet at a cold
    /// start. Decremented as it is spent; zero for every other test.
    static HOME_HANG_UPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// The home-page requests the fake server has seen so far.
    fn home_requests(fake: &FakeYt) -> usize {
        logged(&fake.requests)
            .iter()
            .filter(|r| r.method == "GET" && r.path == "/")
            .count()
    }

    fn home_html() -> String {
        format!(
            r#"<script>window["ytcfg"].set({{"INNERTUBE_CONTEXT_CLIENT_VERSION":"{CLIENT_VERSION}"}});</script>"#
        )
    }

    /// One `musicResponsiveListItemRenderer` row.
    fn track_row(id: &str, title: &str, artist: &str) -> Value {
        json!({
            "musicResponsiveListItemRenderer": {
                "playlistItemData": { "videoId": id },
                "flexColumns": [
                    { "musicResponsiveListItemFlexColumnRenderer": {
                        "text": { "runs": [{ "text": title }] } } },
                    { "musicResponsiveListItemFlexColumnRenderer": {
                        "text": { "runs": [
                            { "text": "Song" }, { "text": " • " },
                            { "text": artist, "navigationEndpoint": { "browseEndpoint": { "browseId": "UCartist" } } },
                            { "text": " • " }, { "text": "3:00" }
                        ] } } }
                ],
                "fixedColumns": [{ "musicResponsiveListItemFixedColumnRenderer": {
                    "text": { "runs": [{ "text": "3:00" }] } } }]
            }
        })
    }

    /// The same row typed `MUSIC_VIDEO_TYPE_UGC`: a user upload the parser drops
    /// on the strength of the type alone, however clean its title is.
    fn ugc_row(id: &str) -> Value {
        let mut row = track_row(id, "A User Upload", "Some Channel");
        row["musicResponsiveListItemRenderer"]["overlay"] = json!({
            "musicItemThumbnailOverlayRenderer": { "content": { "musicPlayButtonRenderer": {
                "playNavigationEndpoint": { "watchEndpoint": {
                    "videoId": id,
                    "watchEndpointMusicSupportedConfigs": { "watchEndpointMusicConfig": {
                        "musicVideoType": "MUSIC_VIDEO_TYPE_UGC"
                    } }
                } }
            } } }
        });
        row
    }

    /// A row badged "Video": dropped by the badge, which is the other reason a
    /// page can carry rows and yield no tracks.
    fn video_row(id: &str) -> Value {
        let mut row = track_row(id, "A Music Video", "Some Artist");
        row["musicResponsiveListItemRenderer"]["flexColumns"][1]
            ["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][0]["text"] =
            json!("Video");
        row
    }

    /// How many requests have been counted under `key` before this one.
    ///
    /// The planned-failure routes are keyed by a query or token unique to the
    /// call that uses it, so a count is one test's own however the tests are
    /// scheduled, and survives a re-run in the same process.
    fn times_served(key: &str) -> usize {
        static SERVED: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
        let mut served = SERVED
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = served.entry(key.to_owned()).or_insert(0);
        *count += 1;
        *count - 1
    }

    /// A search query whose first requests are answered according to `plan`,
    /// one comma-separated step per request, and normally after that.
    ///
    /// A step is a status to fail with, `hangup` to close the connection
    /// without answering, or `ok` to let that request through to the usual
    /// handling (which is how a visitor rejection is put *before* a planned
    /// failure). A trailing `*` repeats the last step for good: a failure that
    /// never clears. "Fails, then works" is the shape of every transient
    /// failure, and what the retry has to be tested against.
    fn planned_query(plan: &str) -> String {
        format!("{PLAN_PREFIX}{plan}:{}", tx())
    }

    /// Marks a [`planned_query`].
    const PLAN_PREFIX: &str = "__plan:";

    /// The failure a [`planned_query`] has planned for this request, if any.
    fn planned_failure(query: &str) -> Option<Response> {
        let steps: Vec<&str> = query
            .strip_prefix(PLAN_PREFIX)?
            .split(':')
            .next()?
            .split(',')
            .collect();
        let step = match steps.get(times_served(query)) {
            Some(step) => step.trim_end_matches('*'),
            None => steps.last()?.strip_suffix('*')?,
        };
        match step {
            "ok" => None,
            "hangup" => Some(Response::hang_up()),
            status => Some(Response::error(status.parse().ok()?)),
        }
    }

    /// The search requests the fake server has seen for `query`.
    fn searches_for(fake: &FakeYt, query: &str) -> Vec<Request> {
        logged(&fake.requests)
            .into_iter()
            .filter(|r| r.endpoint() == "search" && r.query() == query)
            .collect()
    }

    /// Requests the "stuck" route has served for its own token.
    static STUCK_SERVED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Identical tokens the "stuck" route serves before it stops cooperating and
    /// hands out a real track. A walk that keeps following a token which never
    /// advances therefore ends holding a track, and the test that says it must
    /// hold nothing fails — rather than hanging the suite until the harness
    /// gives up.
    const STUCK_TOKEN_LIMIT: usize = 5;

    /// Fruitless pages the "endless" route serves, each with a *fresh* token,
    /// before a real track finally arrives. Higher than any cap a `playlist`
    /// call should follow, so a missing budget is visible as that track being
    /// reached — and as this many requests — rather than as a hang.
    const ENDLESS_FILTERED_PAGES: usize = 40;

    /// A playlist page: a named header, some rows, and optionally a continuation
    /// token. Rows and a token coexist on a real page — the shape the guard in
    /// `playlist` exists for is a page with a token but *no* rows, expressed by
    /// passing an empty `rows`.
    fn playlist_page(name: &str, rows: Vec<Value>, continuation: Option<&str>) -> Value {
        let mut section = json!({
            "contents": [{ "musicPlaylistShelfRenderer": { "contents": rows } }]
        });
        if let Some(token) = continuation {
            section["continuations"] =
                json!([{ "nextContinuationData": { "continuation": token } }]);
        }
        json!({
            "header": { "musicResponsiveHeaderRenderer": { "title": { "runs": [{ "text": name }] } } },
            "contents": { "twoColumnBrowseResultsRenderer": { "tabs": [{ "tabRenderer": {
                "content": { "sectionListRenderer": section } } }] } }
        })
    }

    /// The element a list of rows ends with while more remain, as recorded live
    /// on 2026-11-27 (see `parse::continuation_item_token`).
    fn continuation_element(token: &str) -> Value {
        json!({ "continuationItemRenderer": {
            "continuationEndpoint": { "continuationCommand": {
                "request": "CONTINUATION_REQUEST_TYPE_BROWSE",
                "token": token
            } },
            "trigger": "CONTINUATION_TRIGGER_ON_ITEM_PRESCAN_VISIBLE"
        } })
    }

    /// A long playlist's first page in the recorded layout: the shelf lists its
    /// rows and then the element carrying the next-rows token, and the section
    /// list offers a token of its own that does *not* load more tracks.
    fn shelf_paginated_first_page(tx: &str) -> Value {
        json!({ "contents": { "twoColumnBrowseResultsRenderer": {
            "secondaryContents": { "sectionListRenderer": {
                "contents": [{ "musicPlaylistShelfRenderer": { "contents": [
                    track_row(&format!("h{tx}-1"), "Track 1", "A"),
                    track_row(&format!("h{tx}-2"), "Track 2", "A"),
                    continuation_element(&format!("{tx}:shelf-2")),
                ] } }],
                "continuations": [{ "nextContinuationData": {
                    "continuation": format!("{tx}:section-list")
                } }]
            } },
            "tabs": [{ "tabRenderer": { "content": { "sectionListRenderer": { "contents": [{
                "musicResponsiveHeaderRenderer": {
                    "title": { "runs": [{ "text": "Shelf Pagination" }] } }
            }] } } } }]
        } } })
    }

    /// The response to a shelf token: no header and no `contents`, only the
    /// rows to append and — while more remain — the next token after them.
    fn appended_page(rows: Vec<Value>, next: Option<&str>) -> Value {
        let mut items = rows;
        if let Some(token) = next {
            items.push(continuation_element(token));
        }
        json!({ "onResponseReceivedActions": [{
            "appendContinuationItemsAction": { "continuationItems": items }
        }] })
    }

    /// A per-call id, so each `playlist` invocation gets its own story. Cargo
    /// runs tests concurrently and the browse route is shared, so two tests
    /// following "the" pagination path would otherwise interleave.
    fn tx() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    }

    /// Three pages of rows, tied together by `tx` so the ids are unique to the
    /// call that asked for them.
    fn paginated_playlist(tx: u128) -> Value {
        let row = |n: usize| track_row(&format!("p{tx}-{n}"), &format!("Track {n}"), "A");
        playlist_page(
            "Pagination Test",
            vec![row(1), row(2)],
            Some(&format!("{tx}:page-2")),
        )
    }

    fn paginated_playlist_continuation(tx: u128, token: &str) -> Value {
        let row = |n: usize| track_row(&format!("p{tx}-{n}"), &format!("Track {n}"), "A");
        if token.ends_with("page-2") {
            playlist_page(
                "Pagination Test",
                vec![row(3), row(4), row(5)],
                Some(&format!("{tx}:page-3")),
            )
        } else {
            playlist_page("Pagination Test", vec![row(6), row(7)], None)
        }
    }

    /// The server every client test in this process talks to.
    ///
    /// One instance, because the client-version cache and the visitor pool are
    /// process-global: pointing them at a second host mid-run would be wrong.
    fn server() -> &'static FakeYt {
        static SERVER: OnceLock<FakeYt> = OnceLock::new();
        SERVER.get_or_init(|| {
            let mut routes: HashMap<String, Handler> = HashMap::new();

            routes.insert(
                "/".to_owned(),
                Box::new(|request: &Request| {
                    if !request.header("cookie").contains("SOCS=") {
                        HOME_WITHOUT_CONSENT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    if HOME_HANG_UPS
                        .fetch_update(
                            std::sync::atomic::Ordering::SeqCst,
                            std::sync::atomic::Ordering::SeqCst,
                            |left| left.checked_sub(1),
                        )
                        .is_ok()
                    {
                        return Response::hang_up();
                    }
                    // A planned failure answers a page with no version in it, so
                    // the scrape returns nothing. Every other test leaves the
                    // counter at zero and gets the versioned page.
                    let failing = HOME_SCRAPE_FAILURES
                        .fetch_update(
                            std::sync::atomic::Ordering::SeqCst,
                            std::sync::atomic::Ordering::SeqCst,
                            |left| left.checked_sub(1),
                        )
                        .is_ok();
                    Response {
                        status: 200,
                        // `identity::fetch` reads visitor data from this cookie
                        // before scraping the HTML, so it is what fills the pool.
                        headers: vec![(
                            "Set-Cookie".to_owned(),
                            format!("__Secure-YEC={HOME_VISITOR}; Path=/; Secure"),
                        )],
                        body: if failing {
                            "<html></html>".to_owned()
                        } else {
                            home_html()
                        },
                        declared_length: None,
                        chunked: false,
                        hang_up: false,
                    }
                }),
            );

            routes.insert(
                "/youtubei/v1/search".to_owned(),
                Box::new(|req: &Request| {
                    // Checked before the visitor: a planned failure is about
                    // the request, whichever id it carries.
                    if let Some(failure) = planned_failure(req.query()) {
                        return failure;
                    }
                    match req.query() {
                        ALWAYS_429 => Response::error(429),
                        ALWAYS_400 => Response::error(400),
                        ALWAYS_403 => Response::error(403),
                        ALWAYS_403_HTML => {
                            Response::text(403, "<html><body>Forbidden</body></html>")
                        }
                        ALWAYS_500_HTML => {
                            Response::text(500, "upstream failed: please retry later")
                        }
                        DECLARED_TOO_LARGE => {
                            Response::declared_length("{}", MAX_RESPONSE_BYTES + 1)
                        }
                        CHUNKED_TOO_LARGE => Response::chunked(
                            "x".repeat(
                                usize::try_from(MAX_RESPONSE_BYTES).map_or(0, |cap| cap * 3),
                            ),
                        ),
                        _ if req.header("x-goog-eom-visitor-id") == REJECTED_VISITOR => {
                            Response::error(403)
                        }
                        _ => Response::json(json!({
                            "contents": { "tabbedSearchResultsRenderer": { "tabs": [{ "tabRenderer": {
                                "content": { "sectionListRenderer": { "contents": [{
                                    "itemSectionRenderer": { "contents": [
                                        track_row("s1", "Blinding Lights", "The Weeknd")
                                    ] }
                                }] } } } }] } }
                        })),
                    }
                }),
            );

            routes.insert(
                "/youtubei/v1/browse".to_owned(),
                Box::new(|req: &Request| {
                    let id = req.browse_id();
                    let token = req.continuation();

                    // One audio row, then a continuation whose page carries no
                    // rows at all, then a page that does carry one. An itemless
                    // page is a dead end, so the last page must never be reached —
                    // and because it holds a real track, a walk that wrongly keeps
                    // going fails an assertion in
                    // `playlist_pagination_stops_when_a_page_carries_no_items`
                    // instead of looping.
                    if id.contains("degenerate") {
                        return Response::json(playlist_page(
                            "Degenerate",
                            vec![track_row("degenerate-first", "First", "A")],
                            Some("loop"),
                        ));
                    }
                    if token == "loop" {
                        return Response::json(playlist_page(
                            "Degenerate",
                            Vec::new(),
                            Some("loop-2"),
                        ));
                    }
                    if token == "loop-2" {
                        return Response::json(playlist_page(
                            "Degenerate",
                            vec![track_row("degenerate-late", "Late Track", "A")],
                            None,
                        ));
                    }
                    // A page whose rows are all filtered out, sitting between two
                    // pages of audio: the walk must not stop at it.
                    if let Some(tx) = id
                        .strip_prefix("VL")
                        .unwrap_or(id)
                        .strip_prefix("PLtest_filtered_")
                    {
                        return Response::json(playlist_page(
                            "Filtered",
                            vec![
                                track_row(&format!("f{tx}-1"), "Kept", "A"),
                                ugc_row(&format!("f{tx}-ugc-1")),
                            ],
                            Some(&format!("{tx}:filtered-1")),
                        ));
                    }
                    if let Some(tx) = token.strip_suffix(":filtered-1") {
                        return Response::json(playlist_page(
                            "Filtered",
                            vec![
                                ugc_row(&format!("f{tx}-ugc-2")),
                                video_row(&format!("f{tx}-vid-3")),
                            ],
                            Some(&format!("{tx}:filtered-2")),
                        ));
                    }
                    if let Some(tx) = token.strip_suffix(":filtered-2") {
                        return Response::json(playlist_page(
                            "Filtered",
                            vec![track_row(&format!("f{tx}-2"), "Kept Too", "A")],
                            None,
                        ));
                    }
                    // A page whose rows are all filtered *and* whose token does
                    // not advance. After `STUCK_TOKEN_LIMIT` identical tokens the
                    // route hands out a real track, so a missing no-advance guard
                    // fails `playlist_pagination_stops_when_a_filtered_page_does_not_advance`
                    // rather than spinning.
                    if id.contains("PLtest_stuck") {
                        return Response::json(playlist_page(
                            "Stuck",
                            vec![ugc_row("stuck-ugc")],
                            Some("stuck"),
                        ));
                    }
                    if token == "stuck" {
                        let served = STUCK_SERVED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        return Response::json(if served < STUCK_TOKEN_LIMIT {
                            playlist_page("Stuck", vec![ugc_row("stuck-ugc")], Some("stuck"))
                        } else {
                            playlist_page("Stuck", vec![track_row("stuck-late", "Late", "A")], None)
                        });
                    }
                    // A playlist with an unbounded run of *fruitless* pages: every
                    // one carries a UGC row only, and every one hands out a fresh
                    // token, so neither the itemless guard nor the no-advance guard
                    // can end the walk. The run stops after
                    // `ENDLESS_FILTERED_PAGES`, where a real track arrives, so a
                    // walk that follows every token is caught by an assertion in
                    // `playlist_pagination_bounds_a_run_of_fruitless_pages`
                    // instead of running until the harness gives up.
                    if let Some(tx) = id
                        .strip_prefix("VL")
                        .unwrap_or(id)
                        .strip_prefix("PLtest_endless_")
                    {
                        return Response::json(playlist_page(
                            "Endless",
                            vec![ugc_row(&format!("e{tx}-ugc-0"))],
                            Some(&format!("{tx}:endless-1")),
                        ));
                    }
                    if let Some((tx, n)) = token.split_once(":endless-") {
                        if let Ok(n) = n.parse::<usize>() {
                            return Response::json(if n < ENDLESS_FILTERED_PAGES {
                                playlist_page(
                                    "Endless",
                                    vec![ugc_row(&format!("e{tx}-ugc-{n}"))],
                                    Some(&format!("{tx}:endless-{}", n + 1)),
                                )
                            } else {
                                playlist_page(
                                    "Endless",
                                    vec![track_row(&format!("e{tx}-late"), "Late", "A")],
                                    None,
                                )
                            });
                        }
                    }
                    // A page whose continuation token never advances, but whose
                    // rows are real audio: the walk has to stop *and* keep what
                    // the page already carried. The route hands out one track on
                    // each of its two pages, both under the same token, so a walk
                    // that drops the second page's row fails
                    // `playlist_keeps_the_tracks_of_a_page_whose_token_stops_advancing`.
                    if let Some(tx) = id
                        .strip_prefix("VL")
                        .unwrap_or(id)
                        .strip_prefix("PLtest_same_token_")
                    {
                        return Response::json(playlist_page(
                            "Same Token",
                            vec![track_row(&format!("s{tx}-1"), "First", "A")],
                            Some("same-token"),
                        ));
                    }
                    if token == "same-token" {
                        return Response::json(playlist_page(
                            "Same Token",
                            vec![track_row("s-late", "Second", "A")],
                            Some("same-token"),
                        ));
                    }
                    // A long playlist in the layout recorded live: the shelf's own
                    // token leads through two appended pages to the end, while
                    // the section list's token leads to the response with no
                    // rows that the real one answers with. A walk that follows
                    // the wrong token therefore stops at two tracks, and
                    // `playlist_follows_the_shelf_continuation_through_appended_pages`
                    // sees both the missing tracks and the request.
                    if let Some(tx) = id
                        .strip_prefix("VL")
                        .unwrap_or(id)
                        .strip_prefix("PLtest_shelf_")
                    {
                        return Response::json(shelf_paginated_first_page(tx));
                    }
                    if let Some(tx) = token.strip_suffix(":shelf-2") {
                        return Response::json(appended_page(
                            vec![
                                track_row(&format!("h{tx}-3"), "Track 3", "A"),
                                track_row(&format!("h{tx}-4"), "Track 4", "A"),
                            ],
                            Some(&format!("{tx}:shelf-3")),
                        ));
                    }
                    if let Some(tx) = token.strip_suffix(":shelf-3") {
                        return Response::json(appended_page(
                            vec![track_row(&format!("h{tx}-5"), "Track 5", "A")],
                            None,
                        ));
                    }
                    if token.ends_with(":section-list") {
                        return Response::json(json!({ "trackingParams": "x" }));
                    }
                    // A playlist whose second page fails once — with a 500, or
                    // by the connection being dropped — and then answers. The
                    // failure is counted per token, so it belongs to the call
                    // that follows that token.
                    for (kind, failure) in [("flaky500", "500"), ("flakyhangup", "hangup")] {
                        if let Some(tx) = id
                            .strip_prefix("VL")
                            .unwrap_or(id)
                            .strip_prefix(&format!("PLtest_{kind}_"))
                        {
                            return Response::json(playlist_page(
                                "Flaky",
                                vec![track_row(&format!("k{tx}-1"), "First", "A")],
                                Some(&format!("{tx}:{kind}-2")),
                            ));
                        }
                        if let Some(tx) = token.strip_suffix(&format!(":{kind}-2")) {
                            if times_served(token) == 0 {
                                return match failure {
                                    "hangup" => Response::hang_up(),
                                    _ => Response::error(500),
                                };
                            }
                            return Response::json(playlist_page(
                                "Flaky",
                                vec![track_row(&format!("k{tx}-2"), "Second", "A")],
                                None,
                            ));
                        }
                    }
                    // `playlist()` requests `VL<id>`, so the prefix is stripped
                    // before matching.
                    if let Some(tx) = id
                        .strip_prefix("VL")
                        .unwrap_or(id)
                        .strip_prefix("PLtest_pagination_")
                    {
                        return Response::json(paginated_playlist(tx.parse().unwrap_or(0)));
                    }
                    // Continuations carry no browseId, so the transaction is
                    // parsed back out of the token this test handed out.
                    if token.contains("page-") {
                        let tx = token
                            .split(':')
                            .next()
                            .and_then(|t| t.parse().ok())
                            .unwrap_or(0);
                        return Response::json(paginated_playlist_continuation(tx, token));
                    }
                    if id.starts_with("MPREb_") {
                        return Response::json(json!({
                            "header": { "musicResponsiveHeaderRenderer": {
                                "title": { "runs": [{ "text": "Test Album" }] } } },
                            "contents": { "twoColumnBrowseResultsRenderer": {
                                "secondaryContents": { "sectionListRenderer": { "contents": [{
                                    "musicShelfRenderer": { "contents": [
                                        track_row("a1", "Album Song", "A")
                                    ] } }] } } } }
                        }));
                    }
                    Response::json(json!({
                        "header": { "musicImmersiveHeaderRenderer": {
                            "title": { "runs": [{ "text": "Test Artist" }] } } },
                        "contents": { "singleColumnBrowseResultsRenderer": { "tabs": [{ "tabRenderer": {
                            "content": { "sectionListRenderer": { "contents": [{
                                "musicShelfRenderer": { "contents": [
                                    track_row("ar1", "Artist Song", "A")
                                ] }
                            }] } } } }] } }
                    }))
                }),
            );

            let fake = spawn(routes);
            // Point the client at it. `set_home_for_test` takes the first value
            // it is given, so this stays consistent for the process.
            context::set_home_for_test(&fake.addr);
            fake
        })
    }

    /// Make `id` the visitor the next request goes out with.
    ///
    /// Seeding the pool rather than overriding the lookup: the retry path is
    /// exactly what these tests are about, and an override would bypass it.
    fn seed_visitor(id: &str) {
        identity::seed_pool_for_test(&[id]);
    }

    /// Serialises the tests in this module. Held by **every** test here.
    ///
    /// Two pieces of process-global state are shared: the request log, and the
    /// visitor pool that decides which id goes out. A test that seeds the pool
    /// therefore cannot run alongside any other test that makes a request —
    /// including one that does not care about the visitor id, because its lookup
    /// would consume the seeded value. That is exactly how
    /// `the_request_carries_the_context_object_and_innertube_headers` first
    /// became an intermittent failure: it seeded an id, and a concurrent test's
    /// request took it, so the assertion saw `HOME_VISITOR` instead.
    ///
    /// So the rule is blunt on purpose — take the gate, and hold it for the whole
    /// test. These tests are milliseconds each and the client is I/O-bound, so
    /// serialising them costs nothing that matters, and it removes a class of
    /// failure that is otherwise very hard to read. Blocks rather than fails:
    /// they are independent, they just each need the shared state to themselves.
    ///
    /// Cargo runs test functions on parallel threads by default, so this is not
    /// hypothetical. The gate itself lives in `identity` because `identity`'s
    /// tests touch the same pool with a different lock; a gate that only covered
    /// this module left the pair green by scheduling luck.
    async fn visitor_gate() -> tokio::sync::MutexGuard<'static, ()> {
        identity::pool_gate().lock().await
    }

    fn client() -> Client {
        server();
        Client::new().expect("client")
    }

    /// H1's regression guard, end to end: the first 403 must produce a *second*
    /// request carrying a different visitor id, and that request must succeed.
    ///
    /// Before the fix, `ban` left the id in the pool *and* `visitor_data` handed
    /// out a pooled id without consulting `banned`, so the retry re-selected the
    /// id it had just banned and the whole metadata surface died for the life of
    /// the process. `identity.rs` has unit tests for the eviction itself; this
    /// one proves the retry loop actually recovers.
    ///
    /// Note the two halves mask each other: reverting *either* alone leaves this
    /// test passing, because eviction alone stops a banned id being handed back
    /// and the `banned` filter alone does too. It takes both to reproduce the
    /// original defect, which is the honest scope of the guard — verified by
    /// reverting both and watching this report
    /// `["visitor-that-gets-403", "visitor-that-gets-403"]`.
    #[tokio::test]
    async fn a_rejected_visitor_is_rotated_and_the_request_retried() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        // A query unique to this call, so the assertion below is about *these*
        // requests and stays correct if the test is re-run in the same process
        // (cargo's `--rerun-failed`, or a retry harness).
        let query = format!("rotation-{}", tx());
        seed_visitor(REJECTED_VISITOR);
        // No un-seeding afterwards: the client bans this id on the 403 and
        // fetches a fresh one, which is the behaviour under test.
        let outcome = c.search_tracks(&query).await;

        let sent: Vec<String> = logged(&fake.requests)
            .iter()
            .filter(|r| r.endpoint() == "search" && r.query() == query)
            .map(|r| r.header("x-goog-eom-visitor-id").to_owned())
            .collect();
        // Asserted as one value so a failure reports the whole sequence.
        assert_eq!(
            (
                sent,
                outcome
                    .as_ref()
                    .map(std::vec::Vec::len)
                    .map_err(ToString::to_string)
            ),
            (
                vec![REJECTED_VISITOR.to_owned(), HOME_VISITOR.to_owned()],
                Ok(1)
            ),
            "expected the seeded id, then a freshly fetched one"
        );
    }

    #[tokio::test]
    async fn the_request_carries_the_context_object_and_innertube_headers() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();
        seed_visitor("visitor-for-context-test");

        // A query unique to this test, so its request can be picked out of the
        // shared log. Taking "the latest search" instead is how this test first
        // failed: another test's request landed after it.
        const QUERY: &str = "blinding lights";
        c.search_tracks(QUERY).await.expect("search");

        let reqs = logged(&fake.requests);
        let search = reqs
            .iter()
            .find(|r| r.endpoint() == "search" && r.query() == QUERY)
            .expect("a search request for this test's query");

        assert_eq!(search.method, "POST");
        assert_eq!(search.header("content-type"), "application/json");
        assert_eq!(search.header("x-youtube-client-name"), CLIENT_NAME_ID);
        assert_eq!(
            search.header("x-youtube-client-version"),
            CLIENT_VERSION,
            "the version scraped from the home page"
        );
        assert_eq!(
            search.header("x-goog-eom-visitor-id"),
            "visitor-for-context-test"
        );
        assert!(search.header("origin").starts_with("http://127.0.0.1"));
        assert!(search.header("referer").starts_with("http://127.0.0.1"));
        assert!(
            search.header("cookie").contains("SOCS="),
            "the consent cookie must be sent"
        );

        let client_ctx = search
            .body
            .pointer("/context/client")
            .expect("context.client");
        assert_eq!(client_ctx["clientName"], context::CLIENT_NAME);
        assert_eq!(client_ctx["visitorData"], "visitor-for-context-test");
        assert_eq!(client_ctx["hl"], "en");
        assert_eq!(search.body["query"], QUERY);
        assert!(
            search.body["params"].is_string(),
            "a filtered search must send params"
        );
    }

    /// A failure that never clears is repeated exactly once, and the caller is
    /// told what it would have been told without the retry.
    ///
    /// This was `only_a_403_is_retried`, which pinned one attempt for a 429. A
    /// 429 is the server saying "not now", so it now gets the one transient
    /// retry — and the bound is the point: two requests, never a loop.
    #[tokio::test]
    async fn a_persistent_429_is_retried_once_and_then_reported() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        let err = c
            .search_tracks(ALWAYS_429)
            .await
            .expect_err("a 429 must not be treated as success");
        match err {
            Error::Api { status, .. } => assert_eq!(status, 429),
            other => panic!("expected Error::Api, got {other:?}"),
        }

        assert_eq!(
            searches_for(fake, ALWAYS_429).len(),
            2,
            "one retry is the whole budget"
        );
    }

    /// A 4xx other than 429 is the server's verdict on the request itself:
    /// sending it again would only fetch the same answer.
    #[tokio::test]
    async fn a_client_error_other_than_429_is_not_retried() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        let err = c
            .search_tracks(ALWAYS_400)
            .await
            .expect_err("a 400 must fail");
        match err {
            Error::Api { status, .. } => assert_eq!(status, 400),
            other => panic!("expected Error::Api, got {other:?}"),
        }

        assert_eq!(searches_for(fake, ALWAYS_400).len(), 1);
    }

    /// B11: a failure of the moment is not the answer.
    ///
    /// One 5xx or 429 used to fail the whole command, although the same request
    /// a moment later is answered. Each status here fails once and then clears:
    /// the data comes back, and it took exactly two requests.
    #[tokio::test]
    async fn a_transient_status_is_retried_and_the_data_returned() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        for status in ["500", "502", "503", "429"] {
            let query = planned_query(status);
            let tracks = c
                .search_tracks(&query)
                .await
                .unwrap_or_else(|e| panic!("a single {status} must be retried: {e}"));
            assert_eq!(tracks.len(), 1, "after a {status}");
            assert_eq!(
                searches_for(fake, &query).len(),
                2,
                "the failed request and its one retry, after a {status}"
            );
        }
    }

    /// The same for a transport failure: the connection is closed without an
    /// answer, as a reset or a reaped keep-alive connection looks from here.
    #[tokio::test]
    async fn a_dropped_connection_is_retried_and_the_data_returned() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        let query = planned_query("hangup");
        let tracks = c
            .search_tracks(&query)
            .await
            .expect("one dropped connection must be retried");
        assert_eq!(tracks.len(), 1);
        assert_eq!(searches_for(fake, &query).len(), 2);
    }

    /// A request that timed out is not repeated. It has already used the whole
    /// wait the client allows, in front of a user looking at a spinner; the
    /// failures worth one repeat are the ones that fail fast (a reset, a
    /// refused connection, a 5xx).
    #[tokio::test]
    async fn a_timed_out_request_is_not_transient() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let addr = listener.local_addr().expect("the bound address");
        // Accept the connection and hold it open without ever answering.
        let hold = std::thread::spawn(move || {
            let connection = listener.accept();
            std::thread::sleep(std::time::Duration::from_millis(500));
            drop(connection);
        });
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .expect("build a client");
        let error = http
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect_err("the server never answers");
        assert!(error.is_timeout(), "expected a timeout, got {error:?}");
        assert!(
            !super::is_transient(&Error::Http(error)),
            "a timeout must not be retried"
        );
        hold.join().expect("the holding thread");
    }

    /// A transport failure that never clears: two requests, then the error.
    #[tokio::test]
    async fn a_persistent_transport_failure_is_retried_once_and_then_reported() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        let query = planned_query("hangup*");
        let err = c
            .search_tracks(&query)
            .await
            .expect_err("a connection that is always dropped must fail");
        assert!(
            matches!(err, Error::Http(_)),
            "a transport failure stays a transport failure: {err:?}"
        );
        assert_eq!(
            searches_for(fake, &query).len(),
            2,
            "one retry is the whole budget"
        );
    }

    /// When the retry fails too, the caller gets the *first* failure — the one
    /// a request without a retry would have reported — not whatever the retry
    /// happened to end on.
    #[tokio::test]
    async fn a_failed_retry_reports_the_original_error() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        // Dropped connection first, then a 503 for the retry.
        let query = planned_query("hangup,503");
        let err = c.search_tracks(&query).await.expect_err("both fail");
        assert!(
            matches!(err, Error::Http(_)),
            "expected the first failure (the dropped connection), got {err:?}"
        );

        // And the other way round.
        let query = planned_query("503,hangup");
        let err = c.search_tracks(&query).await.expect_err("both fail");
        match err {
            Error::Api { status, .. } => assert_eq!(status, 503),
            other => panic!("expected the first failure (the 503), got {other:?}"),
        }
        assert_eq!(searches_for(fake, &query).len(), 2);
    }

    /// The transient retry and the visitor rotation are separate budgets: using
    /// one must not use up the other, in either order.
    ///
    /// Before the retry existed the only repeat was the rotation, so "at most
    /// two requests" and "one rotation" were the same sentence. They are not
    /// any more, and a shared counter would make a reset connection cost a
    /// request its rotation (or a rejected visitor cost it its retry).
    #[tokio::test]
    async fn the_transient_retry_does_not_spend_the_visitor_rotation() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();
        let visitors = |query: &str| -> Vec<String> {
            searches_for(fake, query)
                .iter()
                .map(|r| r.header("x-goog-eom-visitor-id").to_owned())
                .collect()
        };

        // A 500, then (retried) a rejected visitor, then (rotated) success.
        seed_visitor(REJECTED_VISITOR);
        let query = planned_query("500");
        let tracks = c.search_tracks(&query).await.expect("retry, then rotation");
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            visitors(&query),
            [REJECTED_VISITOR, REJECTED_VISITOR, HOME_VISITOR],
            "the retry repeats the request as it was; the 403 then rotates the visitor"
        );

        // A rejected visitor, then (rotated) a 500, then (retried) success.
        seed_visitor(REJECTED_VISITOR);
        let query = planned_query("ok,500");
        let tracks = c.search_tracks(&query).await.expect("rotation, then retry");
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            visitors(&query),
            [REJECTED_VISITOR, HOME_VISITOR, HOME_VISITOR]
        );
    }

    /// Three requests is the ceiling whatever goes wrong: one rotation and one
    /// retry, and then the call ends.
    #[tokio::test]
    async fn a_call_never_makes_more_than_three_requests() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        // Rejected visitor, then a 500 that does not clear.
        seed_visitor(REJECTED_VISITOR);
        let query = planned_query("ok,500*");
        let err = c
            .search_tracks(&query)
            .await
            .expect_err("the 500 never clears");
        match err {
            Error::Api { status, .. } => assert_eq!(status, 500),
            other => panic!("expected Error::Api, got {other:?}"),
        }
        assert_eq!(searches_for(fake, &query).len(), 3);
    }

    /// B11's other half: one failed continuation request used to throw away
    /// every page already fetched — up to hundreds of tracks — because the
    /// failure ended the whole `playlist` call. With the retry the walk carries
    /// on, for a failing status and for a dropped connection alike.
    #[tokio::test]
    async fn a_playlist_whose_second_page_fails_once_still_imports_completely() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        for kind in ["flaky500", "flakyhangup"] {
            let tx = tx();
            let playlist = c
                .playlist(&format!("PLtest_{kind}_{tx}"), 50)
                .await
                .unwrap_or_else(|e| {
                    panic!("{kind}: one failed page must not fail the import: {e}")
                });
            let expected = [format!("k{tx}-1"), format!("k{tx}-2")];
            assert_eq!(
                playlist
                    .tracks
                    .iter()
                    .map(|t| t.id.as_str())
                    .collect::<Vec<_>>(),
                expected.iter().map(String::as_str).collect::<Vec<_>>(),
                "{kind}: both pages, the second after its retry"
            );

            let token = format!("{tx}:{kind}-2");
            let followed = logged(&fake.requests)
                .iter()
                .filter(|r| r.continuation() == token)
                .count();
            assert_eq!(followed, 2, "{kind}: the failed request and its one retry");
        }
    }

    #[tokio::test]
    async fn a_403_on_every_attempt_reports_forbidden() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        let err = c
            .search_tracks(ALWAYS_403)
            .await
            .expect_err("a permanent 403 must fail");
        match err {
            Error::Api { status, message } => {
                assert_eq!(status, 403);
                assert!(
                    message.contains("rotating"),
                    "the give-up path should say the rotation was exhausted: {message}"
                );
            }
            other => panic!("expected Error::Api, got {other:?}"),
        }

        let attempts = logged(&fake.requests)
            .iter()
            .filter(|r| r.endpoint() == "search" && r.query() == ALWAYS_403)
            .count();
        assert_eq!(attempts, 2, "the retry budget is one extra attempt");
    }

    #[tokio::test]
    async fn playlist_pagination_follows_continuations_up_to_the_limit() {
        let _gate = visitor_gate().await;
        let c = client();
        let tx = tx();
        let playlist = c
            .playlist(&format!("PLtest_pagination_{tx}"), 7)
            .await
            .expect("playlist");

        assert_eq!(playlist.name, "Pagination Test");
        let expected: Vec<String> = (1..=7).map(|n| format!("p{tx}-{n}")).collect();
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            expected.iter().map(String::as_str).collect::<Vec<_>>(),
            "three pages followed, in order"
        );
    }

    #[tokio::test]
    async fn playlist_pagination_truncates_at_the_limit() {
        let _gate = visitor_gate().await;
        let c = client();
        let tx = tx();
        let playlist = c
            .playlist(&format!("PLtest_pagination_{tx}"), 3)
            .await
            .expect("playlist");
        let expected: Vec<String> = (1..=3).map(|n| format!("p{tx}-{n}")).collect();
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            expected.iter().map(String::as_str).collect::<Vec<_>>(),
            "stops mid-page at the limit rather than taking the whole page"
        );
    }

    /// B5, end to end: a playlist longer than one page imports whole.
    ///
    /// The layout is the one recorded live on 2026-11-27. The first page's
    /// shelf ends with an element carrying the next-rows token, each response
    /// to such a token is a list of rows to append (ending with the next token
    /// while more remain), and the first page's section list carries a second
    /// token that loads no tracks. The walk used to read only that second one,
    /// so it made one request, got no rows, and returned the first page as the
    /// whole playlist — 100 of 150 tracks for an artist's "all songs" list, with
    /// no error to show for it.
    #[tokio::test]
    async fn playlist_follows_the_shelf_continuation_through_appended_pages() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();
        let tx = tx();
        let playlist = c
            .playlist(&format!("PLtest_shelf_{tx}"), 50)
            .await
            .expect("playlist");

        assert_eq!(playlist.name, "Shelf Pagination");
        let expected: Vec<String> = (1..=5).map(|n| format!("h{tx}-{n}")).collect();
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            expected.iter().map(String::as_str).collect::<Vec<_>>(),
            "the first page and both appended pages, in order"
        );

        let prefix = format!("{tx}:");
        let followed: Vec<String> = logged(&fake.requests)
            .iter()
            .map(|r| r.continuation().to_owned())
            .filter(|token| token.starts_with(&prefix))
            .collect();
        assert_eq!(
            followed,
            [format!("{tx}:shelf-2"), format!("{tx}:shelf-3")],
            "only the tokens listed with the rows are followed; the section \
             list's is not the next page of tracks"
        );
    }

    /// The walk also ends when a page offers no continuation, even though the
    /// limit is far from reached — the other bound the pagination loop owes its
    /// caller.
    #[tokio::test]
    async fn playlist_pagination_stops_at_the_page_without_a_continuation() {
        let _gate = visitor_gate().await;
        let c = client();
        let tx = tx();
        let playlist = c
            .playlist(&format!("PLtest_pagination_{tx}"), 50)
            .await
            .expect("playlist");

        let expected: Vec<String> = (1..=7).map(|n| format!("p{tx}-{n}")).collect();
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            expected.iter().map(String::as_str).collect::<Vec<_>>(),
            "all three pages; the third hands out no token, so the walk ends there"
        );
    }

    /// The exact regression: a continuation page whose rows were **all filtered
    /// out** is not the end of the playlist.
    ///
    /// The parser drops UGC/video/episode rows on purpose, so "this page yielded
    /// no tracks" and "this page was empty" are different facts. The old loop
    /// broke on the first, which truncated the import at the first video-only
    /// page: the tracks after it were missing, and an empty playlist and a
    /// truncated one look identical to the caller. The route here serves audio,
    /// then a page of nothing but a UGC upload and a "Video"-badged row, then
    /// more audio.
    #[tokio::test]
    async fn playlist_pagination_follows_a_page_whose_rows_were_all_filtered() {
        let _gate = visitor_gate().await;
        let c = client();
        let tx = tx();
        let playlist = c
            .playlist(&format!("PLtest_filtered_{tx}"), 50)
            .await
            .expect("playlist");

        let expected: Vec<String> = [format!("f{tx}-1"), format!("f{tx}-2")].into();
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            expected.iter().map(String::as_str).collect::<Vec<_>>(),
            "the audio on either side of the all-video page, and none of the videos"
        );
    }

    /// A page that carries no items at all is a dead end: the walk stops rather
    /// than following its token.
    ///
    /// This replaces `playlist_pagination_stops_when_a_page_yields_no_tracks`,
    /// which asserted the same outcome with a *track-less* page. That is the
    /// property worth keeping — but it pinned "stop on any page with no tracks",
    /// which is the bug next door: a page whose rows were merely filtered must be
    /// followed. Here the first page has audio, the second has a token but no
    /// rows, and the third has a real track, so a walk that wrongly keeps going
    /// ends holding `degenerate-late` and fails this assertion.
    #[tokio::test]
    async fn playlist_pagination_stops_when_a_page_carries_no_items() {
        let _gate = visitor_gate().await;
        let c = client();
        let playlist = c.playlist("PLtest_degenerate", 50).await.expect("playlist");
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["degenerate-first"],
            "the first page's track, and nothing from beyond the itemless page"
        );
    }

    /// Once track-less pages are followed, the token is the only progress signal
    /// left — so a token that comes back unchanged has to end the walk, or the
    /// loop spins forever on a server that stops advancing. The route serves a
    /// real track after a few identical tokens, so a missing guard fails here
    /// rather than hanging the suite.
    #[tokio::test]
    async fn playlist_pagination_stops_when_a_filtered_page_does_not_advance() {
        let _gate = visitor_gate().await;
        STUCK_SERVED.store(0, std::sync::atomic::Ordering::SeqCst);
        let c = client();
        let playlist = c.playlist("PLtest_stuck", 50).await.expect("playlist");
        assert!(
            playlist.tracks.is_empty(),
            "a token that does not advance must end the walk: {:?}",
            playlist.tracks
        );
    }

    /// The walk is finite even when *no* page yields a track.
    ///
    /// Following a filtered page fixed the truncation but on its own removed the
    /// only bound there was: a page whose rows all filter out advances no track,
    /// so the walk ended only when the playlist did — one round trip per page,
    /// for as long as the server kept issuing fresh tokens, with neither the
    /// itemless guard nor the no-advance guard able to fire. The route here
    /// serves [`ENDLESS_FILTERED_PAGES`] such pages and then a real track, so a
    /// missing budget shows up as that track arriving and as a request count of
    /// 40, rather than as a hang.
    #[tokio::test]
    async fn playlist_pagination_bounds_a_run_of_fruitless_pages() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();
        let tx = tx();
        let limit = 5;
        let playlist = c
            .playlist(&format!("PLtest_endless_{tx}"), limit)
            .await
            .expect("playlist");

        // Nothing on any of those pages was audio, so the walk stops with
        // nothing — the point is what it did *not* do: reach the late track.
        assert!(
            playlist.tracks.is_empty(),
            "no page yielded audio, so nothing may come back: {:?}",
            playlist.tracks
        );
        assert!(
            !playlist.tracks.iter().any(|t| t.id.ends_with("-late")),
            "the walk must stop at the budget, not at the late track"
        );

        let prefix = format!("{tx}:endless-");
        let followed = logged(&fake.requests)
            .iter()
            .filter(|r| r.continuation().starts_with(&prefix))
            .count();
        assert_eq!(
            followed, limit,
            "the walk must spend its request budget and no more"
        );
    }

    /// H2's regression guard, at the entry point the app actually calls.
    ///
    /// The unit test in `context.rs` drives `resolve_client_version`, which
    /// restates the caching rule and cannot see this call site — and the defect
    /// the review recorded lived *here*: `client_version` pinning the fallback
    /// when the scrape failed, so one bad home page made every later request in
    /// the process send a stale `clientVersion`, which innertube answers with 400
    /// (a status the 403-only retry does not cover). The plan below fails the
    /// scrape once and then answers properly: the fallback may serve the first
    /// call, but it must not be remembered.
    ///
    /// The installed cache is what makes this test possible at all: the
    /// process-global one cannot be cleared, so sharing it would make the
    /// assertions depend on whether another test had already scraped a version.
    /// It also means this test can never fill the global for anyone else.
    #[tokio::test]
    async fn a_failed_client_version_scrape_is_not_remembered() {
        let _gate = visitor_gate().await;
        // Point `context::home()` at the loopback server before scraping.
        // Without this the scrape would go to the real YouTube Music — the one
        // way this test can pass for a reason that has nothing to do with the
        // code under test.
        let _server = server();
        let _fresh = context::FreshClientVersionCache::install();
        HOME_SCRAPE_FAILURES.store(1, std::sync::atomic::Ordering::SeqCst);

        let http = reqwest::Client::builder().build().expect("http client");
        let first = context::client_version(&http, FIREFOX_USER_AGENT).await;
        assert_eq!(
            first,
            context::FALLBACK_VERSION,
            "a home page carrying no version must fall back rather than invent one"
        );
        assert!(
            HOME_SCRAPE_FAILURES.load(std::sync::atomic::Ordering::SeqCst) == 0,
            "the planned bad home page must have been the one this call read"
        );

        let second = context::client_version(&http, FIREFOX_USER_AGENT).await;
        assert_ne!(
            second,
            context::FALLBACK_VERSION,
            "a failed scrape must not be cached: the next call has to try again"
        );
        assert_eq!(
            second, CLIENT_VERSION,
            "the second scrape reads the value the page now carries"
        );
        assert_eq!(
            HOME_WITHOUT_CONSENT.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "every home-page scrape, the client-version one included, sends the consent cookie"
        );
    }

    /// B12: a cold start fetches the home page once per thing it needs from it,
    /// however many requests are waiting.
    ///
    /// Both bootstrap values — the client version and the visitor id — come
    /// from a `GET` of the home page, and nothing de-duplicated the fetches in
    /// flight: six concurrent first requests made twelve home-page requests and
    /// pooled six visitor ids. `join!` polls all six before the first scrape
    /// has an answer, which is that cold start in miniature.
    #[tokio::test]
    async fn concurrent_cold_requests_fetch_the_home_page_once_per_resource() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();
        // Cold on both counts: a version cache nothing has filled, and an
        // empty visitor pool.
        let _fresh = context::FreshClientVersionCache::install();
        identity::seed_pool_for_test(&[]);

        let tx = tx();
        let queries: Vec<String> = (0..6).map(|n| format!("cold-start-{tx}-{n}")).collect();
        let before = home_requests(fake);
        let results = tokio::join!(
            c.search_tracks(&queries[0]),
            c.search_tracks(&queries[1]),
            c.search_tracks(&queries[2]),
            c.search_tracks(&queries[3]),
            c.search_tracks(&queries[4]),
            c.search_tracks(&queries[5]),
        );
        let results = [
            results.0, results.1, results.2, results.3, results.4, results.5,
        ];
        for result in &results {
            assert_eq!(result.as_ref().map(Vec::len).ok(), Some(1), "{result:?}");
        }

        assert_eq!(
            home_requests(fake) - before,
            2,
            "one home-page request for the client version and one for the visitor \
             id — not one of each per waiting request"
        );
        assert_eq!(
            identity::pooled_ids_for_test(),
            [HOME_VISITOR],
            "one fetch pools one id"
        );
        // And every request went out with what those two fetches produced.
        for query in &queries {
            let sent = searches_for(fake, query);
            assert_eq!(sent.len(), 1, "{query}");
            assert_eq!(sent[0].header("x-youtube-client-version"), CLIENT_VERSION);
            assert_eq!(sent[0].header("x-goog-eom-visitor-id"), HOME_VISITOR);
        }
    }

    /// A failed scrape is shared by the requests that waited for it, and still
    /// not remembered.
    ///
    /// The first half is what keeps the single flight from making a bad moment
    /// worse: "wait, look again, scrape if it is still empty" would turn four
    /// waiting requests into four scrapes one after another, each as slow as
    /// the failure it repeats. The second half is the contract
    /// `a_failed_client_version_scrape_is_not_remembered` already pins for one
    /// caller at a time. One bad home page is planned: with a scrape per caller
    /// the other three would read the good page and return the real version.
    #[tokio::test]
    async fn concurrent_requests_share_one_failed_client_version_scrape() {
        let _gate = visitor_gate().await;
        let fake = server();
        let _fresh = context::FreshClientVersionCache::install();
        HOME_SCRAPE_FAILURES.store(1, std::sync::atomic::Ordering::SeqCst);

        let http = reqwest::Client::builder().build().expect("http client");
        let before = home_requests(fake);
        let versions = tokio::join!(
            context::client_version(&http, FIREFOX_USER_AGENT),
            context::client_version(&http, FIREFOX_USER_AGENT),
            context::client_version(&http, FIREFOX_USER_AGENT),
            context::client_version(&http, FIREFOX_USER_AGENT),
        );
        assert_eq!(
            [versions.0, versions.1, versions.2, versions.3],
            [context::FALLBACK_VERSION; 4],
            "the one scrape found no version, so every caller that shared it falls back"
        );
        assert_eq!(
            home_requests(fake) - before,
            1,
            "four callers, one scrape — not four in a row"
        );
        // Swapped rather than loaded, so a planned failure nobody spent cannot
        // be left armed for whichever test runs next.
        assert_eq!(
            HOME_SCRAPE_FAILURES.swap(0, std::sync::atomic::Ordering::SeqCst),
            0,
            "the planned bad page must have been the one scrape these calls shared"
        );

        // Not remembered: the next call scrapes again and gets the real version.
        assert_eq!(
            context::client_version(&http, FIREFOX_USER_AGENT).await,
            CLIENT_VERSION
        );
        assert_eq!(home_requests(fake) - before, 2);
    }

    /// One dropped connection during the version scrape costs nobody the real
    /// version. The fallback is an old version the server refuses with a 400,
    /// which is final, so every request waiting on the scrape used to fail.
    #[tokio::test]
    async fn a_dropped_client_version_scrape_is_repeated_once_for_every_waiter() {
        let _gate = visitor_gate().await;
        let fake = server();
        let _fresh = context::FreshClientVersionCache::install();
        HOME_HANG_UPS.store(1, std::sync::atomic::Ordering::SeqCst);

        let http = reqwest::Client::builder().build().expect("http client");
        let before = home_requests(fake);
        let versions = tokio::join!(
            context::client_version(&http, FIREFOX_USER_AGENT),
            context::client_version(&http, FIREFOX_USER_AGENT),
            context::client_version(&http, FIREFOX_USER_AGENT),
        );
        assert_eq!(
            HOME_HANG_UPS.swap(0, std::sync::atomic::Ordering::SeqCst),
            0,
            "the planned hang-up must have been spent on the scrape"
        );
        assert_eq!([versions.0, versions.1, versions.2], [CLIENT_VERSION; 3]);
        assert_eq!(
            home_requests(fake) - before,
            2,
            "the dropped scrape and one repeat, shared by all three"
        );
    }

    /// The same for the visitor id, where a failed fetch is an error rather
    /// than a fallback: the request that fetched reports its own failure, and
    /// the ones that waited report that failure too — once, without a fetch of
    /// their own — and the next call fetches again.
    #[tokio::test]
    async fn concurrent_requests_share_one_failed_visitor_fetch() {
        let _gate = visitor_gate().await;
        let fake = server();
        identity::seed_pool_for_test(&[]);
        HOME_HANG_UPS.store(1, std::sync::atomic::Ordering::SeqCst);

        let http = reqwest::Client::builder().build().expect("http client");
        let before = home_requests(fake);
        let outcomes = tokio::join!(
            identity::visitor_data(&http, FIREFOX_USER_AGENT),
            identity::visitor_data(&http, FIREFOX_USER_AGENT),
            identity::visitor_data(&http, FIREFOX_USER_AGENT),
        );
        assert_eq!(
            home_requests(fake) - before,
            1,
            "three callers, one fetch — not three in a row"
        );
        assert_eq!(
            HOME_HANG_UPS.swap(0, std::sync::atomic::Ordering::SeqCst),
            0,
            "the planned hang-up must have been the one fetch these calls shared"
        );

        let outcomes = [outcomes.0, outcomes.1, outcomes.2];
        let led = outcomes
            .iter()
            .filter(|o| matches!(o, Err(Error::Http(_))))
            .count();
        let shared: Vec<&String> = outcomes
            .iter()
            .filter_map(|o| match o {
                Err(Error::Bootstrap(message)) => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(
            (led, shared.len()),
            (1, 2),
            "the fetching caller keeps its transport error; the waiters are told \
             the fetch they waited for failed: {outcomes:?}"
        );
        for message in shared {
            assert!(
                message.contains("network error"),
                "the cause must reach the callers that did not fetch: {message}"
            );
        }
        assert!(identity::pooled_ids_for_test().is_empty());

        // Not remembered: the next call fetches again, and this time it works.
        assert_eq!(
            identity::visitor_data(&http, FIREFOX_USER_AGENT)
                .await
                .expect("the second fetch succeeds"),
            HOME_VISITOR
        );
        assert_eq!(home_requests(fake) - before, 2);
    }

    /// One dropped connection at cold start costs nobody their request.
    ///
    /// The single flight and the transient retry have to agree here: the
    /// request that fetched the visitor id sees a transport error, the ones
    /// that waited see the shared failure, and *both* count as transient — so
    /// all of them try again, share the second fetch, and succeed. If the
    /// shared failure were final, one blip would fail every waiting request
    /// while the one that happened to fetch recovered.
    #[tokio::test]
    async fn a_dropped_home_page_fetch_is_recovered_by_every_waiting_request() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();
        // The version is warm, so the planned hang-up lands on the visitor
        // fetch rather than on the version scrape that would otherwise run
        // first.
        let _fresh = context::FreshClientVersionCache::install();
        let http = reqwest::Client::builder().build().expect("http client");
        assert_eq!(
            context::client_version(&http, FIREFOX_USER_AGENT).await,
            CLIENT_VERSION
        );
        identity::seed_pool_for_test(&[]);
        HOME_HANG_UPS.store(1, std::sync::atomic::Ordering::SeqCst);

        let tx = tx();
        let queries: Vec<String> = (0..4).map(|n| format!("cold-blip-{tx}-{n}")).collect();
        let before = home_requests(fake);
        let results = tokio::join!(
            c.search_tracks(&queries[0]),
            c.search_tracks(&queries[1]),
            c.search_tracks(&queries[2]),
            c.search_tracks(&queries[3]),
        );
        for result in [results.0, results.1, results.2, results.3] {
            assert_eq!(
                result.as_ref().map(Vec::len).ok(),
                Some(1),
                "every request recovers: {result:?}"
            );
        }
        assert_eq!(
            home_requests(fake) - before,
            2,
            "the fetch that was dropped, and the one fetch all four retries shared"
        );
        assert_eq!(
            HOME_HANG_UPS.swap(0, std::sync::atomic::Ordering::SeqCst),
            0,
            "the planned hang-up must have been spent on the first of those"
        );
        for query in &queries {
            assert_eq!(
                searches_for(fake, query).len(),
                1,
                "the failed attempt never got as far as the search request: {query}"
            );
        }
    }

    /// The backend runs these calls on a multi-threaded runtime, so every
    /// future the crate hands out has to stay `Send`. The lock and the timer in
    /// `wait.rs` are written by hand and now sit inside all of them; a waker
    /// list or a guard that is not `Send` would break the dependent crate's
    /// build rather than a test here, so it is checked here first.
    #[test]
    fn the_public_futures_are_send() {
        fn assert_send<T: Send>(_: T) {}
        let c = Client::new().expect("client");
        assert_send(c.search_tracks("q"));
        assert_send(c.search_artists("q"));
        assert_send(c.search_albums("q"));
        assert_send(c.album("MPREb_x"));
        assert_send(c.artist("UCx"));
        assert_send(c.playlist("PLx", 1));
        assert_send(c.track_credits("v"));
        assert_send(crate::player::resolve("v"));
    }

    #[tokio::test]
    async fn album_and_artist_pages_route_to_browse_and_parse() {
        let _gate = visitor_gate().await;
        let c = client();

        let album = c.album("MPREb_test").await.expect("album");
        assert_eq!(album.name, "Test Album");
        assert_eq!(album.tracks.len(), 1);

        let artist = c.artist("UCtest").await.expect("artist");
        assert_eq!(artist.name, "Test Artist");
    }

    /// A 403 is the visitor-rotation path whatever the body looks like.
    ///
    /// `YouTube` has answered a flagged visitor with an HTML block page instead of
    /// the usual JSON error object. Parsing the body before looking at the status
    /// turned that into a `Parse` error on the first attempt, so the documented
    /// retry never ran; both attempts must be made, and the second 403 is the
    /// give-up.
    #[tokio::test]
    async fn a_403_with_a_non_json_body_still_rotates_and_retries() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        let err = c
            .search_tracks(ALWAYS_403_HTML)
            .await
            .expect_err("a permanent 403 must fail");
        match err {
            Error::Api { status, .. } => assert_eq!(status, 403),
            other => panic!("expected Error::Api, got {other:?}"),
        }

        let attempts = logged(&fake.requests)
            .iter()
            .filter(|r| r.endpoint() == "search" && r.query() == ALWAYS_403_HTML)
            .count();
        assert_eq!(
            attempts, 2,
            "the rotation retry must not depend on the 403 body being JSON"
        );
    }

    /// A non-JSON body on a non-success status is an HTTP-level refusal: keeping
    /// the status and the server's own words is what the caller can act on, where
    /// "could not parse" would hide both. A 5xx gets the one transient retry like
    /// any other, and what is reported after it is still the server's own answer.
    #[tokio::test]
    async fn a_non_json_error_body_is_reported_as_an_api_error() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        let err = c
            .search_tracks(ALWAYS_500_HTML)
            .await
            .expect_err("a 500 must fail");
        match err {
            Error::Api { status, message } => {
                assert_eq!(status, 500);
                assert!(
                    message.contains("upstream failed"),
                    "the body excerpt should reach the caller: {message:?}"
                );
            }
            other => panic!("expected Error::Api, got {other:?}"),
        }

        let attempts = logged(&fake.requests)
            .iter()
            .filter(|r| r.endpoint() == "search" && r.query() == ALWAYS_500_HTML)
            .count();
        assert_eq!(attempts, 2, "a 5xx is retried once, and only once");
    }

    /// A body the server *declares* larger than the ceiling is rejected from the
    /// header alone, before any of it is buffered.
    #[tokio::test]
    async fn a_declared_oversized_body_is_rejected_without_being_read() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        let err = c
            .search_tracks(DECLARED_TOO_LARGE)
            .await
            .expect_err("an oversized body must fail");
        match err {
            Error::ResponseTooLarge { size } => {
                assert_eq!(
                    size,
                    MAX_RESPONSE_BYTES + 1,
                    "the declared size is reported"
                );
            }
            other => panic!("expected Error::ResponseTooLarge, got {other:?}"),
        }

        let attempts = logged(&fake.requests)
            .iter()
            .filter(|r| r.endpoint() == "search" && r.query() == DECLARED_TOO_LARGE)
            .count();
        assert_eq!(attempts, 1);
    }

    /// The ceiling is also enforced by counting received bytes: a chunked body
    /// declares no length at all, so the streaming count is the only bound. The
    /// test body is larger than the (test-only) ceiling on purpose.
    #[tokio::test]
    async fn a_chunked_body_is_bounded_while_it_streams() {
        let _gate = visitor_gate().await;
        let fake = server();
        let c = client();

        let err = c
            .search_tracks(CHUNKED_TOO_LARGE)
            .await
            .expect_err("an oversized chunked body must fail");
        match err {
            Error::ResponseTooLarge { size } => assert!(
                size > MAX_RESPONSE_BYTES,
                "the error must report the byte count that crossed the ceiling: {size}"
            ),
            other => panic!("expected Error::ResponseTooLarge, got {other:?}"),
        }

        let attempts = logged(&fake.requests)
            .iter()
            .filter(|r| r.endpoint() == "search" && r.query() == CHUNKED_TOO_LARGE)
            .count();
        assert_eq!(attempts, 1);
    }

    /// `playlist` takes a bare id but tolerates a `VL`-prefixed browse id: the
    /// artist page strips the prefix itself, while a copied browse id can still
    /// carry it, and a double prefix would silently send the wrong `browseId`.
    #[tokio::test]
    async fn playlist_accepts_a_vl_prefixed_id() {
        let _gate = visitor_gate().await;
        let c = client();
        let tx = tx();

        let playlist = c
            .playlist(&format!("VLPLtest_pagination_{tx}"), 3)
            .await
            .expect("playlist");
        let expected: Vec<String> = (1..=3).map(|n| format!("p{tx}-{n}")).collect();
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            expected.iter().map(String::as_str).collect::<Vec<_>>(),
            "a single VL prefix must reach the pagination route"
        );
    }

    /// A page whose continuation token does not advance still carried real
    /// tracks. The guard exists to stop the *walk*, not to discard content the
    /// server already sent: the unchanged token must end the loop with the page's
    /// rows kept, rather than dropping the last page.
    #[tokio::test]
    async fn playlist_keeps_the_tracks_of_a_page_whose_token_stops_advancing() {
        let _gate = visitor_gate().await;
        let c = client();
        let tx = tx();

        let playlist = c
            .playlist(&format!("PLtest_same_token_{tx}"), 50)
            .await
            .expect("playlist");
        let expected = [format!("s{tx}-1"), "s-late".to_owned()];
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            expected.iter().map(String::as_str).collect::<Vec<_>>(),
            "the page that repeated the token still contributed its track"
        );
    }
}
