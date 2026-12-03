# syntax=docker/dockerfile:1

# ---------------------------------------------------------------------------
# Stage 1: build the Rust binary
# ---------------------------------------------------------------------------
FROM rust:1.97-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release

# ---------------------------------------------------------------------------
# Stage 2: slim runtime with ffmpeg + yt-dlp on PATH
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim

# ffmpeg provides both `ffmpeg` and `ffprobe`; yt-dlp powers YouTube import;
# ca-certificates for the version-check HTTPS call; curl for the healthcheck.
# The apt yt-dlp package is too old for YouTube's current API, so install the
# latest standalone binary (recommended install method) instead.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ffmpeg \
        ca-certificates \
        curl \
        python3 \
        unzip \
    && rm -rf /var/lib/apt/lists/* \
    && curl -fsSL https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp \
        -o /usr/local/bin/yt-dlp \
    && chmod +x /usr/local/bin/yt-dlp \
    && DENO_VERSION=$(curl -fsSL https://dl.deno.land/release-latest.txt) \
    && curl -fsSL -o /tmp/deno.zip "https://dl.deno.land/release/${DENO_VERSION}/deno-x86_64-unknown-linux-gnu.zip" \
    && unzip -o /tmp/deno.zip -d /tmp/deno-bin \
    && mv /tmp/deno-bin/deno /usr/local/bin/deno \
    && chmod +x /usr/local/bin/deno \
    && rm -rf /tmp/deno-bin /tmp/deno.zip

WORKDIR /app
COPY --from=builder /build/target/release/home-video ./home-video
# Remote-compute helper (docs/plans/remote-compute.md): second binary in the
# same image, used by an opportunistic remote worker.
COPY --from=builder /build/target/release/home-video-helper ./home-video-helper
# Static UI served by the app (Library / Video / Playlist / Admin tabs).
COPY static ./static

ENV HOME_VIDEO_PORT=8080
EXPOSE 8080

ENTRYPOINT ["./home-video"]
