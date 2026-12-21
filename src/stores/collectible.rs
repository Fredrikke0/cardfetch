use super::{title_contains, Store, StoreResult};
use anyhow::Context;
use serde::Deserialize;

const SEARCH_API_URL: &str = "https://collectible.no/api/search/";
const STORE_NAME: &str = "collectible.no";
const TIMEOUT_SECS: u64 = 30;
const PER_PAGE: u32 = 100;
const MAX_PAGES: u32 = 10;

pub struct Collectible;

impl Collectible {
    pub fn new() -> Self {
        Collectible
    }
}

#[derive(Deserialize)]
struct SearchResponse {
    #[serde(default)]
    hits: Vec<SearchHit>,
    #[serde(rename = "totalPages", default)]
    total_pages: u32,
}

#[derive(Deserialize)]
struct SearchHit {
    name: String,
    slug: String,
    price: f64,
    #[serde(rename = "inStock", default)]
    in_stock: bool,
}

impl Store for Collectible {
    fn name(&self) -> &str {
        STORE_NAME
    }

    fn timeout_secs(&self) -> u64 {
        TIMEOUT_SECS
    }

    fn search(
        &self,
        client: &reqwest::blocking::Client,
        card_name: &str,
    ) -> anyhow::Result<Vec<StoreResult>> {
        // The new collectible.no frontend exposes a JSON search API. It is
        // only served to browser user agents (the store client uses one);
        // other user agents get the legacy WooCommerce site, which has no
        // /api/search/ endpoint.
        //
        // Results are sorted cheapest-first, so the first page containing an
        // in-stock match has the cheapest matching listing. We only need that
        // page; later pages can only contain more expensive matches.
        let mut page = 1u32;
        loop {
            let mut url = reqwest::Url::parse(SEARCH_API_URL)
                .context("Invalid collectible.no search API URL")?;
            url.query_pairs_mut()
                .append_pair("q", card_name)
                .append_pair("perPage", &PER_PAGE.to_string())
                .append_pair("sort", "price_asc")
                .append_pair("page", &page.to_string());

            let response = client
                .get(url)
                .send()
                .context("Failed to send collectible.no search request")?;

            if !response.status().is_success() {
                anyhow::bail!(
                    "collectible.no search returned HTTP {}",
                    response.status().as_u16()
                );
            }

            let body: SearchResponse = response
                .json()
                .context("Failed to parse collectible.no search response")?;

            let results: Vec<StoreResult> = body
                .hits
                .into_iter()
                .filter(|hit| hit.in_stock && title_contains(card_name, &hit.name))
                .map(|hit| StoreResult {
                    store_name: STORE_NAME.to_string(),
                    card_name: card_name.to_string(),
                    price: price_to_ore(hit.price),
                    url: format!("https://collectible.no/home/{}/", hit.slug),
                })
                .collect();

            if !results.is_empty() || page >= body.total_pages || page >= MAX_PAGES {
                return Ok(results);
            }

            page += 1;
        }
    }
}

/// Convert a price in kroner (as returned by the API) to øre.
fn price_to_ore(price: f64) -> u32 {
    (price * 100.0).round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_price_to_ore() {
        assert_eq!(price_to_ore(11.63), 1163);
        assert_eq!(price_to_ore(24.84), 2484);
        assert_eq!(price_to_ore(4.18), 418);
        assert_eq!(price_to_ore(240.0), 24000);
    }
}
