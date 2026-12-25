//! The innertube `context` object and the client-version bootstrap.

use std::sync::OnceLock;

use serde_json::{json, Value};
use tracing::{debug, warn};

use crate::client::{is_transient, TRANSIENT_RETRY_DELAY};
use crate::error::Result;
use crate::transport;
use crate::wait::{pause, SingleFlight, Turn};

/// `InnerTube` client name for the `YouTube` Music web client.
pub const CLIENT_NAME: &str = "WEB_REMIX";
/// Numeric client id sent in the `X-YouTube-Client-Name` header.
pub const CLIENT_NAME_ID: &str = "67";
/// `YouTube` Music home / origin URL.
pub const HOME: &str = "https://music.youtube.com";

/// The base URL to talk to, which is [`HOME`] everywhere except under test.
///
/// The loopback seam is compile-time gated rather than an environment variable
/// on purpose: an env override would ship in the release binary, and "silently
/// send every metadata request somewhere else" is not a capability a music
/// player should have. As a `#[cfg(test)]` substitution it does not exist in
/// anything a user runs.
#[cfg(test)]
static TEST_HOME: OnceLock<String> = OnceLock::new();

pub(crate) fn home() -> &'static str {
    #[cfg(test)]
    if let Some(url) = TEST_HOME.get() {
        return url.as_str();
    }
    HOME
}

/// Point [`home`] at `url` for the rest of the process. Test-only; the first
/// call wins, because the visitor-data and client-version caches are keyed to
/// one host for the process lifetime.
#[cfg(test)]
pub(crate) fn set_home_for_test(url: &str) {
    let _ = TEST_HOME.set(url.to_owned());
}

/// Last-resort client version when the home page can't be scraped.
pub(crate) const FALLBACK_VERSION: &str = "1.20240101.01.00";

/// The scraped client version, and the flight that keeps a cold cache to one
/// scrape however many requests are waiting on it.
///
/// The two live together because they are one thing to a caller — "the version,
/// fetched at most once at a time" — and because a test that installs a private
/// cache must get a private flight with it: sharing the process-wide one would
/// let a scrape for some other cache count as this one's.
struct VersionCache {
    value: OnceLock<String>,
    scrape: SingleFlight,
}

impl VersionCache {
    const fn new() -> Self {
        Self {
            value: OnceLock::new(),
            scrape: SingleFlight::new(),
        }
    }
}

static CLIENT_VERSION: VersionCache = VersionCache::new();

/// The cache [`client_version`] reads and writes.
///
/// A shipped build has exactly one, [`CLIENT_VERSION`]. A test may install a
/// private one for the length of its body instead: H2's defect lived in this
/// entry point's *wiring* rather than in the caching rule, so the guard has to
/// drive the entry point itself, and the process-global cell cannot be cleared —
/// any test sharing it would pass or fail on which test ran first. Test-only
/// plumbing rather than a production parameter, for the same reason [`home`] is
/// compile-time gated: nothing a user runs can point the client version
/// somewhere else.
fn client_version_cache() -> &'static VersionCache {
    #[cfg(test)]
    if let Some(installed) = test_cache::installed() {
        return installed;
    }
    &CLIENT_VERSION
}

