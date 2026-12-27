use crate::{
    cron, db, error, handlers,
    models::{micros, parse_ending_date, units},
    state::AppState,
    stats,
};
use axum::{
    extract::{
        rejection::{JsonRejection, PathRejection, QueryRejection},
        Path, Query, State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Datelike, NaiveDate};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

#[derive(Serialize, Deserialize, ToSchema)]
pub struct Payment {
    pub id: i64,
    pub subscription_id: Option<i64>,
    pub name: String,
    pub category: String,
    pub currency: String,
    pub amount: f64,
    pub paid_on: String,
    pub confirmed: bool,
}

#[derive(Deserialize, ToSchema)]
pub struct PaymentInput {
    /// 默认为今天。记录扣费不修改订阅的下次到期日。
    paid_on: Option<String>,
    /// 省略时使用订阅价格。
    amount: Option<f64>,
    currency: Option<String>,
}

#[derive(Deserialize, ToSchema)]
pub struct PaymentUpdate {
    amount: Option<f64>,
    currency: Option<String>,
    paid_on: Option<String>,
    confirmed: Option<bool>,
}

#[derive(Default, Deserialize, IntoParams)]
#[into_params(parameter_in=Query)]
pub struct PaymentQuery {
    subscription_id: Option<i64>,
    confirmed: Option<bool>,
    from: Option<String>,
    to: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in=Query)]
pub struct SpendingQuery {
    /// 不指定起止日期时取本月 monthly 或今年 yearly。
    period: Option<String>,
    from: Option<String>,
    to: Option<String>,
    base_currency: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct Spending {
    from: String,
    to: String,
    payment_count: usize,
    base_currency: String,
    #[serde(flatten)]
    totals: stats::Totals,
}

const COLUMNS: &str = "id,subscription_id,name,category,currency,amount_micros,paid_on,confirmed";

fn read(row: &rusqlite::Row) -> rusqlite::Result<Payment> {
    Ok(Payment {
        id: row.get(0)?,
        subscription_id: row.get(1)?,
        name: row.get(2)?,
        category: row.get(3)?,
        currency: row.get(4)?,
        amount: units(row.get(5)?),
        paid_on: row.get(6)?,
        confirmed: row.get(7)?,
    })
}

pub(crate) fn list(conn: &Connection, q: &PaymentQuery) -> rusqlite::Result<Vec<Payment>> {
    let mut sql = format!("SELECT {COLUMNS} FROM payment WHERE paid_on BETWEEN ?1 AND ?2");
    if q.subscription_id.is_some() {
        sql.push_str(" AND subscription_id=?3")
    }
    if q.confirmed.is_some() {
        sql.push_str(" AND confirmed=?4")
    }
    sql.push_str(" ORDER BY paid_on DESC,id DESC LIMIT ?5 OFFSET ?6");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params![
            q.from.as_deref().unwrap_or("0000-01-01"),
            q.to.as_deref().unwrap_or("9999-12-31"),
            q.subscription_id,
            q.confirmed,
            q.limit.unwrap_or(-1),
            q.offset.unwrap_or(0)
        ],
        read,
    )?;
    rows.collect()
}

fn date(raw: &str) -> Result<String, &'static str> {
    parse_ending_date(raw)
        .map(|d| d.to_string())
        .ok_or("日期应为 YYYY-MM-DD")
}

pub(crate) fn validate(p: &mut Payment) -> Result<i64, &'static str> {
    p.paid_on = date(&p.paid_on)?;
    if p.paid_on > cron::today().to_string() {
        return Err("扣费日期不能晚于今天");
    }
    handlers::normalize_currency(&mut p.currency)?;
    micros(p.amount).ok_or("扣费金额必须大于 0，不超过 10 亿，最多 6 位小数")
}

fn missing() -> Response {
    error::err(StatusCode::NOT_FOUND, "扣费记录不存在")
}
pub(crate) fn conflict() -> Response {
    error::err(StatusCode::CONFLICT, "记录 ID 重复或该订阅当天已有扣费记录")
}

fn saved(conn: &Connection, mut p: Payment, create: bool) -> rusqlite::Result<Response> {
    let amount = match validate(&mut p) {
        Ok(n) => n,
        Err(e) => return Ok(error::validation_error(e)),
    };
    let result = if create {
        conn.execute("INSERT INTO payment(subscription_id,name,category,currency,amount_micros,paid_on,confirmed) VALUES (?1,?2,?3,?4,?5,?6,1)",
            params![p.subscription_id,p.name,p.category,p.currency,amount,p.paid_on])
    } else {
        conn.execute(
            "UPDATE payment SET currency=?1,amount_micros=?2,paid_on=?3,confirmed=?4 WHERE id=?5",
            params![p.currency, amount, p.paid_on, p.confirmed, p.id],
        )
    };
    match result {
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) => {
            return Ok(conflict())
        }
        Err(e) => return Err(e),
        Ok(0) => return Ok(missing()),
        _ => {}
    }
    let status = if create {
        p.id = conn.last_insert_rowid();
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(p)).into_response())
}

