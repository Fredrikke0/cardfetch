use anyhow::{bail, Context};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

const COLLECTIBLE_STORE: &str = "collectible.no";
const POKEBOKS_STORE: &str = "pokeboks.no";
const OUTLAND_STORE: &str = "outland.no";

const OUTLAND_GRAPHQL_URL: &str = "https://www.outland.no/api/graphql";
const OUTLAND_CART_PAGE_URL: &str = "https://www.outland.no/cart";

#[derive(Deserialize)]
pub struct BasketRequest {
    pub store: String,
    pub items: Vec<BasketItem>,
}

#[derive(Deserialize)]
pub struct BasketItem {
    pub url: String,
    #[serde(default = "default_qty")]
    pub qty: u32,
}

fn default_qty() -> u32 {
    1
}

#[derive(Serialize)]
pub struct BasketResponse {
    pub cart_url: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<serde_json::Value>,
}

pub fn is_supported_store(store: &str) -> bool {
    matches!(store, COLLECTIBLE_STORE | POKEBOKS_STORE | OUTLAND_STORE)
}

pub fn fill_basket(req: &BasketRequest) -> anyhow::Result<BasketResponse> {
    match req.store.as_str() {
        COLLECTIBLE_STORE => fill_woocommerce_basket(&req.items, &COLLECTIBLE_CONFIG),
        POKEBOKS_STORE => fill_woocommerce_basket(&req.items, &POKEBOKS_CONFIG),
        OUTLAND_STORE => fill_outland_basket(&req.items),
        other => bail!("Unsupported store: {other}"),
    }
}

// ── Shared helpers ───────────────────────────────────────────────────────────

fn build_client() -> anyhow::Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent("CardFetch/0.1")
        .timeout(Duration::from_secs(30))
        .build()
        .context("Failed to build HTTP client")
}

/// Merge duplicate listings while preserving first-seen order.
fn merge_items<F>(
    items: &[BasketItem],
    store: &str,
    key_fn: F,
) -> anyhow::Result<(Vec<String>, HashMap<String, u32>)>
where
    F: Fn(&str) -> Option<String>,
{
    let mut order = Vec::new();
    let mut qty_by_key = HashMap::new();
    for item in items {
        let key = key_fn(&item.url)
            .with_context(|| format!("Not a {store} listing URL: {}", item.url))?;
        if !qty_by_key.contains_key(&key) {
            order.push(key.clone());
        }
        *qty_by_key.entry(key).or_insert(0) += item.qty.max(1);
    }
    Ok((order, qty_by_key))
}

/// Extract the last path segment from a listing URL, validating the host.
fn listing_slug(url: &str, store_host: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    if host != store_host && !host.ends_with(&format!(".{store_host}")) {
        return None;
    }
    let trimmed = parsed.path().trim_end_matches('/');
    let slug = trimmed.rsplit('/').next()?;
    if slug.is_empty() {
        None
    } else {
        Some(slug.to_string())
    }
}

// ── WooCommerce Store API (collectible.no, pokeboks.no) ──────────────────────

struct WooCommerceConfig {
    store_host: &'static str,
    products_url: &'static str,
    cart_url: &'static str,
    batch_url: &'static str,
    cart_page_url: &'static str,
}

const COLLECTIBLE_CONFIG: WooCommerceConfig = WooCommerceConfig {
    store_host: COLLECTIBLE_STORE,
    products_url: "https://collectible.no/wp-json/wc/store/v1/products",
    cart_url: "https://collectible.no/wp-json/wc/store/v1/cart",
    batch_url: "https://collectible.no/wp-json/wc/store/v1/batch",
    cart_page_url: "https://collectible.no/handlekurv/",
};

const POKEBOKS_CONFIG: WooCommerceConfig = WooCommerceConfig {
    store_host: POKEBOKS_STORE,
    products_url: "https://pokeboks.no/wp-json/wc/store/v1/products",
    cart_url: "https://pokeboks.no/wp-json/wc/store/v1/cart",
    batch_url: "https://pokeboks.no/wp-json/wc/store/v1/batch",
    cart_page_url: "https://pokeboks.no/handlekurv/",
};

#[derive(Deserialize)]
struct StoreProduct {
    id: u64,
    sku: String,
    slug: String,
    name: String,
}

#[derive(Serialize)]
struct BatchRequest {
    requests: Vec<BatchItem>,
}