/// A private client-version cache for one test, restored when it is dropped.
#[cfg(test)]
pub(crate) struct FreshClientVersionCache(Option<&'static VersionCache>);

#[cfg(test)]
impl FreshClientVersionCache {
    /// Install a cache that starts empty, whatever the process-global one holds.
    pub(crate) fn install() -> Self {
        // Leaked because the accessor needs a `&'static`: one cell per test, not
        // one per request.
        let fresh: &'static VersionCache = Box::leak(Box::new(VersionCache::new()));
        Self(test_cache::swap(Some(fresh)))
    }
}

#[cfg(test)]
impl Drop for FreshClientVersionCache {
    fn drop(&mut self) {
        test_cache::swap(self.0);
    }
}

#[cfg(test)]
mod test_cache {
    use super::VersionCache;
    use std::cell::RefCell;

    thread_local! {
        /// The cache installed by the test running on this thread, if any.
        ///
        /// Thread-local rather than a second process-global: a swap that every
        /// test could see would reintroduce exactly the order-dependence this
        /// exists to remove. Safe because the transport tests drive the client
        /// on a current-thread runtime, so the install and the calls it wraps
        /// stay on one thread.
        static INSTALLED: RefCell<Option<&'static VersionCache>> = const { RefCell::new(None) };
    }

    pub(super) fn installed() -> Option<&'static VersionCache> {
        INSTALLED.with(|slot| *slot.borrow())
    }

    /// Point the accessor at `cache`, returning what it pointed at before.
    pub(super) fn swap(cache: Option<&'static VersionCache>) -> Option<&'static VersionCache> {
        INSTALLED.with(|slot| slot.replace(cache))
    }
}

/// Build the `context` object merged into every innertube request body.
pub fn context_object(visitor_data: &str, client_version: &str) -> Value {
    json!({
        "client": {
            "clientName": CLIENT_NAME,
            "clientVersion": client_version,
            "platform": "DESKTOP",
            "visitorData": visitor_data,
            "hl": "en",
            "gl": "US",
        },
        "request": { "useSsl": true, "internalExperimentFlags": [] },
        "user": {},
    })
}

/// Fetch and cache the current `WEB_REMIX` client version from the home page.
///
/// A cold cache is filled by one scrape however many requests arrive together:
/// the first one scrapes, the rest wait for it and read what it cached. Before,
/// each of N concurrent first requests fetched the home page for itself.
///
/// A scrape that finds no version is shared the same way — the requests that
/// waited for it use the fallback for this call, exactly as the one that made
/// it does, instead of queueing up to repeat a scrape that has just failed —
/// and it is still not remembered (see [`resolve_client_version`]): the next
/// request to find the cache empty scrapes again.
pub async fn client_version(http: &reqwest::Client, user_agent: &str) -> String {
    let cache = client_version_cache();
    if let Some(version) = cache.value.get() {
        return version.clone();
    }
    match cache.scrape.turn(|| cache.value.get().cloned()).await {
        Turn::Ready(version) => version,
        Turn::Lead(lead) => {
            let scraped = scrape_with_retry(http, user_agent).await;
            let failure = scraped
                .is_none()
                .then(|| "the home page carried no client version".to_owned());
            let version = resolve_client_version(&cache.value, || scraped);
            lead.landed(failure);
            version
        }
        Turn::Failed(_) => FALLBACK_VERSION.to_owned(),
    }
}

/// Resolve the client version, caching only a *successful* scrape.
///
/// A failed scrape must be retried rather than remembered: caching the fallback
/// would pin a stale `clientVersion` for the process lifetime, and innertube
/// rejects a stale version with 400 — which `Client::post` does not retry, a
/// 400 being the server's verdict on the request rather than a failure of the
/// moment — so every metadata command would fail until restart. Note that `OnceLock::get_or_init` alone is *not* enough here:
/// it memoizes the init closure's `None` result too. The resolver is therefore
/// only reachable once it has something worth caching.
fn resolve_client_version(
    cache: &OnceLock<String>,
    try_scrape: impl FnOnce() -> Option<String>,
) -> String {
    if let Some(scraped) = try_scrape() {
        // First writer wins; a concurrent scrape is harmless.
        cache.get_or_init(|| scraped).clone()
    } else {
        warn!(
            "could not scrape the WEB_REMIX client version; using the fallback for this call \
             only (the next request will try again)"
        );
        FALLBACK_VERSION.to_owned()
    }
}

/// [`scrape`], repeated once after a transient failure; `None` when there is no
/// version to be had.
///
/// The repeat has to happen here. A visitor fetch that fails makes the request
/// fail, and `Client::post` retries it; a scrape that fails does not, it makes
/// every request waiting on this flight go out with the old fallback version,
/// which innertube answers with a 400 that nothing retries. One dropped
/// connection at startup therefore failed all of them.
///
/// Every other failure (a refused request, an oversized page, a page with no
/// version in it) would only repeat itself, and means the fallback for this call.
async fn scrape_with_retry(http: &reqwest::Client, user_agent: &str) -> Option<String> {
    match scrape(http, user_agent).await {
        Err(error) if is_transient(&error) => {
            debug!(%error, "transient client-version scrape failure; retrying once");
            pause(TRANSIENT_RETRY_DELAY).await;
            scrape(http, user_agent).await.ok()?
        }
        outcome => outcome.ok()?,
    }
}

/// One scrape of the home page for the client version; `Ok(None)` when the page
/// carries none.
///
/// The request and the bounded read are the shared ones in `transport` — the
/// same request, consent cookie included, that the visitor scrape makes.
async fn scrape(http: &reqwest::Client, user_agent: &str) -> Result<Option<String>> {
    let resp = transport::get_home_page(http, user_agent).await?;
    let body = transport::read_home_page(resp).await?;
    Ok(extract_client_version(&body))
}

/// The `"INNERTUBE_CONTEXT_CLIENT_VERSION":"…"` literal in the home page.
///
/// Compiled once per process rather than once per call: this is read on every
/// client-version bootstrap, which happens on the request path. The pattern is
/// a literal, so compilation cannot fail in practice, but the helper still
/// returns `Option` rather than panicking: if it ever did fail (`None`), every
/// caller treats it as "version not found" and falls back to the built-in
/// version. The `OnceLock` keeps the fast path (no per-call recompilation).
fn client_version_regex() -> Option<&'static regex::Regex> {
    static RE: OnceLock<Option<regex::Regex>> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r#""INNERTUBE_CONTEXT_CLIENT_VERSION":"([\w.\-]+?)""#).ok())
        .as_ref()
}

