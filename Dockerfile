# syntax=docker/dockerfile:1

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin casita \
    && mkdir -p /out/data \
    && cp target/release/casita /out/casita

# One statically linked ffmpeg, to cut a still picture from a camera's video
# stream (only used with `protocol = "app"` cameras).
FROM mwader/static-ffmpeg:7.1.1 AS ffmpeg

# glibc, ffmpeg and nothing else; runs as uid 65532.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /out/casita /usr/local/bin/casita
COPY --from=ffmpeg /ffmpeg /usr/local/bin/ffmpeg
# Owned by the runtime user so a fresh named volume is writable.
COPY --from=build --chown=nonroot:nonroot /out/data /data
ENV CASITA_CONFIG=/config/casita.toml
WORKDIR /data
VOLUME /data
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
    CMD ["/usr/local/bin/casita", "--healthcheck"]
ENTRYPOINT ["/usr/local/bin/casita"]
