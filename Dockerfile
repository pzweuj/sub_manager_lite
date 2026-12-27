FROM rust:1.88-alpine AS builder

RUN apk add --no-cache musl-dev
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM alpine:3.23

RUN apk add --no-cache ca-certificates tzdata
WORKDIR /app
COPY --from=builder /app/target/release/sub_manager_lite .
RUN addgroup -g 10001 -S submanager && adduser -S -D -H -u 10001 -G submanager submanager \
    && mkdir -p /data && chown 10001:10001 /data
USER 10001:10001
ENV DATABASE_URL="sqlite:////data/sub_manager.db"
EXPOSE 8000
CMD ["./sub_manager_lite"]