#[utoipa::path(post,path="/subscriptions/{id}/payments",tag="扣费记录",params(("id"=i64,Path)),request_body=PaymentInput,
responses((status=201,body=Payment,description="记录已确认扣费"),(status=409,description="当日已有记录")))]
pub async fn create(
    State(state): State<AppState>,
    id: Result<Path<i64>, PathRejection>,
    body: Result<Json<PaymentInput>, JsonRejection>,
) -> Response {
    let Path(id) = match id {
        Ok(v) => v,
        Err(e) => return handlers::invalid_path(e),
    };
    let Json(input) = match body {
        Ok(v) => v,
        Err(e) => return handlers::invalid_json(e),
    };
    state
        .respond(move |conn| {
            let Some(sub) = db::get(conn, id)? else {
                return Ok(error::not_found(id));
            };
            saved(
                conn,
                Payment {
                    id: 0,
                    subscription_id: Some(id),
                    name: sub.name,
                    category: sub.category,
                    currency: input.currency.unwrap_or(sub.currency),
                    amount: input.amount.unwrap_or(sub.price),
                    paid_on: input.paid_on.unwrap_or_else(|| cron::today().to_string()),
                    confirmed: true,
                },
                true,
            )
        })
        .await
}

#[utoipa::path(put,path="/payments/{id}",tag="扣费记录",params(("id"=i64,Path)),request_body=PaymentUpdate,
responses((status=200,body=Payment,description="修正或确认扣费")))]
pub async fn update(
    State(state): State<AppState>,
    id: Result<Path<i64>, PathRejection>,
    body: Result<Json<PaymentUpdate>, JsonRejection>,
) -> Response {
    let Path(id) = match id {
        Ok(v) => v,
        Err(e) => return handlers::invalid_path(e),
    };
    let Json(input) = match body {
        Ok(v) => v,
        Err(e) => return handlers::invalid_json(e),
    };
    state
        .respond(move |conn| {
            let Some(mut p) = conn
                .query_row(
                    &format!("SELECT {COLUMNS} FROM payment WHERE id=?1"),
                    [id],
                    read,
                )
                .optional()?
            else {
                return Ok(missing());
            };
            p.amount = input.amount.unwrap_or(p.amount);
            p.currency = input.currency.unwrap_or(p.currency);
            p.paid_on = input.paid_on.unwrap_or(p.paid_on);
            p.confirmed = input.confirmed.unwrap_or(p.confirmed);
            saved(conn, p, false)
        })
        .await
}

#[utoipa::path(delete,path="/payments/{id}",tag="扣费记录",params(("id"=i64,Path)),
responses((status=204,description="删除扣费记录")))]
pub async fn delete(
    State(state): State<AppState>,
    id: Result<Path<i64>, PathRejection>,
) -> Response {
    let Path(id) = match id {
        Ok(v) => v,
        Err(e) => return handlers::invalid_path(e),
    };
    state
        .respond(move |conn| {
            Ok(
                if conn.execute("DELETE FROM payment WHERE id=?1", [id])? == 0 {
                    missing()
                } else {
                    StatusCode::NO_CONTENT.into_response()
                },
            )
        })
        .await
}

#[utoipa::path(get,path="/payments",tag="扣费记录",params(PaymentQuery),responses((status=200,body=[Payment],description="按扣费日期倒序查询")))]
pub async fn history(
    State(state): State<AppState>,
    query: Result<Query<PaymentQuery>, QueryRejection>,
) -> Response {
    let Query(mut q) = match query {
        Ok(v) => v,
        Err(e) => return handlers::invalid_query(e),
    };
    if handlers::page(q.limit, q.offset).is_none() {
        return error::validation_error("limit 应为 1 到 500，offset 不得为负数");
    }
    for raw in [&mut q.from, &mut q.to].into_iter().flatten() {
        *raw = match date(raw) {
            Ok(v) => v,
            Err(e) => return error::validation_error(e),
        };
    }
    if matches!((&q.from,&q.to),(Some(a),Some(b)) if a>b) {
        return error::validation_error("from 必须早于或等于 to");
    }
    state
        .respond(move |conn| Ok(Json(list(conn, &q)?).into_response()))
        .await
}

fn range(q: &SpendingQuery) -> Option<(NaiveDate, NaiveDate)> {
    let today = cron::today();
    match (&q.from, &q.to, q.period.as_deref()) {
        (Some(a), Some(b), None) => {
            let pair = (parse_ending_date(a)?, parse_ending_date(b)?);
            (pair.0 <= pair.1).then_some(pair)
        }
        (None, None, None | Some("monthly")) => Some((today.with_day(1)?, today)),
        (None, None, Some("yearly")) => Some((today.with_ordinal(1)?, today)),
        _ => None,
    }
}

#[utoipa::path(get,path="/payments/stats",tag="扣费记录",params(SpendingQuery),responses((status=200,body=Spending,description="已确认的实际支出，按当前参考汇率折算")))]
pub async fn spending(
    State(state): State<AppState>,
    query: Result<Query<SpendingQuery>, QueryRejection>,
) -> Response {
    let Query(q) = match query {
        Ok(v) => v,
        Err(e) => return handlers::invalid_query(e),
    };
    let Some((start, end)) = range(&q) else {
        return error::validation_error("请指定 monthly、yearly 或一对有效的 from、to 日期");
    };
    let mut base = q
        .base_currency
        .unwrap_or_else(|| state.base_currency.clone());
    if let Err(e) = handlers::normalize_currency(&mut base) {
        return error::validation_error(e);
    }
    let result = state
        .run_db(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT amount_micros,currency,category FROM payment
             WHERE confirmed=1 AND paid_on BETWEEN ?1 AND ?2",
            )?;
            let rows = stmt.query_map(params![start.to_string(), end.to_string()], |r| {
                Ok(stats::Cost::paid(r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .await;
    let costs = match result {
        Ok(v) => v,
        Err(e) => return error::internal_error_with_log("查询支出失败", e),
    };
    let payment_count = costs.len();
    let totals = stats::summarize(&state.http, costs, &base).await;
    Json(Spending {
        from: start.to_string(),
        to: end.to_string(),
        payment_count,
        base_currency: base,
        totals,
    })
    .into_response()
}
