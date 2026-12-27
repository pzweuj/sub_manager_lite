use std::collections::{BTreeMap, HashMap};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::models::{micros, valid_currency, BillingCycle};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub const FRANKFURTER_API: &str = "https://api.frankfurter.dev/v2";

#[derive(Serialize, ToSchema)]
pub struct StatsResponse {
    pub total_cost: f64,
    pub base_currency: String,
    pub active_count: usize,
    pub period: String,
    pub breakdown_by_category: BTreeMap<String, f64>,
    pub breakdown_by_currency: BTreeMap<String, f64>,
    pub rates_used: Option<BTreeMap<String, f64>>,
    pub rates_available: bool,
}

// 使用百万分之一货币单位入库，分摊时保留额外六位精度，汇总后统一舍入。
const PRECISION: i128 = 1_000_000_000_000;
const EXTRA: i128 = 1_000_000;
fn factor(period: &str, cycle: BillingCycle) -> (i128, i128) {
    match (period == "yearly", cycle) {
        (true, BillingCycle::Daily) => (365, 1),
        (false, BillingCycle::Daily) => (365, 12),
        (true, BillingCycle::Weekly) => (52, 1),
        (false, BillingCycle::Weekly) => (433, 100),
        (true, BillingCycle::Monthly) => (12, 1),
        (false, BillingCycle::Yearly) => (1, 12),
        _ => (1, 1),
    }
}

pub fn period_cost(period: &str, cycle: BillingCycle, interval: i64, price: f64) -> f64 {
    let (n, d) = factor(period, cycle);
    price * n as f64 / d as f64 / interval.max(1) as f64
}

pub(crate) struct Cost {
    amount: i128,
    currency: String,
    category: String,
}

impl Cost {
    pub fn paid(amount: i64, currency: String, category: String) -> Self {
        Self {
            amount: i128::from(amount) * EXTRA,
            currency,
            category,
        }
    }

    pub fn projected(r: &crate::db::SubRow, period: &str) -> Option<Self> {
        let (n, d) = factor(period, r.billing_cycle);
        let d = d * i128::from(r.billing_interval.max(1));
        let mut cost = Self::paid(micros(r.price)?, r.currency.clone(), r.category.clone());
        cost.amount = (cost.amount * n + d / 2) / d;
        Some(cost)
    }
}

#[derive(Serialize, ToSchema)]
pub struct Totals {
    pub total_cost: f64,
    pub breakdown_by_category: BTreeMap<String, f64>,
    pub breakdown_by_currency: BTreeMap<String, f64>,
    pub rates_used: Option<BTreeMap<String, f64>>,
    pub rates_available: bool,
}

fn amounts(map: BTreeMap<String, i128>) -> BTreeMap<String, f64> {
    map.into_iter()
        .map(|(k, v)| (k, v as f64 / PRECISION as f64))
        .collect()
}

pub(crate) async fn summarize(client: &Client, costs: Vec<Cost>, base: &str) -> Totals {
    let mut raw = BTreeMap::new();
    let mut categories = BTreeMap::new();
    let mut used = BTreeMap::new();
    let mut total = 0i128;
    for c in &costs {
        *raw.entry(c.currency.clone()).or_default() += c.amount;
    }
    let currencies: Vec<_> = raw.keys().cloned().collect();
    let rates = fetch_all_rates_to_base(client, &currencies, base).await;
    for c in costs {
        if let Some(Some(rate)) = rates.get(&c.currency) {
            // 用商和余数拆分，避免大额年费与高汇率的中间乘积溢出。
            let scaled = (rate * PRECISION as f64).round() as i128;
            let value = (c.amount / PRECISION) * scaled
                + ((c.amount % PRECISION) * scaled + PRECISION / 2) / PRECISION;
            total += value;
            used.insert(c.currency, *rate);
            *categories.entry(c.category).or_default() += value;
        }
    }
    let cent = PRECISION / 100;
    Totals {
        total_cost: ((total + cent / 2) / cent) as f64 / 100.0,
        breakdown_by_category: amounts(categories),
        breakdown_by_currency: amounts(raw),
        rates_used: (!used.is_empty()).then_some(used),
        rates_available: rates.values().all(Option::is_some),
    }
}

