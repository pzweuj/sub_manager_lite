# Sub Manager Lite

A subscription management API service for tracking subscriptions, calculating expenses, and billing alerts.

## Quick Start

```bash
umask 077
mkdir -p data
if [ ! -e .env ]; then
  printf 'API_TOKEN=%s\nSUB_UID=%s\nSUB_GID=%s\n' "$(openssl rand -hex 32)" "$(id -u)" "$(id -g)" > .env
fi
docker compose up -d --build
```

Run as a non-root user. [Swagger UI](http://127.0.0.1:8000/docs/) is bound to loopback by default. For a published version, use `docker compose up -d --no-build` and select the tag with `SUB_MANAGER_VERSION`.

### Upgrading

Stop the old service and back up the entire data directory, including SQLite sidecar files. Put the existing `API_TOKEN` in `.env`. The container runs as UID/GID 10001 by default. Set `SUB_UID` and `SUB_GID` to a non-root account with write access to both the directory and database. Startup migrates existing tables, normalizes dates and disables renewal for canceled records. Restore the old backup before downgrading.

Compose defaults to `TZ=UTC`, `SUB_LISTEN_IP=127.0.0.1` and `SELF_CHECK_INTERVAL_MINUTES=60` (1–525600). Set `TRUSTED_PROXIES` to comma-separated IPs or CIDRs only for proxies that manage `X-Forwarded-For` correctly. Forwarded addresses are ignored by default.

### Fixing a read-only database after upgrading

Older containers may have created SQLite files as root. The new user needs write access to both the database and its directory for WAL, SHM and journal files. Keep the container root filesystem read-only.

On the Docker host, run these commands in a private writable directory with no other writers using the database.

```bash
sh scripts/repair-data-permissions.sh sub-manager-lite
docker logs --since 1m --tail 30 sub-manager-lite
```

The script uses the existing local image and requires the default database path and a numeric non-root UID:GID. If access already works, it changes nothing. Otherwise it stops the running container, archives the database and sidecars as `sub-manager-backup.*` in the current directory, fixes ownership and permissions on those files and the directory itself, then verifies access before restarting. If it fails after stopping, check the error before restarting. If the container was already stopped, start it manually with `docker start sub-manager-lite`.

For a read-only data mount, make the mount writable and recreate the container. Check host permissions separately for custom paths, network storage and ACLs.

## v0.6.0 API

Send `X-API-Token` on all requests below. Lists support `limit` (1–500) and nonnegative `offset`. Omitting pagination returns the full list.

| Endpoint | Purpose |
|---|---|
| `GET /subscriptions/stats?period=yearly` | Annualized projection for unexpired active subscriptions. Use monthly for the monthly average |
| `GET /payments?confirmed=false` | Pending charges. Filters include subscription_id, from and to |
| `POST /subscriptions/{id}/payments` | Log a confirmed payment. Supply `{"paid_on":"2026-01-05","amount":15.99,"currency":"USD"}` or `{}` for today's date and current subscription terms |
| `PUT /payments/{id}` | Confirm or edit a charge with `{"confirmed":true,"amount":14.99}`. Currency and paid_on are editable too |
| `DELETE /payments/{id}` | Remove a charge |
| `GET /payments/stats?period=yearly` | Confirmed year-to-date spending. Defaults to month-to-date. Alternatively use an inclusive range like `?from=2026-01-01&to=2026-03-31` |
| `GET /subscriptions/export` | Download a private JSON snapshot of subscriptions and payments |
| `POST /subscriptions/import` | Submit the original JSON (32 MiB maximum, application/json). Preserves IDs and appends atomically. Conflicts return 409 |

Renewal creates pending charges only, catching up at the current price for up to 365 days. Only one record per subscription per day is allowed. Use PUT to confirm an existing charge. Recording a payment leaves the due date unchanged. Subscription edits preserve payment snapshots. Deletion clears the link and retains history. The service never initiates financial transactions.

Both statistics endpoints support `base_currency` and use current reference rates cached for six hours. Failed refreshes can reuse rates up to 24 hours old. When `rates_available=false`, totals only cover convertible amounts. Check `breakdown_by_currency` for all original amounts. Converted totals may differ from historical bank settlements.

Use Daily, Weekly, Monthly or Yearly. For 30-day billing use `{"billing_cycle":"Daily","billing_interval":30}`. Names allow 1–200 characters and categories 1–100. Currency codes require three letters. Positive amounts up to one billion support six decimals. Correct invalid legacy values before importing.

**[中文文档](./README.md)**

## Local Rust Development

Rust 1.88 or newer is required.

```bash
cargo test --locked
export API_TOKEN="$(openssl rand -hex 32)"
cargo run --release --locked
```

The default local database is `sqlite:///./sub_manager.db`; the Docker image continues to use `sqlite:////data/sub_manager.db`.

## Security Notes

- `API_TOKEN` must be a strong random value (at least 16 characters). The service validates it on startup and refuses to start with a short or known placeholder token.
- For public deployments, always serve through an HTTPS reverse proxy (Nginx/Caddy, etc.) to avoid the token being sent in plaintext.
- The service has per-IP rate limiting; too many auth failures return 429 to prevent brute-forcing. This limiter is in-process memory and only applies to single-instance deployments.
- `/`, `/docs`, `/openapi.json`, and `/redoc` are unauthenticated by default; for public deployments, restrict access to the documentation endpoints at the reverse-proxy layer.

## Agent Guide

See [SKILL_EN.md](./SKILL_EN.md)

## First-time Setup

On first use, Agent will ask for service URL and Token, then save to `~/.sub_manager_lite_setting.json`. Subsequent calls don't need repeated input.

## Example Prompts

### 1. Initial Setup

```
Configure Sub Manager Lite:
URL: http://localhost:8000
Token: your-token-here
```

### 2. Add Subscription

```
Add a subscription: Netflix, $15.99/month, next payment 2024-12-15, category: Entertainment, enable auto-renew.
```

### 3. Check Expenses

```
Show my total subscription cost this year.
```

### 4. Set Reminder

```
Every day at 9 AM, check subscriptions due in the next 7 days and remind me if any.
```

### 5. Migrate from Wallos

```
Migrate my Wallos subscription data.
Wallos URL: http://your-wallos.com
Wallos Token: wallos-token
```

### 6. Update Subscription

```
Netflix price increased, update to $18.99, new due date 2025-01-15.
```

### 7. Cancel Subscription

```
Cancel my Netflix subscription.
```

### 8. Update Config

```
Sub Manager URL changed to http://192.168.1.100:8000, update my config.
```