#[derive(Serialize)]
struct BatchItem {
    path: &'static str,
    method: &'static str,
    body: AddItemBody,
}

#[derive(Serialize)]
struct AddItemBody {
    id: u64,
    quantity: u32,
}

#[derive(Deserialize)]
struct BatchResponse {
    #[serde(default)]
    responses: Vec<BatchItemResponse>,
}

#[derive(Deserialize)]
struct BatchItemResponse {
    status: u16,
    #[serde(default)]
    body: serde_json::Value,
}

fn fill_woocommerce_basket(
    items: &[BasketItem],
    cfg: &WooCommerceConfig,
) -> anyhow::Result<BasketResponse> {
    if items.is_empty() {
        bail!("No items provided.");
    }

    let (order, qty_by_slug) = merge_items(items, cfg.store_host, |url| {
        listing_slug(url, cfg.store_host)
    })?;
    let client = build_client()?;

    // Resolve slugs to product IDs through the Store API.  The endpoint
    // paginates (default 10 per page), so request the maximum page size and
    // chunk larger lists to avoid silently dropping products.
    let mut by_slug: HashMap<String, (u64, String, String)> = HashMap::new();
    for chunk in order.chunks(100) {
        let mut products_url =
            reqwest::Url::parse(cfg.products_url).context("Invalid products URL")?;
        products_url
            .query_pairs_mut()
            .append_pair("slug", &chunk.join(","))
            .append_pair("per_page", "100");
        let products_resp = client
            .get(products_url)
            .send()
            .with_context(|| format!("Failed to resolve {} products", cfg.store_host))?;
        if !products_resp.status().is_success() {
            bail!(
                "{} product lookup returned HTTP {}",
                cfg.store_host,
                products_resp.status().as_u16()
            );
        }
        let products: Vec<StoreProduct> = products_resp
            .json()
            .with_context(|| format!("Failed to parse {} product lookup", cfg.store_host))?;
        for product in products {
            by_slug.insert(product.slug, (product.id, product.sku, product.name));
        }
    }

    let mut requests: Vec<BatchItem> = Vec::with_capacity(order.len());
    let mut request_meta: Vec<(String, String, String)> = Vec::with_capacity(order.len());
    let mut problems: Vec<serde_json::Value> = Vec::new();
    for slug in &order {
        let Some((id, sku, name)) = by_slug.get(slug) else {
            problems.push(serde_json::json!({
                "slug": slug,
                "status": "not_found",
            }));
            continue;
        };
        let qty = *qty_by_slug.get(slug).unwrap_or(&1);
        requests.push(BatchItem {
            path: "/wc/store/v1/cart/add-item",
            method: "POST",
            body: AddItemBody {
                id: *id,
                quantity: qty,
            },
        });
        request_meta.push((slug.clone(), sku.clone(), name.clone()));
    }
    if requests.is_empty() {
        bail!(
            "{} product not found for any requested item",
            cfg.store_host
        );
    }

    // Start a fresh guest cart and capture its Cart-Token.
    let cart_resp = client
        .get(cfg.cart_url)
        .send()
        .with_context(|| format!("Failed to create {} cart", cfg.store_host))?;
    if !cart_resp.status().is_success() {
        bail!(
            "{} cart creation returned HTTP {}",
            cfg.store_host,
            cart_resp.status().as_u16()
        );
    }
    let cart_token = cart_resp
        .headers()
        .get("cart-token")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .with_context(|| format!("{} cart response had no Cart-Token", cfg.store_host))?;

    // Add all items in one Store API batch request.
    let batch_resp = client
        .post(cfg.batch_url)
        .header("Cart-Token", &cart_token)
        .json(&BatchRequest { requests })
        .send()
        .with_context(|| format!("Failed to add items to {} cart", cfg.store_host))?;
    if !batch_resp.status().is_success() {
        bail!(
            "{} cart batch returned HTTP {}",
            cfg.store_host,
            batch_resp.status().as_u16()
        );
    }
    let batch: BatchResponse = batch_resp
        .json()
        .with_context(|| format!("Failed to parse {} cart batch response", cfg.store_host))?;

    let mut added = 0usize;
    for (i, resp) in batch.responses.iter().enumerate() {
        if (200..300).contains(&resp.status) {
            added += 1;
            continue;
        }
        let (slug, sku, name) = request_meta.get(i).cloned().unwrap_or_default();
        let message = resp
            .body
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("could not be added")
            .to_string();
        problems.push(serde_json::json!({
            "slug": slug,
            "sku": sku,
            "name": name,
            "status": "error",
            "message": message,
        }));
    }
    if added == 0 {
        bail!("No items could be added to the {} basket", cfg.store_host);
    }

    let mut cart_page = reqwest::Url::parse(cfg.cart_page_url).context("Invalid cart page URL")?;
    cart_page
        .query_pairs_mut()
        .append_pair("session", &cart_token);

    Ok(BasketResponse {
        cart_url: cart_page.to_string(),
        problems,
    })
}

