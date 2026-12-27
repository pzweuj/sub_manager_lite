# Sub Manager Lite

订阅管理服务 API，用于记录订阅、计算开销、账单预警。

**[English](./README_EN.md)**

## 快速启动

```bash
umask 077
mkdir -p data
if [ ! -e .env ]; then
  printf 'API_TOKEN=%s\nSUB_UID=%s\nSUB_GID=%s\n' "$(openssl rand -hex 32)" "$(id -u)" "$(id -g)" > .env
fi
docker compose up -d --build
```

用普通用户运行上述命令。服务默认仅在 [本机 8000 端口](http://127.0.0.1:8000/docs/) 开放。已有 `.env` 时请保留原 Token 并确保文件包含 `API_TOKEN`。Compose 默认使用 UID/GID 10001，示例用当前用户的 UID/GID 访问绑定目录。已发布镜像可用 `docker compose up -d --no-build`，版本由 `SUB_MANAGER_VERSION` 指定。

### 从旧版升级

先停服并备份整个 `./data` 目录（含 SQLite 辅助文件）。将旧 Compose 中的 Token 移到 `.env`。确保 `SUB_UID`、`SUB_GID` 对目录和已有数据库均有读写权限。首次启动自动迁移旧表，规范化日期并清除已取消订阅的自动续期标记。需要降级时请恢复升级前备份。

可设置 `TZ=Asia/Shanghai`，Compose 默认 UTC。自检间隔 `SELF_CHECK_INTERVAL_MINUTES` 默认为 60，范围为 1–525600。反向代理部署时将 `TRUSTED_PROXIES` 设为直连代理的 IP 或 CIDR，多个地址用逗号分隔。仅当代理会正确维护 `X-Forwarded-For` 时启用，默认忽略该头。监听地址由 `SUB_LISTEN_IP` 控制。

### 升级后提示 attempt to write a readonly database

旧容器可能以 root 创建了数据库。新容器需要能读写 `/data/sub_manager.db` 及其所在目录，才能创建 SQLite 的 WAL、SHM 和日志文件。Compose 的只读根文件系统可以保留。

在 Docker 主机上，从可写且私密的目录运行以下命令。确保没有其他进程写入这个数据库。

```bash
sh scripts/repair-data-permissions.sh sub-manager-lite
docker logs --since 1m --tail 30 sub-manager-lite
```

脚本适用于已存在的默认数据库和数字形式的非 root UID:GID，使用现有容器的本地镜像，无需拉取新版本。已可写时不会修改权限。否则先停止运行中的容器，将数据库和辅助文件打包到当前目录的 `sub-manager-backup.*`，再修复目录本身及这些文件的属主和权限。检查通过后恢复原先运行的容器。失败时保持停机并检查提示。原本已停止的容器可用 `docker start sub-manager-lite` 启动。

若 `/data` 实际以只读方式挂载，请先将挂载改为读写并重建容器。使用自定义数据库路径、NAS 或 ACL 时，请在宿主机检查相应路径的访问控制。

## v0.6.0 接口

以下接口均需 `X-API-Token`。完整字段见 [Swagger](http://127.0.0.1:8000/docs/)。

| 操作 | 用途 |
|---|---|
| `GET /subscriptions/?limit=50&offset=0` | 订阅列表。省略分页参数仍返回全部，limit 为 1–500 |
| `GET /subscriptions/stats?period=yearly` | 当前活跃且未过期订阅的年化费用，monthly 为月均费用 |
| `GET /payments?confirmed=false` | 待确认账单。支持 subscription_id、from、to、limit、offset |
| `POST /subscriptions/{id}/payments` | 补记已确认的扣费。示例 `{"paid_on":"2026-01-05","amount":15.99,"currency":"USD"}`，传 `{}` 使用今天和订阅价格、币种 |
| `PUT /payments/{id}` | 确认或修正扣费，例如 `{"confirmed":true,"amount":14.99}`，还可修改 currency、paid_on |
| `DELETE /payments/{id}` | 删除单笔记录 |
| `GET /payments/stats?period=yearly` | 今年至今已确认支出，默认本月至今。也可改用 `?from=2026-01-01&to=2026-03-31`，包含两端 |
| `GET /subscriptions/export` | 下载包含订阅及扣费记录的 JSON，妥善保管 |
| `POST /subscriptions/import` | 以 application/json 提交原备份（最多 32 MiB）。按原 ID 追加，冲突返回 409，整批回滚 |

自动续期只生成待确认账单，停机后按当前订阅价格补记最近 365 天的到期日。每个订阅每天最多一条，已有记录用 PUT 确认。手动记账不改变到期日。修改或删除订阅均保留扣费快照，删除后关联 ID 置空。服务不会向支付平台发起扣款。

两种统计都支持 `base_currency`，使用当前参考汇率，缓存 6 小时，刷新失败时可沿用 24 小时内的缓存。`rates_available=false` 时总额只含可折算部分，原币合计见 `breakdown_by_currency`。跨币种折算可能与银行历史结算金额不同。

支持 Daily、Weekly、Monthly、Yearly。每 30 天可用 `{"billing_cycle":"Daily","billing_interval":30}`。新写入的名称为 1–200 字符，分类为 1–100 字符，币种为三个英文字母，金额大于 0 且不超过 10 亿，最多六位小数。旧数据如不符合规则，请先修正再导入。

## Rust 本地开发

需要 Rust 1.88 或更高版本。

```bash
cargo test --locked
export API_TOKEN="$(openssl rand -hex 32)"
cargo run --release --locked
```

默认数据库为 `sqlite:///./sub_manager.db`；Docker 镜像继续使用 `sqlite:////data/sub_manager.db`。

## 安全注意事项

- `API_TOKEN` 必须设置为强随机值（至少 16 位）。服务启动时会校验，长度不足的 Token 或已知占位符将拒绝启动。
- 公网部署时务必通过 HTTPS 反向代理（Nginx/Caddy 等）访问，避免 Token 明文传输被窃听。
- 服务内置按 IP 限流，鉴权失败次数过多会返回 429，用于防爆破；该限流基于进程内内存，仅适用于单实例部署。
- `/`、`/docs`、`/openapi.json`、`/redoc` 默认未鉴权，公网部署建议在反向代理层限制文档端点的访问。

## Agent 使用指南

详见 [SKILL.md](./SKILL.md)

## 首次使用

首次调用时，Agent 会询问服务地址和 Token，并自动保存到 `~/.sub_manager_lite_setting.json`。后续调用无需重复提供。

## 常用 Prompt 示例

### 1. 首次配置

```
配置 Sub Manager Lite 服务：
服务地址：http://localhost:8000
Token：your-token-here
```

### 2. 记录订阅

```
帮我记录一个订阅：Netflix，每月 15.99 美元，下次扣费日期是 2024-12-15，分类是娱乐，开启自动续期。
```

### 3. 查看花费统计

```
查看我今年的订阅总花费。
```

### 4. 设置定时提醒

```
每天早上 9 点帮我检查未来 7 天即将扣费的订阅，如果有则提醒我。
```

### 5. 从 Wallos 迁移

```
把我的 Wallos 订阅数据迁移过来。
Wallos 地址：http://your-wallos.com
Wallos Token：wallos-token
```

### 6. 更新订阅

```
Netflix 涨价了，帮我更新价格到 18.99 美元，到期日改成 2025-01-15。
```

### 7. 取消订阅

```
帮我取消 Netflix 的订阅。
```

### 8. 更新服务配置

```
Sub Manager 服务地址改成了 http://192.168.1.100:8000，帮我更新配置。
```