#[derive(Deserialize)]
struct ExchangeRate {
    base: String,
    quote: String,
    rate: f64,
}

type Rates = HashMap<String, Option<f64>>;
struct Cached {
    fetched: Instant,
    retry: Instant,
    rates: Rates,
}

type RateCache = HashMap<(String, Vec<String>), Cached>;
static CACHE: LazyLock<Mutex<RateCache>> = LazyLock::new(Default::default);
const TTL: Duration = Duration::from_secs(6 * 3600);
const MAX_AGE: Duration = Duration::from_secs(24 * 3600);

/// 保留请求中的币种名称作为键，缺少汇率时交给统计接口按原有规则降级。
pub async fn fetch_all_rates_to_base(
    client: &Client,
    currencies: &[String],
    base: &str,
) -> HashMap<String, Option<f64>> {
    if currencies.iter().all(|c| c.eq_ignore_ascii_case(base)) {
        return fetch(client, currencies, base).await;
    }
    let key = (base.to_owned(), currencies.to_vec());
    let now = Instant::now();
    {
        let mut cache = CACHE.lock().await;
        cache.retain(|_, entry| entry.fetched.elapsed() < MAX_AGE);
        if let Some(entry) = cache.get(&key) {
            if entry.retry > now {
                return entry.rates.clone();
            }
        }
    }
    let rates = fetch(client, currencies, base).await;
    let now = Instant::now();
    let mut cache = CACHE.lock().await;
    let complete = rates.values().all(Option::is_some);
    if !complete {
        if let Some(entry) = cache.get_mut(&key) {
            if entry.fetched.elapsed() < MAX_AGE && entry.rates.values().all(Option::is_some) {
                entry.retry = now + Duration::from_secs(60);
                tracing::warn!("汇率刷新失败，使用 24 小时内的缓存");
                return entry.rates.clone();
            }
        }
    }
    if cache.len() >= 64 {
        if let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, v)| v.fetched)
            .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest);
        }
    }
    let retry = now
        + if complete {
            TTL
        } else {
            Duration::from_secs(60)
        };
    cache.insert(
        key,
        Cached {
            rates: rates.clone(),
            fetched: now,
            retry,
        },
    );
    rates
}

async fn fetch(client: &Client, currencies: &[String], base: &str) -> Rates {
    let mut rates = HashMap::new();
    if currencies.is_empty() {
        return rates;
    }

    rates.insert(base.to_owned(), Some(1.0));
    let mut quotes = Vec::new();
    for currency in currencies {
        if currency.eq_ignore_ascii_case(base) {
            rates.insert(currency.clone(), Some(1.0));
        } else {
            rates.insert(currency.clone(), None);
            if valid_currency(currency) {
                quotes.push(currency.to_ascii_uppercase());
            }
        }
    }
    if quotes.is_empty() {
        return rates;
    }

    let response = client
        .get(format!("{FRANKFURTER_API}/rates"))
        .query(&[
            ("base", base.to_ascii_uppercase()),
            ("quotes", quotes.join(",")),
        ])
        .send()
        .await;
    let Ok(response) = response.and_then(reqwest::Response::error_for_status) else {
        tracing::warn!("汇率请求失败");
        return rates;
    };
    let Ok(rows) = response.json::<Vec<ExchangeRate>>().await else {
        tracing::warn!("汇率响应格式无效");
        return rates;
    };

    // v2 返回一单位基准货币能兑换的外币数量，统计从外币折回基准货币。
    let conversions: HashMap<_, _> = rows
        .into_iter()
        .filter(|row| row.base.eq_ignore_ascii_case(base) && row.rate > 0.0)
        .map(|row| (row.quote.to_ascii_uppercase(), row.rate.recip()))
        .filter(|(_, rate)| (1e-12..=1e10).contains(rate))
        .collect();
    for (currency, rate) in &mut rates {
        if rate.is_none() {
            *rate = conversions.get(&currency.to_ascii_uppercase()).copied();
        }
    }
    rates
}
