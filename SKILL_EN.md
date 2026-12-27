---
name: sub_manager_lite
description: Subscription management service - track subscriptions, calculate expenses, billing alerts, auto-renewal, auto-cancel on expiry
trigger: User asks subscription-related operations like "add subscription", "update subscription", "check expenses", "upcoming bills", "expired subscriptions", "cancel subscription", "restore subscription", "delete subscription", "migrate from Wallos"
---

# Sub Manager Lite

Subscription management API service for tracking subscriptions, calculating expenses, billing alerts, and auto-renewal.

**[中文版](./SKILL.md)**

## Configuration Management

### Config File Path

Configuration saved at: `~/.sub_manager_lite_setting.json`

### First-time Call Flow

1. Check if `~/.sub_manager_lite_setting.json` exists
2. If not exists or empty, ask user for:
   - Service URL (e.g., `http://localhost:8000`)
   - API Token (user's `API_TOKEN` value)
3. Write configuration to `~/.sub_manager_lite_setting.json`:
   ```json
   {
     "url": "http://localhost:8000",
     "token": "your-token-here"
   }
   ```
4. Notify user: "Configuration saved, no need to repeat for future calls"

### Subsequent Call Flow

1. Read `~/.sub_manager_lite_setting.json`
2. Use `url` and `token` from file for requests
3. If file not exists or invalid, follow first-time flow

### Update Configuration

User can request config update anytime:
```
Update Sub Manager service URL to http://192.168.1.100:8000
```
Agent updates config file and notifies user.

## Authentication

All requests require header:
```
X-API-Token: <Token>
```

## Endpoints

| Method | Path | Description |
|--------|------|-------------|
| POST | `/subscriptions/` | Add subscription |
| PUT | `/subscriptions/{id}` | Update subscription (price, due date, etc.) |
| PUT | `/subscriptions/{id}/cancel` | Cancel subscription |
| PUT | `/subscriptions/{id}/restore` | Restore canceled subscription |
| DELETE | `/subscriptions/{id}` | Delete subscription record |
| GET | `/subscriptions/` | List subscriptions (filter by name, status) |
| GET | `/subscriptions/stats` | Projected monthly or yearly cost (excludes expired subscriptions) |
| GET | `/subscriptions/upcoming` | Billing alerts (with days param) |
| GET | `/subscriptions/expired` | Expired active subscriptions |

## Endpoint Parameters

### Payment history and backups

- For actual spending use `GET /payments/stats?period=monthly` or `period=yearly`, or supply an inclusive `from` and `to` pair instead of period. State that only confirmed entries count and FX uses current reference rates. When history is empty, report no confirmed entries. Use `/subscriptions/stats` for projections.
- Check `GET /payments?subscription_id=1&confirmed=false` before recording a payment. Auto-renewals create pending entries only, up to 365 days back. Confirm only with evidence of payment using `PUT /payments/{id}` and `{"confirmed":true}`. Correct amount, currency or paid_on if needed.
- For missing entries use `POST /subscriptions/{id}/payments` with amount, currency and paid_on. Only one charge per subscription and date is allowed. This leaves the due date unchanged. Delete an erroneous entry with `DELETE /payments/{id}`. Deleting a subscription leaves its history intact.
- Lists accept limit (1–500) and offset. Export private JSON via `GET /subscriptions/export`. Restore with `POST /subscriptions/import` using the same JSON (32 MiB maximum). Conflicting IDs roll back the batch.

### GET /subscriptions/stats
- `period`: `monthly` or `yearly`, default monthly
- `base_currency`: Base currency, default CNY, options: USD, EUR, etc.
- **Note**: Only counts active subscriptions that haven't expired
- **Multi-currency**: Auto-fetches exchange rates; falls back to currency grouping if rates unavailable

### GET /subscriptions/upcoming
- `days`: Alert days, default 7, range 1-365

### GET /subscriptions/expired
- No parameters
- Returns subscriptions with Active status but due date earlier than today
- At the next self-check, subscriptions with auto-renewal renew and the others are canceled
- Sorted by due date descending (most recently expired first)

## Request Examples

Add subscription:
```json
POST /subscriptions/
{
  "name": "ChatGPT Plus",
  "price": 20.0,
  "currency": "USD",
  "billing_cycle": "Monthly",
  "billing_interval": 1,
  "ending_date": "2024-12-31",
  "category": "Productivity",
  "auto_renew": true
}
```

Add subscription (every 3 months):
```json
POST /subscriptions/
{
  "name": "Domain Renewal",
  "price": 150.0,
  "billing_cycle": "Monthly",
  "billing_interval": 3,
  "ending_date": "2025-03-15"
}
```

Update subscription:
```json
PUT /subscriptions/1
{
  "price": 25.0,
  "ending_date": "2025-01-31"
}
```

Update billing cycle (from monthly to every 3 months):
```json
PUT /subscriptions/1
{
  "billing_cycle": "Monthly",
  "billing_interval": 3
}
```

Stats response:
```json
{
  "total_cost": 1650.0,
  "base_currency": "CNY",
  "period": "yearly",
  "active_count": 5,
  "breakdown_by_category": {"Productivity": 1440.0, "Entertainment": 210.0},
  "breakdown_by_currency": {"USD": 240.0, "CNY": 100.0},
  "rates_used": {"USD": 7.25, "CNY": 1.0},
  "rates_available": true
}
```

**Note**: When `rates_available=false`, exchange rates couldn't be fetched. `total_cost` only counts convertible subscriptions; refer to `breakdown_by_currency` for full picture.
```

## Billing Cycle

| billing_cycle | billing_interval | Monthly Calculation | Yearly Calculation |
|----------------|------------------|---------------------|---------------------|
| Daily | 1 | Price × 365 ÷ 12 | Price × 365 |
| Monthly | 1 | Price | Price × 12 |
| Monthly | 3 | Price ÷ 3 | Price × 12 ÷ 3 |
| Yearly | 1 | Price ÷ 12 | Price |
| Yearly | 4 | Price ÷ 12 ÷ 4 | Price ÷ 4 |
| Weekly | 1 | Price × 4.33 | Price × 52 |

**Note**: `billing_interval` indicates the cycle count. E.g., `billing_cycle=Monthly, billing_interval=3` means billing every 3 months. Cost is amortized to monthly/yearly.

## Data Model

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| name | string | ✓ | Subscription name |
| price | float | ✓ | Price (positive number) |
| currency | string | default CNY | Currency code |
| billing_cycle | enum | default Monthly | Daily/Weekly/Monthly/Yearly |
| billing_interval | int | default 1 | Billing interval count, e.g., 3 means every 3 months |
| ending_date | date | ✓ | Due date YYYY-MM-DD |
| category | string | default Other | Category label |
| status | enum | default Active | Active/Canceled |
| auto_renew | bool | default false | Auto-renewal enabled. Active subscriptions with false are auto-canceled on expiry |

## Automatic Expiry Handling

On startup and periodically (default every 60 minutes, configurable via `SELF_CHECK_INTERVAL_MINUTES`), the system checks due subscriptions:

### Auto-Renewal

When `auto_renew=true`, the subscription renews on expiry, accumulating billing cycles from the due date until the new due date falls in the future:

- Daily + interval N → +N days each step
- Monthly + interval N → +N months each step
- Yearly + interval N → +N years each step
- Weekly + interval N → +N weeks each step

Even if the service was down for days, all missed cycles are caught up at once.

### Auto-Cancel on Expiry

When `auto_renew=false`, an active subscription is automatically set to `Canceled` once expired (due date earlier than today).



## Migrate from Wallos

When user requests migration from Wallos:

### Prerequisites

Get from user:
- Wallos service URL (e.g., `http://your-wallos-instance.com`)
- Wallos API Token (from Wallos settings)

### Migration Steps

1. Call Wallos API to get subscription list:
   ```
   GET {wallos_url}/api/subscriptions/get_subscriptions.php
   Header: Authorization: Bearer {wallos_token}
   ```

2. Iterate through `subscriptions` array, map each entry:

### Field Mapping

| Wallos Field | Sub Manager Field | Mapping |
|--------------|-------------------|---------|
| `name` | `name` | Direct |
| `price` | `price` | Direct |
| `currency_id` | `currency` | Query Wallos currency table or use default |
| `next_payment` | `ending_date` | Direct (YYYY-MM-DD) |
| `category_name` | `category` | Direct, use "Other" if empty |
| `inactive` | `status` | `inactive=1` → Canceled, else Active |
| `auto_renew` | `auto_renew` | Direct (1/0 → true/false) |
| `cycle` | `billing_cycle` | Cycle type inference |
| `frequency` | `billing_interval` | Interval count, direct mapping |

### Billing Cycle Inference

Wallos uses `cycle` + `frequency` combination:

| cycle | frequency | billing_cycle | billing_interval |
|-------|-----------|---------------|------------------|
| "Monthly" | 1 | Monthly | 1 |
| "Monthly" | 3 | Monthly | 3 |
| "Yearly" | 1 | Yearly | 1 |
| "Yearly" | 4 | Yearly | 4 |
| "Weekly" | 1 | Weekly | 1 |
| "Daily" | 30 | Daily | 30 |
| Number of days N | 1 | Daily | N |

Keep the original interval for Daily, Weekly, Monthly and Yearly. For a fixed number of days use Daily and the exact day count.

### Migration Request Example

For each Wallos subscription, construct POST request:
```json
POST /subscriptions/
{
  "name": "Netflix",
  "price": 15.99,
  "currency": "USD",
  "billing_cycle": "Monthly",
  "billing_interval": 1,
  "ending_date": "2024-12-15",
  "category": "Entertainment",
  "status": "Active",
  "auto_renew": true
}
```

Example: Subscription billed every 3 months:
```json
{
  "name": "Domain Renewal",
  "price": 50.0,
  "billing_cycle": "Monthly",
  "billing_interval": 3,
  "ending_date": "2025-03-15"
}
```

### Migration Complete

Report to user after migration:
- Total subscriptions migrated
- Success/failure count
- Skipped canceled subscriptions (if any)

## Scheduled Reminder Task

User can request Agent to set up scheduled reminders:

**User request**:
```
Every day at 9 AM check subscriptions due in next 7 days and remind me if any.
```

**Agent actions**:
1. Set up scheduled task (using system cron or Agent's scheduling)
2. Daily at 9:00:
   - Call `GET /subscriptions/upcoming?days=7`
   - If list not empty, send reminder to user
3. Notify user task is set, reminder method (desktop notification, email, etc.)

**Reminder message example**:
```
⏰ Subscription Alert: 3 subscriptions due in next 7 days:
1. Netflix - $15.99 - 2024-12-15
2. ChatGPT Plus - $20.00 - 2024-12-18
3. GitHub Copilot - $10.00 - 2024-12-20
Total: $45.99
```

## Common Scenarios

| User Intent | Agent Action |
|-------------|--------------|
| "Add new subscription" | POST /subscriptions/ |
| "Subscription price increased" | PUT /subscriptions/{id} update price |
| "Renewed, update due date" | PUT /subscriptions/{id} update ending_date |
| "Change to every 3 months, price $200" | PUT /subscriptions/{id} update both billing_interval=3, price=200 |
| "Change to yearly billing" | PUT /subscriptions/{id} update billing_cycle=Yearly, billing_interval=1 |
| "How much this month" | GET /payments/stats |
| "How much this year" | GET /payments/stats?period=yearly |
| "What's due next month" | GET /subscriptions/upcoming?days=30 |
| "What subscriptions expired" | GET /subscriptions/expired |
| "Cancel subscription" | PUT /subscriptions/{id}/cancel |
| "Restore subscription" | PUT /subscriptions/{id}/restore |
| "Delete subscription" | DELETE /subscriptions/{id} |
| "Migrate from Wallos" | Follow migration flow |
| "Set expiry reminder" | Set scheduled task calling upcoming endpoint |

## Handling Expired Subscriptions

`GET /subscriptions/expired` returns subscriptions that are expired but still Active. At the next self-check, subscriptions with auto-renewal renew and the others are canceled. If the user wants to keep one, act before the next self-check:

| User Intent | Agent Action |
|-------------|--------------|
| "Still need this subscription" | PUT /subscriptions/{id} update ending_date (set to a future date) or set auto_renew=true |
| "No longer need" | No action needed (auto-canceled), or PUT /subscriptions/{id}/cancel early |
| "Batch process expired" | Iterate expired list, ask user for each |

Note: when restoring an expired subscription, also update ending_date, otherwise it will be auto-canceled again at the next self-check.

## Error Codes

| Status Code | Action |
|-------------|--------|
| 401 | Token invalid, prompt user to update config |
| 404 | Subscription not found |
| 400 | Invalid request data or state conflict |
| 429 | Too many requests (rate limit), retry later |
