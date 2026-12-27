use chrono::{Datelike, Duration, Months, NaiveDate};
use rusqlite::{params, Connection};

use crate::models::{parse_ending_date, BillingCycle};

pub fn today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

fn shift_months(date: NaiveDate, months: i32) -> Option<NaiveDate> {
    let delta = Months::new(months.unsigned_abs());
    if months < 0 {
        date.checked_sub_months(delta)
    } else {
        date.checked_add_months(delta)
    }
}

// 保留原有 Rust 接口，超出日期范围时不推进。自检和写入校验使用可失败的计算。
pub fn add_months(d: NaiveDate, months: i32) -> NaiveDate {
    shift_months(d, months).unwrap_or(d)
}

pub fn add_years(d: NaiveDate, years: i32) -> NaiveDate {
    years
        .checked_mul(12)
        .and_then(|m| shift_months(d, m))
        .unwrap_or(d)
}

pub fn add_weeks(d: NaiveDate, weeks: i64) -> NaiveDate {
    Duration::try_weeks(weeks)
        .and_then(|delta| d.checked_add_signed(delta))
        .unwrap_or(d)
}

pub(crate) fn try_next_due(
    ending: NaiveDate,
    cycle: BillingCycle,
    interval: i64,
) -> Option<NaiveDate> {
    if interval < 1 {
        return None;
    }
    let next = match cycle {
        BillingCycle::Monthly => shift_months(ending, i32::try_from(interval).ok()?)?,
        BillingCycle::Yearly => {
            shift_months(ending, i32::try_from(interval.checked_mul(12)?).ok()?)?
        }
        BillingCycle::Daily => ending.checked_add_signed(Duration::try_days(interval)?)?,
        BillingCycle::Weekly => ending.checked_add_signed(Duration::try_weeks(interval)?)?,
    };
    (next > ending && next.year() <= 9999).then_some(next)
}

pub fn compute_next_due(ending: NaiveDate, cycle: BillingCycle, interval: i64) -> NaiveDate {
    try_next_due(ending, cycle, interval.max(1)).unwrap_or(ending)
}

fn catch_up(
    ending: NaiveDate,
    cycle: BillingCycle,
    interval: i64,
    today: NaiveDate,
) -> Option<NaiveDate> {
    // 周期为固定天数时可直接跳到未来。逐月/年推进以保留月底和闰日的截断规则。
    if interval < 1 {
        return None;
    }
    if matches!(cycle, BillingCycle::Weekly | BillingCycle::Daily) {
        let elapsed = if cycle == BillingCycle::Daily {
            (today - ending).num_days()
        } else {
            (today - ending).num_weeks()
        };
        let periods = elapsed.checked_div(interval)?.checked_add(1)?;
        return try_next_due(ending, cycle, periods.checked_mul(interval)?);
    }
    let mut date = ending;
    while date <= today {
        date = try_next_due(date, cycle, interval)?;
    }
    Some(date)
}

