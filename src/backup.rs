use axum::{
    extract::{rejection::JsonRejection, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use utoipa::ToSchema;

use crate::{
    db, error, handlers,
    models::{normalize_text, SubscriptionCreate, SubscriptionOut},
    payments::{self, Payment},
    state::AppState,
};

const FORMAT_VERSION: u32 = 1;
pub const MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Backup {
    format_version: u32,
    subscriptions: Vec<SubscriptionOut>,
    payments: Vec<Payment>,
}

#[derive(Serialize, ToSchema)]
pub struct Imported {
    subscriptions: usize,
    payments: usize,
}

#[utoipa::path(get,path="/subscriptions/export",tag="数据备份",responses((status=200,body=Backup,description="导出订阅和扣费历史 JSON")))]
pub async fn export(State(state): State<AppState>) -> Response {
    state
        .respond(|conn| {
            let tx = conn.transaction()?;
            let subscriptions = db::list(&tx, None, None)?.iter().map(db::to_out).collect();
            let payments = payments::list(&tx, &Default::default())?;
            tx.commit()?;
            let backup = Backup {
                format_version: FORMAT_VERSION,
                subscriptions,
                payments,
            };
            Ok((
                [
                    (
                        header::CONTENT_DISPOSITION,
                        "attachment; filename=\"sub-manager.json\"",
                    ),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                Json(backup),
            )
                .into_response())
        })
        .await
}

#[utoipa::path(post,path="/subscriptions/import",tag="数据备份",request_body=Backup,responses(
    (status=201,body=Imported,description="按原 ID 原子导入"),
    (status=409,description="与现有记录冲突，整批回滚"),
    (status=422,description="备份格式或内容无效")
))]
pub async fn import(
    State(state): State<AppState>,
    body: Result<Json<Backup>, JsonRejection>,
) -> Response {
    let Json(backup) = match body {
        Ok(v) => v,
        Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return error::err(e.status(), "备份超过 32 MiB")
        }
        Err(e) => return handlers::invalid_json(e),
    };
    if backup.format_version != FORMAT_VERSION {
        return error::validation_error("不支持的备份版本");
    }
    let counts = Imported {
        subscriptions: backup.subscriptions.len(),
        payments: backup.payments.len(),
    };
    let mut ids = HashSet::new();
    let mut subscriptions = Vec::new();
    for item in backup.subscriptions {
        if item.id <= 0 || item.id == i64::MAX || !ids.insert(item.id) {
            return error::validation_error("订阅 ID 无效或重复");
        }
        let mut sub = SubscriptionCreate {
            name: item.name,
            price: item.price,
            currency: item.currency,
            billing_cycle: item.billing_cycle,
            billing_interval: item.billing_interval,
            ending_date: item.ending_date,
            category: item.category,
            status: item.status,
            auto_renew: item.auto_renew,
        };
        if let Err(e) = handlers::prepare_create(&mut sub) {
            return error::validation_error(&format!("订阅 {}：{e}", item.id));
        }
        subscriptions.push((item.id, sub));
    }
    let mut payments = Vec::new();
    for mut p in backup.payments {
        if p.id <= 0
            || p.id == i64::MAX
            || p.subscription_id.is_some_and(|id| !ids.contains(&id))
            || !normalize_text(&mut p.name, 200)
            || !normalize_text(&mut p.category, 100)
        {
            return error::validation_error("扣费 ID、关联订阅、名称或分类无效");
        }
        let amount = match payments::validate(&mut p) {
            Ok(n) => n,
            Err(e) => return error::validation_error(&format!("扣费 {}：{e}", p.id)),
        };
        payments.push((p, amount));
    }
    state
        .respond(move |conn| {
            let tx = conn.transaction()?;
            match restore(&tx, subscriptions, payments) {
                Err(e)
                    if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) =>
                {
                    Ok(payments::conflict())
                }
                Err(e) => Err(e),
                Ok(()) => {
                    tx.commit()?;
                    Ok((StatusCode::CREATED, Json(counts)).into_response())
                }
            }
        })
        .await
}

fn restore(
    tx: &rusqlite::Transaction<'_>,
    subscriptions: Vec<(i64, SubscriptionCreate)>,
    payments: Vec<(Payment, i64)>,
) -> rusqlite::Result<()> {
    for (id, sub) in subscriptions {
        db::insert_with_id(tx, &sub, Some(id))?;
    }
    let mut stmt = tx.prepare(
        "INSERT INTO payment(id,subscription_id,name,category,currency,amount_micros,paid_on,confirmed)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)"
    )?;
    for (p, amount) in payments {
        stmt.execute(params![
            p.id,
            p.subscription_id,
            p.name,
            p.category,
            p.currency,
            amount,
            p.paid_on,
            p.confirmed
        ])?;
    }
    Ok(())
}
