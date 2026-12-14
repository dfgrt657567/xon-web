FROM rust:bookworm AS builder
WORKDIR /app
COPY MovieBox-TUI ./MovieBox-TUI
COPY XON-Web ./XON-Web
WORKDIR /app/XON-Web
ENV CARGO_BUILD_JOBS=2
ENV CARGO_PROFILE_RELEASE_LTO=false
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/XON-Web/target/release/xon-web /usr/local/bin/xon-web
ENV PORT=7860
EXPOSE 7860
CMD ["xon-web"]