// ── Outland (Magento GraphQL) ────────────────────────────────────────────────

#[derive(Deserialize)]
struct GraphQlEnvelope<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GraphQlError>,
}

#[derive(Deserialize)]
struct GraphQlError {
    message: String,
}

fn outland_gql<T: DeserializeOwned>(
    client: &reqwest::blocking::Client,
    query: &str,
    variables: serde_json::Value,
) -> anyhow::Result<T> {
    let body = serde_json::json!({ "query": query, "variables": variables });
    let resp = client
        .post(OUTLAND_GRAPHQL_URL)
        .json(&body)
        .send()
        .context("Failed to call outland.no GraphQL")?;
    if !resp.status().is_success() {
        bail!(
            "outland.no GraphQL returned HTTP {}",
            resp.status().as_u16()
        );
    }
    let envelope: GraphQlEnvelope<T> = resp
        .json()
        .context("Failed to parse outland.no GraphQL response")?;
    if !envelope.errors.is_empty() {
        let msg = envelope
            .errors
            .iter()
            .map(|e| e.message.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        bail!("outland.no GraphQL error: {}", msg);
    }
    envelope
        .data
        .context("outland.no GraphQL response had no data")
}

const OUTLAND_PRODUCTS_QUERY: &str = r#"query($keys: [String]) {
  products(filter: { url_key: { in: $keys } }, pageSize: 100) {
    items {
      __typename
      sku
      name
      url_key
      stock_status
      ... on ConfigurableProduct {
        variants {
          product {
            sku
            name
            stock_status
            price_range { minimum_price { final_price { value } } }
          }
        }
      }
    }
  }
}"#;

const OUTLAND_CREATE_CART_MUTATION: &str = "mutation { createEmptyCart }";

const OUTLAND_ADD_TO_CART_MUTATION: &str = r#"mutation($cartId: String!, $items: [CartItemInput!]!) {
  addProductsToCart(cartId: $cartId, cartItems: $items) {
    cart { id total_quantity items { quantity product { sku name } } }
    user_errors { code message }
  }
}"#;

#[derive(Deserialize)]
struct OutlandProductsData {
    products: OutlandProducts,
}

#[derive(Deserialize)]
struct OutlandProducts {
    items: Vec<OutlandProduct>,
}

#[derive(Deserialize)]
struct OutlandProduct {
    #[serde(rename = "__typename")]
    typename: String,
    sku: String,
    name: String,
    url_key: String,
    stock_status: String,
    #[serde(default)]
    variants: Vec<OutlandVariant>,
}

#[derive(Deserialize)]
struct OutlandVariant {
    product: OutlandVariantProduct,
}

#[derive(Deserialize)]
struct OutlandVariantProduct {
    sku: String,
    name: String,
    stock_status: String,
    price_range: OutlandPriceRange,
}

#[derive(Deserialize)]
struct OutlandPriceRange {
    minimum_price: OutlandMinimumPrice,
}

#[derive(Deserialize)]
struct OutlandMinimumPrice {
    final_price: OutlandMoney,
}

#[derive(Deserialize)]
struct OutlandMoney {
    value: f64,
}

