use super::{title_contains, title_to_slug, Store, StoreResult};
use crate::shipping::{self, EUR_TO_NOK, VAT_MULTIPLIER};
use anyhow::Context;
use base64::Engine;
use headless_chrome::protocol::cdp::Network::Cookie;
use headless_chrome::{Browser, LaunchOptions};
use reqwest::cookie::Jar;
use scraper::Html;
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CARD_URL: &str = "https://www.cardmarket.com/en/Magic/Cards";
const SINGLES_SEARCH_URL: &str = "https://www.cardmarket.com/en/Magic/Products/Singles";
const STORE_PREFIX: &str = "cardmarket.com-no";
const STORE_PREFIX_INT: &str = "cardmarket.com-int";
const METACARD_AJAX_URL: &str =
    "https://www.cardmarket.com/en/Magic/AjaxAction/Metacard_LoadMoreArticles";
const PRODUCT_AJAX_URL: &str =
    "https://www.cardmarket.com/en/Magic/AjaxAction/Product_LoadMoreArticles";

const SELLER_COUNTRY: &str = "24";
const SELLER_TYPE_INT: &str = "1,2";

const TIMEOUT_SECS: u64 = 30;
const MAX_LOAD_MORE_PAGES: u32 = 10;

/// How many Cloudflare blocks before we stop trying CardMarket for this run.
const BLOCK_LIMIT: u32 = 3;

/// Global counter for Cloudflare blocks during this run.
static BLOCK_COUNT: AtomicU32 = AtomicU32::new(0);

/// Whether semi-manual rescue mode is active.
static SEMI_MANUAL: AtomicBool = AtomicBool::new(false);

/// Enable or disable semi-manual rescue mode.
pub(crate) fn set_semi_manual(v: bool) {
    SEMI_MANUAL.store(v, Ordering::Relaxed);
}

/// Check whether CardMarket has hit the block limit and should be skipped.
/// In semi-manual mode, never give up — failed fetches get queued for rescue.
pub fn is_blocked() -> bool {
    if SEMI_MANUAL.load(Ordering::Relaxed) {
        return false;
    }
    BLOCK_COUNT.load(Ordering::Relaxed) >= BLOCK_LIMIT
}

/// Record a Cloudflare block.
fn record_cloudflare_block() {
    BLOCK_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// Reset the Cloudflare block counter so the next fetch batch gets a fresh
/// chance instead of remaining permanently blocked.  Called at the end of each
/// batch from `CardMarket::teardown`.
fn reset_block_count() {
    BLOCK_COUNT.store(0, Ordering::Relaxed);
}

/// Check if an error is a Cloudflare challenge or block.
fn is_cloudflare_error(err: &anyhow::Error) -> bool {
    err.chain().any(|c| {
        let msg = c.to_string();
        msg.contains("Cloudflare challenge") || msg.contains("Cloudflare block")
    })
}

/// Check whether the HTML is Cloudflare's WAF block page (error 1020 style).
fn is_cloudflare_block_page(html: &str) -> bool {
    html.contains("Sorry, you have been blocked")
        || html.contains("Attention Required! | Cloudflare")
        || html.contains("data-translate=\"block_headline\"")
}

// ── Rescue queue ────────────────────────────────────────────────────────────

/// A card+endpoint that needs manual rescue via browser.
#[derive(Debug, Clone)]
pub(crate) struct RescueItem {
    pub card_name: String,
    pub sub_key: String,
    pub url: String,
}

/// Queue of (card, endpoint) pairs blocked by Cloudflare, pending manual rescue.
static RESCUE_QUEUE: Mutex<Vec<RescueItem>> = Mutex::new(Vec::new());

/// Push a rescue item onto the queue.
fn queue_rescue(card_name: &str, sub_key: &str, url: &str) {
    RESCUE_QUEUE.lock().unwrap().push(RescueItem {
        card_name: card_name.to_string(),
        sub_key: sub_key.to_string(),
        url: url.to_string(),
    });
}

/// Queue a URL for semi-manual rescue, deriving the card slug and store
/// prefix from the URL itself.
fn queue_rescue_for_url(url: &str) {
    let card_slug = url
        .split('/')
        .next_back()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    let prefix = if url.contains("sellerType") {
        STORE_PREFIX_INT
    } else {
        STORE_PREFIX
    };
    queue_rescue(card_slug, prefix, url);
}

/// Drain and return all queued rescue items.
pub(crate) fn drain_rescue_queue() -> Vec<RescueItem> {
    std::mem::take(&mut *RESCUE_QUEUE.lock().unwrap())
}

/// Error type signalling a fetch is queued for manual rescue.
#[derive(Debug)]
pub(crate) struct RescuePending;

impl std::fmt::Display for RescuePending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "queued for semi-manual rescue")
    }
}

impl std::error::Error for RescuePending {}