fn extract_client_version(html: &str) -> Option<String> {
    client_version_regex()?
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_client_version_reads_the_embedded_constant() {
        let html = r#"<script>window["ytcfg"].set({"INNERTUBE_CONTEXT_CLIENT_VERSION":"1.20250101.00.00","X":"y"});</script>"#;
        assert_eq!(
            extract_client_version(html).as_deref(),
            Some("1.20250101.00.00")
        );
    }

    /// L7's regression guard: the regex is compiled once, not once per scrape.
    ///
    /// `ptr::eq` is the observable consequence of caching — two calls through the
    /// accessor must hand back the *same* compiled object. The tests above pass
    /// either way, which is precisely why this one exists: without it, dropping
    /// the `OnceLock` again would be invisible to the suite.
    #[test]
    fn the_client_version_regex_is_compiled_once() {
        let (first, second) = (client_version_regex(), client_version_regex());
        assert!(
            matches!((first, second), (Some(a), Some(b)) if std::ptr::eq(a, b)),
            "the client-version regex must be cached, not rebuilt on every call"
        );
    }

    #[test]
    fn extract_client_version_is_none_when_absent_or_blank() {
        assert_eq!(extract_client_version("<html></html>"), None);
        assert_eq!(
            extract_client_version(r#""INNERTUBE_CONTEXT_CLIENT_VERSION":"""#),
            None
        );
        // A version containing characters the character class rejects is not
        // matched at all, rather than matched truncated.
        assert_eq!(
            extract_client_version(r#""INNERTUBE_CONTEXT_CLIENT_VERSION":"1.2/3""#),
            None
        );
    }

    /// The regression guard for H2. `resolve_client_version` holds the whole
    /// caching rule and is synchronous, so it is exercised deterministically
    /// here — no network, and no reliance on ordering against the process-wide
    /// cache. (`client_version` short-circuits on `CLIENT_VERSION.get()` before
    /// ever reaching this, which is the read path.)
    #[test]
    fn only_a_successful_scrape_is_cached() {
        let cache = OnceLock::new();

        // A failed scrape yields the fallback and stores nothing, so the next
        // call scrapes again rather than pinning the fallback for the process.
        let mut attempts = 0;
        let mut failing = || {
            attempts += 1;
            None
        };
        assert_eq!(
            resolve_client_version(&cache, &mut failing),
            FALLBACK_VERSION
        );
        assert_eq!(
            resolve_client_version(&cache, &mut failing),
            FALLBACK_VERSION
        );
        assert_eq!(attempts, 2, "a failed scrape must not be memoized");
        assert!(
            cache.get().is_none(),
            "the fallback must never enter the cache"
        );

        // A successful scrape *is* stored, so the read path short-circuits and
        // the value survives later failures.
        assert_eq!(
            resolve_client_version(&cache, || Some("1.20250901.00.00".to_owned())),
            "1.20250901.00.00"
        );
        assert_eq!(cache.get().map(String::as_str), Some("1.20250901.00.00"));
        assert_eq!(
            resolve_client_version(&cache, || Some("1.20251001.00.00".to_owned())),
            "1.20250901.00.00",
            "first writer wins"
        );
    }

    /// A page under the cap is read whole and parsed exactly as before.
    ///
    /// The body ceiling itself is `transport::read_home_page`'s, and its
    /// oversized-page tests moved there with it; this is the scrape's own half —
    /// what comes out of that read is the version.
    #[tokio::test]
    async fn a_normal_client_version_body_is_read_and_parsed() {
        let html = r#"<script>window["ytcfg"].set({"INNERTUBE_CONTEXT_CLIENT_VERSION":"1.20250101.00.00"});</script>"#;
        let resp = transport::loopback::response_with(html.as_bytes().to_vec(), None).await;
        let body = transport::read_home_page(resp)
            .await
            .expect("a small page is read");
        assert_eq!(
            extract_client_version(&body).as_deref(),
            Some("1.20250101.00.00")
        );
    }
}
