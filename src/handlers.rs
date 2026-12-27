use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::extract::{
    rejection::{JsonRejection, PathRejection, QueryRejection},
    ConnectInfo, Path, Query, Request, State,
};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{Duration, NaiveDate};
use serde::Deserialize;
use serde_json::json;

use crate::auth;
use crate::db::{self, SubRow};
use crate::error;
use crate::models::*;
use crate::state::AppState;
use crate::stats;

// ──────────────────────── helpers ────────────────────────

fn get_token(headers: &HeaderMap) -> Option<&str> {
    headers.get("X-API-Token").and_then(|v| v.to_str().ok())
}

// ──────────────────────── 中间件 ────────────────────────

/// 全局限流中间件（IP 滑窗 + 鉴权失败冷却）。
pub async fn rate_limit_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|a| a.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let ip = state.limiter.client_ip(peer, req.headers());
    if !state.limiter.allow(ip) {
        return error::err(StatusCode::TOO_MANY_REQUESTS, "请求过于频繁，请稍后再试");
    }
    let resp = next.run(req).await;
    if resp.status() == StatusCode::UNAUTHORIZED {
        state.limiter.record_failure(ip);
    }
    resp
}

/// /subscriptions 路由的鉴权中间件。
pub async fn auth_middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    // `main` rejects this configuration before binding a socket. Keep the
    // same defensive response for callers that construct the router directly
    // (for example, integration tests or embedded deployments).
    if state.api_token.is_empty() {
        return error::unconfigured_token();
    }
    let token = get_token(req.headers());
    match token {
        None | Some("") => error::missing_token(),
        Some(t) if auth::token_matches(t, &state.api_token) => next.run(req).await,
        Some(_) => error::invalid_token(),
    }
}

// ──────────────────────── 查询参数 ────────────────────────

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListParams {
    /// 订阅名称搜索关键字，支持模糊匹配。
    pub name: Option<String>,
    /// 订阅状态过滤：Active 或 Canceled。
    pub status: Option<String>,
    /// 单页条数，1 至 500，省略时返回全部。
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct StatsParams {
    /// 统计周期：monthly 或 yearly。
    #[param(default = "monthly")]
    pub period: Option<String>,
    /// 基准货币代码，默认使用 BASE_CURRENCY。
    pub base_currency: Option<String>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct UpcomingParams {
    /// 查询未来 N 天内即将扣费的订阅。
    #[param(default = 7, minimum = 1, maximum = 365)]
    pub days: Option<u32>,
}

// ──────────────────────── 通用响应 ────────────────────────

#[utoipa::path(
    get,
    path = "/",
    tag = "系统",
    summary = "服务健康检查",
    responses((status = 200, description = "服务运行正常"))
)]
pub async fn root() -> Json<serde_json::Value> {
    Json(json!({
        "service": "Sub Manager Lite",
        "status": "running",
        "version": env!("CARGO_PKG_VERSION"),
        "docs": "/docs"
    }))
}

fn row_response(
    conn: &rusqlite::Connection,
    id: i64,
    status: StatusCode,
) -> rusqlite::Result<Response> {
    Ok(match db::get(conn, id)? {
        Some(row) => (status, Json(db::to_out(&row))).into_response(),
        None => error::not_found(id),
    })
}

fn sub_to_out(r: &SubRow) -> SubscriptionOut {
    db::to_out(r)
}

// ──────────────────────── 验证逻辑 ────────────────────────

fn normalize_date(raw: &mut String) -> Result<NaiveDate, &'static str> {
    let date = parse_ending_date(raw).ok_or("ending_date 格式应为 YYYY-MM-DD")?;
    *raw = date.to_string();
    Ok(date)
}

fn validate_schedule(
    date: Option<NaiveDate>,
    cycle: BillingCycle,
    interval: i64,
    auto_renew: bool,
) -> Result<(), &'static str> {
    if interval < 1 {
        return Err("billing_interval 必须 >= 1");
    }
    // 不续期的订阅允许使用 9999-12-31 等截止日，只限制周期不超过四位年份的跨度。
    let start = if auto_renew {
        date
    } else {
        NaiveDate::from_ymd_opt(0, 1, 1)
    };
    if start
        .and_then(|d| crate::cron::try_next_due(d, cycle, interval))
        .is_none()
    {
        return Err("billing_interval 过大或续期日期超出范围");
    }
    Ok(())
}