#[derive(Deserialize)]
struct OutlandCreateCartData {
    #[serde(rename = "createEmptyCart")]
    create_empty_cart: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OutlandAddData {
    add_products_to_cart: OutlandAddResult,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OutlandAddResult {
    cart: OutlandCart,
    #[serde(default)]
    user_errors: Vec<OutlandUserError>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OutlandCart {
    total_quantity: u32,
    #[serde(default)]
    items: Vec<OutlandCartItem>,
}

#[derive(Deserialize)]
struct OutlandCartItem {
    quantity: u32,
    product: OutlandCartProduct,
}

#[derive(Deserialize)]
struct OutlandCartProduct {
    sku: String,
    name: String,
}

#[derive(Deserialize)]
struct OutlandUserError {
    code: String,
    message: String,
}

fn fill_outland_basket(items: &[BasketItem]) -> anyhow::Result<BasketResponse> {
    if items.is_empty() {
        bail!("No items provided.");
    }

    let (order, qty_by_key) =
        merge_items(items, OUTLAND_STORE, |url| listing_slug(url, OUTLAND_STORE))?;
    let client = build_client()?;

    // Resolve listing URL keys to in-stock variant SKUs.
    let mut by_key: HashMap<String, (String, String)> = HashMap::new();
    for chunk in order.chunks(100) {
        let data: OutlandProductsData = outland_gql(
            &client,
            OUTLAND_PRODUCTS_QUERY,
            serde_json::json!({ "keys": chunk }),
        )?;
        for product in data.products.items {
            let OutlandProduct {
                typename,
                sku,
                name,
                url_key,
                stock_status,
                variants,
            } = product;
            let chosen = if typename == "ConfigurableProduct" {
                variants
                    .into_iter()
                    .filter(|v| v.product.stock_status == "IN_STOCK")
                    .min_by(|a, b| {
                        a.product
                            .price_range
                            .minimum_price
                            .final_price
                            .value
                            .partial_cmp(&b.product.price_range.minimum_price.final_price.value)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map(|v| (v.product.sku, v.product.name))
            } else if stock_status == "IN_STOCK" {
                Some((sku, name))
            } else {
                None
            };
            if let Some((sku, name)) = chosen {
                by_key.insert(url_key, (sku, name));
            }
        }
    }

    let mut cart_items: Vec<(String, u32)> = Vec::new();
    let mut problems: Vec<serde_json::Value> = Vec::new();
    for key in &order {
        let Some((sku, _name)) = by_key.get(key) else {
            problems.push(serde_json::json!({
                "slug": key,
                "status": "not_found",
            }));
            continue;
        };
        let qty = *qty_by_key.get(key).unwrap_or(&1);
        cart_items.push((sku.clone(), qty));
    }
    if cart_items.is_empty() {
        bail!("outland.no product not found for any requested item");
    }

    let create: OutlandCreateCartData =
        outland_gql(&client, OUTLAND_CREATE_CART_MUTATION, serde_json::json!({}))?;
    let cart_id = create.create_empty_cart;

    let variables = serde_json::json!({
        "cartId": cart_id,
        "items": cart_items
            .iter()
            .map(|(sku, qty)| serde_json::json!({ "sku": sku, "quantity": qty }))
            .collect::<Vec<_>>(),
    });
    let add: OutlandAddData = outland_gql(&client, OUTLAND_ADD_TO_CART_MUTATION, variables)?;
    for err in add.add_products_to_cart.user_errors {
        problems.push(serde_json::json!({
            "status": "error",
            "code": err.code,
            "message": err.message,
        }));
    }
    if add.add_products_to_cart.cart.total_quantity == 0 {
        bail!("No items could be added to the outland.no basket");
    }

    let mut cart_url =
        reqwest::Url::parse(OUTLAND_CART_PAGE_URL).context("Invalid outland.no cart URL")?;
    cart_url.query_pairs_mut().append_pair("cart_id", &cart_id);

    Ok(BasketResponse {
        cart_url: cart_url.to_string(),
        problems,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_collectible_slug() {
        assert_eq!(
            listing_slug(
                "https://collectible.no/home/secrets-of-strixhaven-140-ambitious-augmenter-rare-g-non-foil/",
                COLLECTIBLE_STORE
            ),
            Some("secrets-of-strixhaven-140-ambitious-augmenter-rare-g-non-foil".to_string())
        );
    }

    #[test]
    fn extracts_pokeboks_slug() {
        assert_eq!(
            listing_slug(
                "https://pokeboks.no/produkt/mtg-mom-186-normal-en/",
                POKEBOKS_STORE
            ),
            Some("mtg-mom-186-normal-en".to_string())
        );
    }

    #[test]
    fn rejects_other_store_urls() {
        assert_eq!(
            listing_slug("https://outland.no/some-card", COLLECTIBLE_STORE),
            None
        );
    }
}
