# デモ運用（paper）を常駐させるためのイメージ（#31）。
# 取引プロセスは待ち受けポートを持たない（EXPOSE しない）。API キーは使わない。
# データベース・設定・ログはボリュームに置く（compose.yaml）。

FROM rust:1.89-bookworm AS build
# 実行の記録（runs.code_version）に残すコミット（.git はイメージに含めない）。
# 例: GIT_HASH=$(git rev-parse --short=12 HEAD) docker compose build
ARG GIT_HASH=""
ENV CRYPTO_ANALYZER_GIT_HASH=${GIT_HASH}
WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY schema.sql ./
COPY migrations ./migrations
COPY assets ./assets
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --home /app --shell /usr/sbin/nologin app \
    && mkdir -p /app/data /app/config /app/logs /app/backup \
    && chown -R app:app /app
COPY --from=build /src/target/release/crypto-analyzer /usr/local/bin/crypto-analyzer
USER app
WORKDIR /app
ENTRYPOINT ["crypto-analyzer"]
