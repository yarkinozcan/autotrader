# Two-stage build: compile with the full toolchain, run on a slim image as a non-root user.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p at-app

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates tini \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 autotrader
WORKDIR /app
COPY --from=build /src/target/release/autotrader /usr/local/bin/autotrader
COPY config ./config
COPY scenarios ./scenarios
RUN mkdir -p /app/data && chown -R autotrader /app/data
USER autotrader
VOLUME ["/app/data"]
# The ops API binds 127.0.0.1 by default; to reach it from the host, set platform.ops_bind to
# 0.0.0.0:9184 AND platform.ops_token_env (non-loopback binds require a bearer token).
EXPOSE 9184
ENTRYPOINT ["/usr/bin/tini", "--", "autotrader"]
CMD ["run", "-c", "config/autotrader.toml"]