pub(crate) fn normalize_currency(code: &mut String) -> Result<(), &'static str> {
    *code = code.trim().to_ascii_uppercase();
    if !valid_currency(code) {
        return Err("币种必须是三位字母代码");
    }
    Ok(())
}

fn validate_values(
    name: Option<&mut String>,
    category: Option<&mut String>,
    currency: Option<&mut String>,
    price: Option<f64>,
) -> Result<(), &'static str> {
    if name.is_some_and(|s| !normalize_text(s, 200)) {
        return Err("名称应为 1 到 200 个字符");
    }
    if category.is_some_and(|s| !normalize_text(s, 100)) {
        return Err("分类应为 1 到 100 个字符");
    }
    if let Some(code) = currency {
        normalize_currency(code)?;
    }
    if price.is_some_and(|p| micros(p).is_none()) {
        return Err("金额必须大于 0，不超过 10 亿，最多 6 位小数");
    }
    Ok(())
}

pub(crate) fn prepare_create(body: &mut SubscriptionCreate) -> Result<(), &'static str> {
    validate_values(
        Some(&mut body.name),
        Some(&mut body.category),
        Some(&mut body.currency),
        Some(body.price),
    )?;
    let date = normalize_date(&mut body.ending_date)?;
    if body.status == SubscriptionStatus::Canceled {
        body.auto_renew = false;
    }
    validate_schedule(
        Some(date),
        body.billing_cycle,
        body.billing_interval,
        body.auto_renew,
    )
}

pub(crate) fn page(limit: Option<i64>, offset: Option<i64>) -> Option<(i64, i64)> {
    if limit.is_some_and(|n| !(1..=500).contains(&n)) || offset.is_some_and(|n| n < 0) {
        return None;
    }
    Some((limit.unwrap_or(-1), offset.unwrap_or(0)))
}

pub(crate) fn invalid_json(rejection: JsonRejection) -> Response {
    tracing::debug!(error = %rejection, "请求 JSON 校验失败");
    error::validation_error("请求数据无效")
}

pub(crate) fn invalid_query(rejection: QueryRejection) -> Response {
    tracing::debug!(error = %rejection, "查询参数解析失败");
    error::validation_error("查询参数无效")
}

pub(crate) fn invalid_path(rejection: PathRejection) -> Response {
    tracing::debug!(error = %rejection, "路径参数解析失败");
    error::validation_error("路径参数无效")
}

// ──────────────────────── CRUD 接口 ────────────────────────

#[utoipa::path(
    post,
    path = "/subscriptions/",
    tag = "订阅管理",
    request_body = SubscriptionCreate,
    responses(
        (status = 201, description = "订阅创建成功", body = SubscriptionOut),
        (status = 422, description = "请求数据无效")
    )
)]
pub async fn create_subscription(
    State(state): State<AppState>,
    body: Result<Json<SubscriptionCreate>, JsonRejection>,
) -> Response {
    let Json(mut body) = match body {
        Ok(body) => body,
        Err(rejection) => return invalid_json(rejection),
    };
    if let Err(detail) = prepare_create(&mut body) {
        return error::validation_error(detail);
    }
    state
        .respond(move |db| {
            let id = db::insert(db, &body)?;
            row_response(db, id, StatusCode::CREATED)
        })
        .await
}