/// Return the JS snippet the user pastes into the browser console.
pub(crate) fn rescue_js_snippet() -> &'static str {
    "copy(JSON.stringify(\
     [...document.querySelectorAll('.article-row')].map(row=>{\
       const a=row.querySelector('.seller-name a');\
       const p=row.querySelector('.col-offer span.color-primary.fw-bold,.col-offer span.color-primary');\
       const c=row.querySelector('.col-offer span.item-count');\
       const h=a?.getAttribute('href')||'';\
       return {\
         n:a?.textContent?.trim()||'',\
         p:p?.textContent?.trim()||'',\
         c:parseInt(c?.textContent?.trim())||1,\
         u:h.startsWith('http')?h:'https://www.cardmarket.com'+h\
       };\
     })\
   ));"
}

// ── Headless-browser CardMarket implementation ─────────────────────────────

/// Holds a running Chrome browser, its virtual display, and the reusable tab.
/// Created fresh for each request batch and torn down afterwards, so Chrome
/// never lives longer than a single fetch operation.
struct BrowserSession {
    _browser: Browser,
    tab: Arc<headless_chrome::Tab>,
    xvfb: Option<std::process::Child>,
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        let _ = self.tab.close(false);
        if let Some(ref mut child) = self.xvfb {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub struct CardMarket {
    /// Serializes access to the single browser tab.  The session is created
    /// at the start of a request batch and torn down afterwards.
    session: Mutex<Option<BrowserSession>>,
    card_cache: Mutex<std::collections::HashMap<String, CardResults>>,
    /// Optional persistent SQLite cache — when set, CardMarket persists
    /// results for ALL three sub-endpoints (not just the requested one)
    /// so subsequent runs hit the cache for every sub-key.
    persistent_cache: Option<Arc<crate::cache::Cache>>,
    verbose: bool,
    /// Optional HTTP proxy URL used for both Chrome and the AJAX client.
    proxy: Option<String>,
}

/// Results from all three CardMarket sub-endpoints for a single card.
struct CardResults {
    norwegian: Vec<StoreResult>,
    int_powerseller: Vec<StoreResult>,
}

impl CardMarket {
    pub fn new(
        verbose: bool,
        persistent_cache: Option<Arc<crate::cache::Cache>>,
        proxy: Option<String>,
    ) -> Self {
        CardMarket {
            session: Mutex::new(None),
            card_cache: Mutex::new(std::collections::HashMap::new()),
            persistent_cache,
            verbose,
            proxy,
        }
    }

    /// Lazily create a `BrowserSession` (Chrome + Xvfb + tab).
    /// Must be called while holding the `session` lock.
    fn create_session(verbose: bool, proxy: Option<&str>) -> anyhow::Result<BrowserSession> {
        let (xvfb_child, display) = start_xvfb(verbose);

        if let Some(ref d) = display {
            std::env::set_var("DISPLAY", d);
        } else {
            std::env::remove_var("DISPLAY");
        }

        let launch_opts = LaunchOptions::default_builder()
            .headless(display.is_none())
            .sandbox(false)
            .window_size(Some((1920, 1080)))
            .proxy_server(proxy)
            .args(vec![
                std::ffi::OsStr::new("--disable-dev-shm-usage"),
                std::ffi::OsStr::new("--disable-blink-features=AutomationControlled"),
                std::ffi::OsStr::new("--disable-gpu"),
                std::ffi::OsStr::new("--no-first-run"),
                std::ffi::OsStr::new("--no-default-browser-check"),
                std::ffi::OsStr::new("--disable-features=TranslateUI"),
                // Cap V8 heap at 512 MB and keep a single renderer process
                // to bound memory usage in headless mode.
                std::ffi::OsStr::new("--js-flags=--max-old-space-size=512"),
                std::ffi::OsStr::new("--renderer-process-limit=1"),
            ])
            .build()
            .expect("Failed to build Chrome launch options");

        let browser = Browser::new(launch_opts)
            .context("Failed to launch Chrome. Is google-chrome or chromium installed?")?;

        let tab = browser.new_tab().context("Failed to create browser tab")?;

        // Warm up the tab.
        let _ = tab.navigate_to("about:blank");
        let _ = tab.wait_until_navigated();
        if verbose {
            eprintln!("  [cardmarket] tab ready");
        }

        if verbose {
            if display.is_some() {
                eprintln!("  [cardmarket] Chrome launched on Xvfb virtual display");
            } else {
                eprintln!("  [cardmarket] Chrome launched in headless mode (no Xvfb)");
            }
        }

        Ok(BrowserSession {
            _browser: browser,
            tab,
            xvfb: xvfb_child,
        })
    }

    /// Ensure a browser session exists, creating one if necessary.
    /// Returns a reference to the tab.  The caller must be holding the
    /// `session` lock and must keep it locked while using the tab.
    fn ensure_tab(
        session_guard: &mut Option<BrowserSession>,
        verbose: bool,
        proxy: Option<&str>,
    ) -> anyhow::Result<Arc<headless_chrome::Tab>> {
        if session_guard.is_none() {
            if verbose {
                eprintln!("  [cardmarket] starting browser...");
            }
            *session_guard = Some(Self::create_session(verbose, proxy)?);
        }
        // Unwrap safe: we just ensured it's Some
        Ok(session_guard.as_ref().unwrap().tab.clone())
    }

    /// Check whether an error indicates the browser process has died.
    fn is_browser_dead(err: &anyhow::Error) -> bool {
        let msg = err.to_string().to_lowercase();
        msg.contains("connection is closed")
            || msg.contains("connection closed")
            || msg.contains("no such tab")
            || msg.contains("browser has been closed")
    }
}

/// Launch Xvfb on an unused display.  Returns (child_process, display_string).
fn start_xvfb(verbose: bool) -> (Option<std::process::Child>, Option<String>) {
    use std::process::Command;

    // Kill leftover Xvfb processes from previous runs by checking lock files.
    for n in 90..=99 {
        let lock_path = format!("/tmp/.X{n}-lock");
        if let Ok(lock) = std::fs::read_to_string(&lock_path) {
            if let Some(pid_str) = lock
                .lines()
                .next()
                .and_then(|l| l.strip_prefix("    ").or(Some(l)).map(|s| s.trim()))
            {
                if let Ok(pid) = pid_str.parse::<i32>() {
                    let _ = Command::new("kill")
                        .arg(pid.to_string())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
            let _ = std::fs::remove_file(&lock_path);
        }
    }
    // Give killed processes a moment to clean up.
    std::thread::sleep(std::time::Duration::from_millis(300));

    // Try displays 99 down to 90
    for n in (90..=99).rev() {
        let display = format!(":{n}");
        match Command::new("Xvfb")
            .arg(&display)
            .arg("-screen")
            .arg("0")
            .arg("1920x1080x24")
            .arg("-nolisten")
            .arg("tcp")
            .arg("-ac")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => {
                // Give Xvfb a moment to initialize
                std::thread::sleep(std::time::Duration::from_millis(300));
                if verbose {
                    eprintln!("  [cardmarket] Xvfb started on display {display}");
                }
                return (Some(child), Some(display));
            }
            Err(_) => continue,
        }
    }

    if verbose {
        eprintln!("  [cardmarket] Xvfb not available, falling back to headless mode");
    }
    (None, None)
}

impl Store for CardMarket {
    fn name(&self) -> &str {
        STORE_PREFIX
    }

    fn timeout_secs(&self) -> u64 {
        TIMEOUT_SECS
    }

    fn cache_keys(&self) -> Vec<String> {
        vec![STORE_PREFIX.to_string(), STORE_PREFIX_INT.to_string()]
    }

    fn search(
        &self,
        _client: &reqwest::blocking::Client,
        card_name: &str,
    ) -> anyhow::Result<Vec<StoreResult>> {
        if is_blocked() {
            return Ok(vec![]);
        }
        // Serialize and ensure browser session.
        let mut session_guard = self.session.lock().unwrap();
        let tab = Self::ensure_tab(&mut session_guard, self.verbose, self.proxy.as_deref())?;
        let slug = title_to_slug(card_name);
        let results = self.fetch_all_in_one_tab(&tab, card_name, &slug)?;
        let mut all = results.norwegian;
        all.extend(results.int_powerseller);
        Ok(all)
    }

    fn search_sub(
        &self,
        _client: &reqwest::blocking::Client,
        card_name: &str,
        sub_key: &str,
    ) -> anyhow::Result<Vec<StoreResult>> {
        if is_blocked() {
            return Ok(vec![]);
        }

        let mut session_guard = self.session.lock().unwrap();

        // Check if we already fetched this card (both sub-endpoints) in one
        // browser session.
        {
            let cache = self.card_cache.lock().unwrap();
            if let Some(results) = cache.get(card_name) {
                return Ok(match sub_key {
                    STORE_PREFIX => results.norwegian.clone(),
                    STORE_PREFIX_INT => results.int_powerseller.clone(),
                    _ => anyhow::bail!("Unknown CardMarket sub-store: {}", sub_key),
                });
            }
        }

        // Not in cache — fetch both endpoints in a single tab so the
        // Cloudflare session carries over.  The browser is created fresh per
        // request batch, so idle death is not a concern; one retry exists as
        // a safety net for rare mid-batch crashes.
        let slug = title_to_slug(card_name);

        for attempt in 0..2 {
            let tab =
                match Self::ensure_tab(&mut session_guard, self.verbose, self.proxy.as_deref()) {
                    Ok(t) => t,
                    Err(e) => {
                        let msg = e.to_string();
                        eprintln!("  [{}] Failed to start browser: {}", sub_key, msg);
                        return Err(anyhow::anyhow!("{msg}"));
                    }
                };

            match self.fetch_all_in_one_tab(&tab, card_name, &slug) {
                Ok(results) => {
                    let sub = match sub_key {
                        STORE_PREFIX => results.norwegian.clone(),
                        STORE_PREFIX_INT => results.int_powerseller.clone(),
                        _ => anyhow::bail!("Unknown CardMarket sub-store: {}", sub_key),
                    };
                    self.persist_all_sub_results(card_name, &results);
                    self.card_cache
                        .lock()
                        .unwrap()
                        .insert(card_name.to_string(), results);
                    return Ok(sub);
                }
                Err(ref e) if is_cloudflare_error(e) => {
                    record_cloudflare_block();
                    if SEMI_MANUAL.load(Ordering::Relaxed) {
                        return Err(anyhow::Error::new(RescuePending));
                    } else {
                        let msg = if e
                            .chain()
                            .any(|c| c.to_string().contains("Cloudflare block"))
                        {
                            "Cloudflare block"
                        } else {
                            "Cloudflare challenge"
                        };
                        return Err(anyhow::anyhow!("{msg}"));
                    }
                }
                Err(e) if Self::is_browser_dead(&e) && attempt == 0 => {
                    // Browser crashed mid-batch — recreate and retry once.
                    *session_guard = None;
                    self.card_cache.lock().unwrap().clear();
                    continue;
                }
                Err(e) => {
                    let detail: String = e
                        .chain()
                        .map(|c| c.to_string())
                        .collect::<Vec<_>>()
                        .join(": ");
                    if self.verbose {
                        eprintln!("  [{}] {detail}", sub_key);
                    }
                    return Err(anyhow::anyhow!("{detail}"));
                }
            }
        }

        unreachable!()
    }

    fn teardown(&self) {
        let mut guard = self.session.lock().unwrap();
        *guard = None;
        self.card_cache.lock().unwrap().clear();
        reset_block_count();
    }
}

impl CardMarket {
    /// Persist both CardMarket sub-endpoints' results to the SQLite cache.
    /// Results are grouped by seller store-name so that `cache.store()`
    /// receives each seller's entries as a single batch (DELETE + INSERT).
    fn persist_all_sub_results(&self, card_name: &str, results: &CardResults) {
        let cache = match self.persistent_cache.as_ref() {
            Some(c) => c,
            None => return,
        };

        // Group entries by store_name so each seller's rows are
        // replaced atomically (cache.store DELETEs the old rows first).
        let mut by_seller: std::collections::HashMap<String, Vec<StoreResult>> =
            std::collections::HashMap::new();

        for result in results
            .norwegian
            .iter()
            .chain(results.int_powerseller.iter())
        {
            by_seller
                .entry(result.store_name.clone())
                .or_default()
                .push(result.clone());
        }

        for (store_name, grouped) in &by_seller {
            // Best-effort — don't let a cache write failure kill the search.
            let _ = cache.store(card_name, store_name, Some(grouped.as_slice()));
        }
    }

    /// Fetch both CardMarket sub-endpoints for `card_name` using the
    /// given browser tab.  The tab is reused across cards to avoid leaking
    /// tabs in the browser process.
    fn fetch_all_in_one_tab(
        &self,
        tab: &headless_chrome::Tab,
        card_name: &str,
        slug: &str,
    ) -> anyhow::Result<CardResults> {
        // Most cards have a global /Cards/{name} page. Some cards (notably
        // cards released in only one set) only have a set-specific product
        // page, so resolve that URL before applying the seller filters.
        let card_url = resolve_card_url(tab, card_name, slug, self.verbose)?;

        // 1. Norwegian sellers (no load-more)
        let no_url = format!("{card_url}?sellerCountry={SELLER_COUNTRY}&language=1");
        let (no_html, _) =
            navigate_tab(tab, &no_url, self.verbose).context("CardMarket (NO) failed")?;
        let no_entries = parse_card_page(card_name, &no_html)?;

        // 2. International powersellers (with load-more)
        let int_url = format!("{card_url}?sellerType={SELLER_TYPE_INT}&language=1");
        let int_filter = r#"{"sellerStatus":[1,2],"idLanguage":{"1":1}}"#;
        let int_entries = self
            .fetch_with_load_more(card_name, tab, &int_url, int_filter, self.verbose)
            .context("CardMarket (INT) failed")?;

        Ok(CardResults {
            norwegian: sellers_to_results(no_entries, card_name, false),
            int_powerseller: sellers_to_results(int_entries, card_name, true),
        })
    }

    /// Navigate to a CardMarket page in an existing tab, extract sellers,
    /// then POST AJAX load-more requests (using reqwest with the tab's
    /// cookies) to get all seller pages.
    fn fetch_with_load_more(
        &self,
        _card_name: &str,
        tab: &headless_chrome::Tab,
        url: &str,
        filter: &str,
        verbose: bool,
    ) -> anyhow::Result<Vec<SellerEntry>> {
        let (html, cookies) = navigate_tab(tab, url, verbose)?;

        let document = Html::parse_document(&html);
        let mut all_entries = try_extract_sellers(&document)?;

        // Global card pages paginate through Metacard_LoadMoreArticles,
        // whereas set-specific product pages use Product_LoadMoreArticles
        // and identify the item with idProduct.
        let csrf = match extract_csrf(&document) {
            Ok(token) => token,
            Err(_) => {
                if verbose {
                    eprintln!("  [cardmarket.com] no AJAX CSRF token; using visible sellers only");
                }
                return Ok(all_entries);
            }
        };
        let (ajax_url, id_field, item_id) = if let Ok(id) = extract_metacard_id(&document) {
            (METACARD_AJAX_URL, "idMetacard", id)
        } else if let Ok(id) = extract_product_id(&document) {
            (PRODUCT_AJAX_URL, "idProduct", id)
        } else {
            if verbose {
                eprintln!("  [cardmarket.com] no AJAX card/product id; using visible sellers only");
            }
            return Ok(all_entries);
        };

        // Build reqwest client with browser cookies for AJAX
        let ajax_client = build_ajax_client(&cookies, self.proxy.as_deref())?;

        for page in 1..MAX_LOAD_MORE_PAGES {
            let page_str = page.to_string();
            let id_str = item_id.to_string();
            let form = [
                ("__cmtkn", csrf.as_str()),
                ("page", page_str.as_str()),
                ("filterSettings", filter),
                (id_field, id_str.as_str()),
            ];
            let resp = ajax_client
                .post(ajax_url)
                .form(&form)
                .header("Referer", url)
                .header("Origin", "https://www.cardmarket.com")
                .send()
                .context("POST load more failed")?;

            if !resp.status().is_success() {
                if verbose {
                    eprintln!(
                        "  [cardmarket.com] load-more page {page}: HTTP {}",
                        resp.status().as_u16()
                    );
                }
                break;
            }

            let ajax_html = resp.text().context("Failed to read AJAX response")?;
            let decoded = if let Some(rows) = extract_ajax_rows(&ajax_html) {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(rows)
                    .context("Failed to base64-decode AJAX response")?;
                String::from_utf8(bytes).context("AJAX response not valid UTF-8")?
            } else {
                String::new()
            };
            let ajax_doc = Html::parse_document(&decoded);
            let new_entries = try_extract_sellers(&ajax_doc)?;
            if verbose {
                eprintln!(
                    "  [cardmarket.com] load-more page {page}: {} new sellers",
                    new_entries.len()
                );
            }
            if new_entries.is_empty() {
                break;
            }
            all_entries.extend(new_entries);
        }

        Ok(all_entries)
    }
}

// headless_chrome uses synchronous tungstenite (no tokio runtime), so
// BrowserSession drop is safe from any thread context.
impl Drop for CardMarket {
    fn drop(&mut self) {
        let mut guard = self.session.lock().unwrap();
        *guard = None;
    }
}

/// Resolve a card to the URL that contains its offers.
///
/// CardMarket normally exposes a global `/Cards/{name}` page. For cards with
/// only one printing, that route can be a 404 even though the card exists as a
/// `/Products/Singles/{set}/{name}` product. The Singles search is the source
/// of truth for that less common URL shape.
fn resolve_card_url(
    tab: &headless_chrome::Tab,
    card_name: &str,
    slug: &str,
    verbose: bool,
) -> anyhow::Result<String> {
    let global_url = format!("{CARD_URL}/{slug}");
    let global_result = navigate_tab(tab, &global_url, verbose)?;
    let response_status = navigation_response_status(tab)?;
    if response_status != Some(404) {
        // Do not reinterpret parsing failures, Cloudflare changes, or other
        // unexpected responses as a catalog search case.
        parse_card_page(card_name, &global_result.0)?;
        return Ok(global_url);
    }

    let search_url = format!(
        "{SINGLES_SEARCH_URL}?searchString={}",
        percent_encode_card_name(card_name)
    );
    let (search_html, _) =
        navigate_tab(tab, &search_url, verbose).context("CardMarket Singles search failed")?;
    find_product_url(card_name, &search_html).with_context(|| {
        format!(
            "CardMarket card page was not found; no Singles product matched '{}', searched {}",
            card_name, search_url
        )
    })
}

/// Find the set-specific product link in a CardMarket Singles search page.
fn find_product_url(card_name: &str, html: &str) -> anyhow::Result<String> {
    let document = Html::parse_document(html);
    let link_sel = scraper::Selector::parse("a[href*='/Products/Singles/']")
        .map_err(|e| anyhow::anyhow!("CSS product link: {}", e))?;

    for link in document.select(&link_sel) {
        let href = match link.value().attr("href") {
            Some(href) => href,
            None => continue,
        };
        let text = link.text().collect::<String>();
        if !title_contains(card_name, &text)
            && !href
                .to_lowercase()
                .contains(&title_to_slug(card_name).to_lowercase())
        {
            continue;
        }
        let path = href.split(['?', '#']).next().unwrap_or(href);
        return Ok(if path.starts_with("http") {
            path.to_string()
        } else {
            format!("https://www.cardmarket.com{}", path)
        });
    }

    anyhow::bail!("no matching CardMarket Singles product link")
}

/// Read the HTTP status of the current document from Chrome's navigation
/// timing entry. This is intentionally used only for deciding whether the
/// global card URL's 404 fallback is eligible.
fn navigation_response_status(tab: &headless_chrome::Tab) -> anyhow::Result<Option<u16>> {
    let result = tab
        .evaluate(
            "(() => { const n = performance.getEntriesByType('navigation')[0]; return n && n.responseStatus; })()",
            false,
        )
        .context("Failed to read CardMarket response status")?;
    Ok(result
        .value
        .as_ref()
        .and_then(|value| value.as_u64())
        .and_then(|status| u16::try_from(status).ok()))
}

/// Navigate an existing tab to `url`, wait for Cloudflare to resolve,
/// and return (html, cookies).
fn navigate_tab(
    tab: &headless_chrome::Tab,
    url: &str,
    verbose: bool,
) -> anyhow::Result<(String, Vec<Cookie>)> {
    if verbose {
        eprintln!("  [cardmarket] browser GET {url}");
    }

    tab.navigate_to(url).context("Browser navigation failed")?;
    tab.wait_until_navigated().context("Page load timeout")?;

    // Wait for Cloudflare Turnstile to resolve.
    let start = Instant::now();
    let timeout = Duration::from_secs(30);
    loop {
        let html = tab.get_content().context("Failed to read page content")?;

        if is_cloudflare_block_page(&html) {
            queue_rescue_for_url(url);
            anyhow::bail!("Cloudflare block page — request blocked by Cloudflare");
        }

        if !html.contains("_cf_chl_opt") && !html.contains("challenges.cloudflare.com") {
            std::thread::sleep(Duration::from_secs(2));
            let html = tab
                .get_content()
                .context("Failed to read final page content")?;
            if is_cloudflare_block_page(&html) {
                queue_rescue_for_url(url);
                anyhow::bail!("Cloudflare block page — request blocked by Cloudflare");
            }
            let cookies = tab.get_cookies().context("Failed to read cookies")?;

            if verbose {
                eprintln!(
                    "  [cardmarket] <- page loaded ({} bytes, {} cookies)",
                    html.len(),
                    cookies.len()
                );
            }

            return Ok((html, cookies));
        }

        if start.elapsed() > timeout {
            // Queue for semi-manual rescue if enabled
            queue_rescue_for_url(url);
            anyhow::bail!("Cloudflare challenge could not be solved — try again later");
        }

        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Parse the card page HTML and extract seller entries, with h1 validation.
fn parse_card_page(card_name: &str, html: &str) -> anyhow::Result<Vec<SellerEntry>> {
    let document = Html::parse_document(html);
    let entries = try_extract_sellers(&document)?;

    let heading_sel =
        scraper::Selector::parse("h1").map_err(|e| anyhow::anyhow!("CSS 'h1': {}", e))?;

    let heading_text = match document.select(&heading_sel).next() {
        Some(heading) => heading.text().collect::<String>().trim().to_string(),
        None => {
            // A genuine CardMarket card page always carries the card name in
            // an <h1>. If it's absent and we also found no sellers, we almost
            // certainly landed on a Cloudflare/error page rather than a real
            // "no results" page, so bail instead of letting this empty result
            // be negative-cached.
            if entries.is_empty() {
                anyhow::bail!("no <h1> found — page does not look like a CardMarket card page");
            }
            String::new()
        }
    };

    if !heading_text.is_empty() && !title_contains(card_name, &heading_text) {
        anyhow::bail!(
            "h1 mismatch: got '{}', expected '{}'",
            heading_text,
            card_name
        );
    }

    if entries.is_empty() && heading_text.is_empty() {
        anyhow::bail!("empty <h1> — page does not look like a CardMarket card page");
    }

    Ok(entries)
}

// ── AJAX client helper ────────────────────────────────────────────────────

/// Build a `reqwest::blocking::Client` that carries the cookies from a
/// headless-browser session (especially the `cf_clearance` cookie).
fn build_ajax_client(
    cookies: &[Cookie],
    proxy: Option<&str>,
) -> anyhow::Result<reqwest::blocking::Client> {
    let jar = Arc::new(Jar::default());
    let base_url: reqwest::Url = "https://www.cardmarket.com".parse().unwrap();

    for cookie in cookies {
        jar.add_cookie_str(&format!("{}={}", cookie.name, cookie.value), &base_url);
    }

    let mut builder = reqwest::blocking::Client::builder()
        .cookie_provider(jar)
        .user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
             (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .timeout(Duration::from_secs(TIMEOUT_SECS));

    if let Some(proxy_url) = proxy {
        builder =
            builder.proxy(reqwest::Proxy::all(proxy_url).context("Invalid CardMarket proxy URL")?);
    }

    builder.build().context("Failed to build AJAX client")
}

// ── Shared helpers ──────────────────────────────────────────────────────────

/// Map is_international/is_private flags to a store prefix string.
fn store_prefix_from_flags(is_international: bool) -> &'static str {
    if is_international {
        STORE_PREFIX_INT
    } else {
        STORE_PREFIX
    }
}

/// Convert a CardMarket user‑profile URL into a filtered Singles offer URL
/// that scopes results to a particular card name.
///
/// Input:  `https://www.cardmarket.com/en/Magic/Users/91since`
/// Output: `https://www.cardmarket.com/en/Magic/Users/91since/Offers/Singles?name=Ambitious%20augmenter&sortBy=name_asc`
fn make_cardmarket_offer_url(seller_url: &str, card_name: &str) -> String {
    let encoded = percent_encode_card_name(card_name);
    format!("{seller_url}/Offers/Singles?name={encoded}&sortBy=name_asc")
}

/// Percent-encode a card name for use in a CardMarket query parameter.
fn percent_encode_card_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '~' {
                c.to_string()
            } else {
                format!("%{:02X}", c as u8)
            }
        })
        .collect()
}

/// Convert seller entries to StoreResults with price conversion, VAT, and
/// store-prefix formatting.
fn sellers_to_results(
    entries: Vec<SellerEntry>,
    card_name: &str,
    is_international: bool,
) -> Vec<StoreResult> {
    let store_prefix = store_prefix_from_flags(is_international);
    entries
        .into_iter()
        .filter(|e| e.item_count > 0 && !shipping::is_blacklisted(&e.name))
        .map(|e| {
            let mut price_oere = (e.price_eur_cents as f64 * EUR_TO_NOK).round() as u32;
            if is_international {
                price_oere = (price_oere as f64 * VAT_MULTIPLIER).round() as u32;
            }
            StoreResult {
                store_name: format!("{}: {}", store_prefix, e.name),
                card_name: card_name.to_string(),
                price: price_oere,
                url: make_cardmarket_offer_url(&e.url, card_name),
            }
        })
        .collect()
}

/// JSON shape produced by the browser JS snippet.
#[derive(Deserialize)]
struct RescueSellerJson {
    n: String,
    p: String,
    c: u32,
    u: String,
}

/// Parse seller JSON from the browser snippet and convert to StoreResults.
pub(crate) fn sellers_from_json(
    json: &str,
    card_name: &str,
    sub_key: &str,
) -> anyhow::Result<Vec<StoreResult>> {
    let raw: Vec<RescueSellerJson> =
        serde_json::from_str(json).context("Failed to parse rescue JSON")?;

    let is_international = match sub_key {
        STORE_PREFIX => false,
        STORE_PREFIX_INT => true,
        _ => anyhow::bail!("Unknown sub_key: {}", sub_key),
    };

    let entries: Vec<SellerEntry> = raw
        .into_iter()
        .filter(|s| !s.n.is_empty() && !s.p.is_empty())
        .filter_map(|s| {
            let price_eur_cents = parse_eur_price(&s.p)?;
            Some(SellerEntry {
                name: s.n,
                price_eur_cents,
                item_count: s.c,
                url: s.u,
            })
        })
        .collect();

    Ok(sellers_to_results(entries, card_name, is_international))
}

fn extract_csrf(document: &scraper::Html) -> anyhow::Result<String> {
    let sel = scraper::Selector::parse("input[name=__cmtkn]")
        .map_err(|e| anyhow::anyhow!("CSS: {}", e))?;
    document
        .select(&sel)
        .next()
        .and_then(|el| el.value().attr("value"))
        .map(str::to_string)
        .context("CSRF token not found on page")
}

fn extract_metacard_id(document: &scraper::Html) -> anyhow::Result<u32> {
    extract_hidden_id(document, "idMetacard")
}

fn extract_product_id(document: &scraper::Html) -> anyhow::Result<u32> {
    extract_hidden_id(document, "idProduct")
}

fn extract_hidden_id(document: &scraper::Html, name: &str) -> anyhow::Result<u32> {
    let selector = format!("input[name={name}]");
    let sel = scraper::Selector::parse(&selector)
        .map_err(|e| anyhow::anyhow!("CSS {}: {}", selector, e))?;
    document
        .select(&sel)
        .next()
        .and_then(|el| el.value().attr("value"))
        .and_then(|v| v.parse::<u32>().ok())
        .with_context(|| format!("{name} not found on page"))
}

// ── HTML scraping ──────────────────────────────────────────────────────────

struct SellerEntry {
    name: String,
    price_eur_cents: u32,
    item_count: u32,
    url: String,
}

fn try_extract_sellers(document: &scraper::Html) -> anyhow::Result<Vec<SellerEntry>> {
    let row_sel = scraper::Selector::parse("div.article-row")
        .map_err(|e| anyhow::anyhow!("CSS 'div.article-row': {}", e))?;

    let seller_link_sel = scraper::Selector::parse("span.seller-name a")
        .map_err(|e| anyhow::anyhow!("CSS 'span.seller-name a': {}", e))?;

    let price_sel = scraper::Selector::parse("div.col-offer span.color-primary.fw-bold")
        .map_err(|e| anyhow::anyhow!("CSS price: {}", e))?;

    let count_sel = scraper::Selector::parse("div.col-offer span.item-count")
        .map_err(|e| anyhow::anyhow!("CSS item count: {}", e))?;

    let mut entries: Vec<SellerEntry> = Vec::new();

    for row in document.select(&row_sel) {
        let seller_el = match row.select(&seller_link_sel).next() {
            Some(el) => el,
            None => continue,
        };

        let name = seller_el.text().collect::<String>().trim().to_string();
        let url = seller_el
            .value()
            .attr("href")
            .map(|href| {
                if href.starts_with("http") {
                    href.to_string()
                } else {
                    format!("https://www.cardmarket.com{href}")
                }
            })
            .unwrap_or_default();

        if name.is_empty() || url.is_empty() {
            continue;
        }

        let price_eur_cents = match row.select(&price_sel).next() {
            Some(el) => {
                let text = el.text().collect::<String>();
                match parse_eur_price(&text) {
                    Some(p) => p,
                    None => continue,
                }
            }
            None => continue,
        };

        let item_count = row
            .select(&count_sel)
            .next()
            .and_then(|el| {
                let text = el.text().collect::<String>();
                text.trim().parse::<u32>().ok()
            })
            .unwrap_or(1);

        entries.push(SellerEntry {
            name,
            price_eur_cents,
            item_count,
            url,
        });
    }

    Ok(entries)
}

// ── Price parsing ──────────────────────────────────────────────────────────

fn parse_eur_price(raw: &str) -> Option<u32> {
    let raw = raw.trim();

    let cleaned = raw
        .replace('€', "")
        .replace("EUR", "")
        .replace("eur", "")
        .trim()
        .to_string();

    if cleaned.is_empty() {
        return None;
    }

    let num_str: String = cleaned
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',' || *c == '.')
        .collect();

    if num_str.is_empty() {
        return None;
    }

    if num_str.contains(',') {
        let (whole_part, frac_part) = num_str.split_once(',')?;
        let whole_str: String = whole_part.chars().filter(|c| c.is_ascii_digit()).collect();
        let whole: u32 = if whole_str.is_empty() {
            0
        } else {
            whole_str.parse().ok()?
        };
        let frac_str: String = frac_part
            .chars()
            .filter(|c| c.is_ascii_digit())
            .take(2)
            .collect();
        let frac: u32 = match frac_str.len() {
            0 => 0,
            1 => frac_str.parse::<u32>().ok()? * 10,
            _ => frac_str.parse().ok()?,
        };
        if frac >= 100 {
            return None;
        }
        return Some(whole * 100 + frac);
    }

    if num_str.contains('.') {
        let (whole_str, frac_part) = num_str.split_once('.')?;
        let whole: u32 = whole_str.parse().ok()?;
        let frac_str: String = frac_part
            .chars()
            .filter(|c| c.is_ascii_digit())
            .take(2)
            .collect();
        let frac: u32 = match frac_str.len() {
            0 => 0,
            1 => frac_str.parse::<u32>().ok()? * 10,
            _ => frac_str.parse().ok()?,
        };
        if frac >= 100 {
            return None;
        }
        return Some(whole * 100 + frac);
    }

    let whole: u32 = num_str.parse().ok()?;
    Some(whole * 100)
}

/// Extract the base64-encoded content from <rows>...</rows> in the AJAX XML response.
fn extract_ajax_rows(xml: &str) -> Option<&str> {
    let start = xml.find("<rows>")? + 6;
    let end = xml[start..].find("</rows>")?;
    Some(&xml[start..start + end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_title_to_slug() {
        assert_eq!(title_to_slug("Evolving Wilds"), "Evolving-Wilds");
        assert_eq!(title_to_slug("Find // Finality"), "Find-Finality");
        assert_eq!(title_to_slug("Hydra's Growth"), "Hydras-Growth");
        assert_eq!(
            title_to_slug("Vault 101: Birthday Party"),
            "Vault-101-Birthday-Party"
        );
    }

    #[test]
    fn test_parse_eur_price() {
        assert_eq!(parse_eur_price("0,02 €"), Some(2));
        assert_eq!(parse_eur_price("1,50 €"), Some(150));
        assert_eq!(parse_eur_price("10,00 €"), Some(1000));
        assert_eq!(parse_eur_price("123,45 €"), Some(12345));
        assert_eq!(parse_eur_price("0.02 EUR"), Some(2));
        assert_eq!(parse_eur_price("1.50"), Some(150));
        assert_eq!(parse_eur_price(""), None);
        assert_eq!(parse_eur_price("N/A"), None);
    }

    #[test]
    fn test_eur_to_nok_conversion() {
        // €1.00 ≈ 11.70 NOK → 1170 oere (± round)
        let eur_cents = 100u32;
        let nok_oere = (eur_cents as f64 * EUR_TO_NOK).round() as u32;
        let expected_vat = (nok_oere as f64 * VAT_MULTIPLIER).round() as u32;
        // Just verify the constants are reasonable
        assert!(EUR_TO_NOK > 10.0 && EUR_TO_NOK < 13.0);
        assert!(VAT_MULTIPLIER > 1.2 && VAT_MULTIPLIER < 1.3);
        assert!(nok_oere > 1000);
        assert!(expected_vat > nok_oere);
    }

    #[test]
    fn test_wrong_card_redirect() {
        // h1 mismatch should bail
        let html = r#"<html><body><h1>Wrong Card</h1></body></html>"#;
        let document = Html::parse_document(html);
        let heading_sel = scraper::Selector::parse("h1").unwrap();
        if let Some(heading) = document.select(&heading_sel).next() {
            let heading_text = heading.text().collect::<String>().trim().to_string();
            assert!(!title_contains("Lightning Bolt", &heading_text));
        }
    }

    #[test]
    fn test_find_single_set_product_url() {
        let html = r#"
            <html><body>
              <a href="/en/Magic/Products/Singles/Champions-of-Kamigawa/Lantern-Lit-Graveyard">
                Lantern-Lit Graveyard
              </a>
            </body></html>
        "#;
        assert_eq!(
            find_product_url("Lantern-Lit Graveyard", html).unwrap(),
            "https://www.cardmarket.com/en/Magic/Products/Singles/Champions-of-Kamigawa/Lantern-Lit-Graveyard"
        );
    }

    #[test]
    fn test_find_product_url_ignores_other_cards() {
        let html = r#"
            <a href="/en/Magic/Products/Singles/Some-Set/Other-Card">Other Card</a>
        "#;
        assert!(find_product_url("Lantern-Lit Graveyard", html).is_err());
    }
}