/// 处理到期订阅：
/// - 自动取消：Active && !auto_renew && ending_date < today → Canceled
/// - 自动续期：Active && auto_renew && ending_date <= today，从到期日累加周期直到 > today
///   返回 (自动取消数量, 自动续期数量)。
pub fn process_due_subscriptions(conn: &mut Connection) -> rusqlite::Result<(usize, usize)> {
    let today = today();
    let today_str = today.format("%Y-%m-%d").to_string();
    let tx = conn.transaction()?;

    let mut cancelled = 0;
    let mut renewed = 0;

    let changes = {
        let mut stmt = tx.prepare(
            "SELECT id, ending_date, billing_cycle, billing_interval, auto_renew FROM subscription
             WHERE status = 'ACTIVE' AND (ending_date < ?1 OR (ending_date = ?1 AND auto_renew = 1))",
        )?;
        let mut rows = stmt.query(params![today_str])?;
        let mut changes = Vec::new();
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let Some(ending) = row.get_ref(1)?.as_str().ok().and_then(parse_ending_date) else {
                tracing::warn!(id, "跳过到期日无效的订阅");
                continue;
            };
            match row.get_ref(4)?.as_i64() {
                Ok(0) if ending < today => changes.push((id, None)),
                Ok(1) if ending <= today => {
                    let cycle = row
                        .get_ref(2)?
                        .as_str()
                        .ok()
                        .and_then(BillingCycle::from_db);
                    let interval = row.get_ref(3)?.as_i64().ok();
                    let next = cycle.zip(interval).and_then(|(cycle, interval)| {
                        catch_up(ending, cycle, interval, today)
                            .map(|date| (ending, date, cycle, interval))
                    });
                    if let Some(schedule) = next {
                        changes.push((id, Some(schedule)));
                    } else {
                        tracing::warn!(id, "跳过计费周期无效或续期日期越界的订阅");
                    }
                }
                Ok(0 | 1) => {}
                _ => tracing::warn!(id, "跳过自动续期标记无效的订阅"),
            }
        }
        changes
    };

    let mut record = tx.prepare_cached(
        "INSERT INTO payment(subscription_id,name,category,currency,amount_micros,paid_on,confirmed)
         SELECT id,name,category,currency,COALESCE(price_micros,CAST(round(price * 1000000) AS INTEGER)),?2,0
         FROM subscription WHERE id=?1 AND (price_micros IS NOT NULL
          OR (price BETWEEN 0.000001 AND 1000000000 AND round(price,6) = price))
         ON CONFLICT(subscription_id,paid_on) DO NOTHING"
    )?;
    for (id, next) in changes {
        if let Some((mut due, date, cycle, interval)) = next {
            // 只生成最近一年的待确认账单，不按当前价格无限追溯历史。
            let earliest = today - Duration::days(364);
            if due < earliest {
                let Some(start) = catch_up(due, cycle, interval, earliest - Duration::days(1))
                else {
                    continue;
                };
                due = start;
            }
            while due < date {
                record.execute(params![id, due.to_string()])?;
                due = try_next_due(due, cycle, interval).ok_or(rusqlite::Error::InvalidQuery)?;
            }
            renewed += tx.execute(
                "UPDATE subscription SET ending_date = ?1 WHERE id = ?2",
                params![date.to_string(), id],
            )?;
        } else {
            cancelled += tx.execute(
                "UPDATE subscription SET status = 'CANCELED' WHERE id = ?1",
                params![id],
            )?;
        }
    }

    drop(record);
    tx.commit()?;
    Ok((cancelled, renewed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn insert_subscription(
        conn: &Connection,
        id: i64,
        ending_date: NaiveDate,
        auto_renew: bool,
        cycle: &str,
    ) {
        conn.execute(
            "INSERT INTO subscription
                (id, name, price, currency, billing_cycle, billing_interval, ending_date, category, status, auto_renew)
             VALUES (?1, ?2, 1, 'CNY', ?3, 1, ?4, '其他', 'ACTIVE', ?5)",
            params![id, format!("test-{id}"), cycle, ending_date.to_string(), auto_renew as i64],
        )
        .unwrap();
    }

    #[test]
    fn processes_expiry_and_renewal_in_one_pass() {
        let mut conn = db::open("sqlite://").unwrap();
        let today = today();
        insert_subscription(&conn, 1, today - Duration::days(1), false, "MONTHLY");
        insert_subscription(&conn, 2, today - Duration::days(14), true, "WEEKLY");

        let result = process_due_subscriptions(&mut conn).unwrap();
        assert_eq!(result, (1, 1));

        let status: String = conn
            .query_row("SELECT status FROM subscription WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status, "CANCELED");
        let renewed_date: String = conn
            .query_row(
                "SELECT ending_date FROM subscription WHERE id = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(NaiveDate::parse_from_str(&renewed_date, "%Y-%m-%d").unwrap() > today);
    }

    #[test]
    fn rolls_back_all_expiry_changes_when_renewal_fails() {
        let mut conn = db::open("sqlite://").unwrap();
        let today = today();
        insert_subscription(&conn, 1, today - Duration::days(1), false, "MONTHLY");
        insert_subscription(&conn, 2, today - Duration::days(14), true, "WEEKLY");
        conn.execute_batch(
            "CREATE TRIGGER fail_renew BEFORE UPDATE OF ending_date ON subscription
             BEGIN SELECT RAISE(ABORT, 'renewal blocked'); END;",
        )
        .unwrap();

        assert!(process_due_subscriptions(&mut conn).is_err());
        let status: String = conn
            .query_row("SELECT status FROM subscription WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status, "ACTIVE");
        let old_date: String = conn
            .query_row(
                "SELECT ending_date FROM subscription WHERE id = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_date, (today - Duration::days(14)).to_string());
    }
}