#[utoipa::path(
    put,
    path = "/subscriptions/{id}",
    tag = "订阅管理",
    params(("id" = i64, Path, description = "订阅记录 ID")),
    request_body = SubscriptionUpdate,
    responses(
        (status = 200, description = "更新成功", body = SubscriptionOut),
        (status = 404, description = "订阅不存在"),
        (status = 422, description = "请求数据无效")
    )
)]
pub async fn update_subscription(
    State(state): State<AppState>,
    id: Result<Path<i64>, PathRejection>,
    body: Result<Json<SubscriptionUpdate>, JsonRejection>,
) -> Response {
    let Path(id) = match id {
        Ok(id) => id,
        Err(rejection) => return invalid_path(rejection),
    };
    let Json(mut body) = match body {
        Ok(body) => body,
        Err(rejection) => return invalid_json(rejection),
    };
    if let Err(detail) = validate_values(
        body.name.as_mut(),
        body.category.as_mut(),
        body.currency.as_mut(),
        body.price,
    ) {
        return error::validation_error(detail);
    }
    if body.billing_interval.is_some_and(|i| i < 1) {
        return error::validation_error("billing_interval 必须 >= 1");
    }
    let date = match body.ending_date.as_mut().map(normalize_date).transpose() {
        Ok(date) => date,
        Err(detail) => return error::validation_error(detail),
    };
    state
        .respond(move |db| {
            let Some(current) = db::get(db, id)? else {
                return Ok(error::not_found(id));
            };
            if body.ending_date.is_some()
                || body.billing_cycle.is_some()
                || body.billing_interval.is_some()
                || body.auto_renew == Some(true)
            {
                if let Err(detail) = validate_schedule(
                    date.or_else(|| parse_ending_date(&current.ending_date)),
                    body.billing_cycle.unwrap_or(current.billing_cycle),
                    body.billing_interval.unwrap_or(current.billing_interval),
                    body.status.unwrap_or(current.status) == SubscriptionStatus::Active
                        && body.auto_renew.unwrap_or(current.auto_renew),
                ) {
                    return Ok(error::validation_error(detail));
                }
            }
            if !db::update(db, id, &body)? {
                return Ok(error::not_found(id));
            }
            row_response(db, id, StatusCode::OK)
        })
        .await
}

#[utoipa::path(
    put,
    path = "/subscriptions/{id}/cancel",
    tag = "订阅管理",
    params(("id" = i64, Path, description = "订阅记录 ID")),
    responses(
        (status = 200, description = "订阅取消成功", body = SubscriptionOut),
        (status = 400, description = "订阅已处于取消状态"),
        (status = 404, description = "订阅不存在")
    )
)]
pub async fn cancel_subscription(
    State(state): State<AppState>,
    id: Result<Path<i64>, PathRejection>,
) -> Response {
    let Path(id) = match id {
        Ok(id) => id,
        Err(rejection) => return invalid_path(rejection),
    };
    state
        .respond(move |db| {
            let Some(row) = db::get(db, id)? else {
                return Ok(error::not_found(id));
            };
            if row.status == SubscriptionStatus::Canceled {
                return Ok(error::bad_request("该订阅已处于取消状态"));
            }
            db::set_status(db, id, SubscriptionStatus::Canceled, true)?;
            row_response(db, id, StatusCode::OK)
        })
        .await
}

#[utoipa::path(
    put,
    path = "/subscriptions/{id}/restore",
    tag = "订阅管理",
    params(("id" = i64, Path, description = "订阅记录 ID")),
    responses(
        (status = 200, description = "订阅恢复成功", body = SubscriptionOut),
        (status = 400, description = "订阅已处于活跃状态"),
        (status = 404, description = "订阅不存在")
    )
)]
pub async fn restore_subscription(
    State(state): State<AppState>,
    id: Result<Path<i64>, PathRejection>,
) -> Response {
    let Path(id) = match id {
        Ok(id) => id,
        Err(rejection) => return invalid_path(rejection),
    };
    state
        .respond(move |db| {
            let Some(row) = db::get(db, id)? else {
                return Ok(error::not_found(id));
            };
            if row.status == SubscriptionStatus::Active {
                return Ok(error::bad_request("该订阅已处于活跃状态"));
            }
            db::set_status(db, id, SubscriptionStatus::Active, true)?;
            row_response(db, id, StatusCode::OK)
        })
        .await
}

#[utoipa::path(
    delete,
    path = "/subscriptions/{id}",
    tag = "订阅管理",
    params(("id" = i64, Path, description = "订阅记录 ID")),
    responses(
        (status = 204, description = "删除成功"),
        (status = 404, description = "订阅不存在")
    )
)]
pub async fn delete_subscription(
    State(state): State<AppState>,
    id: Result<Path<i64>, PathRejection>,
) -> Response {
    let Path(id) = match id {
        Ok(id) => id,
        Err(rejection) => return invalid_path(rejection),
    };
    state
        .respond(move |db| {
            Ok(if db::delete(db, id)? {
                StatusCode::NO_CONTENT.into_response()
            } else {
                error::not_found(id)
            })
        })
        .await
}

