FROM rust:1.99-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

# ffmpeg does the audio decoding (AC-3, E-AC-3, DTS, TrueHD...).
FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ffmpeg \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /src/target/release/subcheck-rs /usr/local/bin/subcheck

USER 1000:1000

ENTRYPOINT ["/usr/local/bin/subcheck"]