#[utoipa::path(
    get,
    path = "/subscriptions/",
    tag = "订阅管理",
    params(ListParams),
    responses((status = 200, description = "查询成功", body = [SubscriptionOut]))
)]
pub async fn list_subscriptions(
    State(state): State<AppState>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Response {
    let Query(params) = match params {
        Ok(params) => params,
        Err(rejection) => return invalid_query(rejection),
    };
    let status_filter = match params.status.as_deref() {
        Some("Active") => Some(SubscriptionStatus::Active),
        Some("Canceled") => Some(SubscriptionStatus::Canceled),
        Some(_) => return error::validation_error("status 参数只能是 Active 或 Canceled"),
        None => None,
    };
    let Some((limit, offset)) = page(params.limit, params.offset) else {
        return error::validation_error("limit 应为 1 到 500，offset 不得为负数");
    };
    state
        .respond(move |db| {
            let rows = db::list_page(db, params.name.as_deref(), status_filter, limit, offset)?;
            Ok(Json(rows.iter().map(sub_to_out).collect::<Vec<_>>()).into_response())
        })
        .await
}

// ──────────────────────── stats ────────────────────────

#[utoipa::path(
    get,
    path = "/subscriptions/stats",
    tag = "订阅管理",
    params(StatsParams),
    responses((status = 200, description = "统计成功", body = crate::stats::StatsResponse))
)]
pub async fn get_stats(
    params: Result<Query<StatsParams>, QueryRejection>,
    State(state): State<AppState>,
) -> Response {
    let Query(params) = match params {
        Ok(params) => params,
        Err(rejection) => return invalid_query(rejection),
    };
    let period = params.period.as_deref().unwrap_or("monthly");
    if !matches!(period, "monthly" | "yearly") {
        return error::validation_error("period 参数只能是 monthly 或 yearly");
    }
    let mut base = params
        .base_currency
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| state.base_currency.clone());
    if let Err(e) = normalize_currency(&mut base) {
        return error::validation_error(e);
    }
    let today = crate::cron::today().to_string();
    let rows = match state
        .run_db(move |db| db::active_unexpired(db, &today))
        .await
    {
        Ok(rows) => rows,
        Err(e) => return error::internal_error_with_log("统计前读取失败", e),
    };
    let costs = rows
        .iter()
        .map(|r| stats::Cost::projected(r, period))
        .collect::<Option<Vec<_>>>();
    let Some(costs) = costs else {
        return error::validation_error("历史订阅金额超出有效范围，请先修正");
    };
    let totals = stats::summarize(&state.http, costs, &base).await;
    Json(stats::StatsResponse {
        total_cost: totals.total_cost,
        base_currency: base,
        active_count: rows.len(),
        period: period.to_owned(),
        breakdown_by_category: totals.breakdown_by_category,
        breakdown_by_currency: totals.breakdown_by_currency,
        rates_used: totals.rates_used,
        rates_available: totals.rates_available,
    })
    .into_response()
}

// ──────────────────────── upcoming / expired ────────────────────────

#[utoipa::path(
    get,
    path = "/subscriptions/upcoming",
    tag = "订阅管理",
    params(UpcomingParams),
    responses((status = 200, description = "查询成功", body = [SubscriptionOut]))
)]
pub async fn get_upcoming_bills(
    State(state): State<AppState>,
    params: Result<Query<UpcomingParams>, QueryRejection>,
) -> Response {
    let Query(params) = match params {
        Ok(params) => params,
        Err(rejection) => return invalid_query(rejection),
    };
    let days = params.days.unwrap_or(7);
    if !(1..=365).contains(&days) {
        return error::validation_error("days 参数必须在 1 到 365 之间");
    }
    let today = crate::cron::today();
    let end = today + Duration::days(days as i64);

    state
        .respond(move |db| {
            let rows = db::upcoming(db, &today.to_string(), &end.to_string())?;
            Ok(Json(rows.iter().map(sub_to_out).collect::<Vec<_>>()).into_response())
        })
        .await
}

#[utoipa::path(
    get,
    path = "/subscriptions/expired",
    tag = "订阅管理",
    responses((status = 200, description = "查询成功", body = [SubscriptionOut]))
)]
pub async fn get_expired_subscriptions(State(state): State<AppState>) -> Response {
    let today = crate::cron::today();
    state
        .respond(move |db| {
            let rows = db::expired(db, &today.to_string())?;
            Ok(Json(rows.iter().map(sub_to_out).collect::<Vec<_>>()).into_response())
        })
        .await
}
