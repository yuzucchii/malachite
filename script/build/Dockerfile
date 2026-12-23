# The build image (`linux`, `windows`) and the image mlcd runs in where the system is not a Mac (`runtime`).
FROM rust:1-trixie AS linux
RUN apt-get update && apt-get install -y --no-install-recommends \
    clang lld mold pkg-config cmake git python3 rsync zsh netcat-openbsd \
    libssl-dev libfontconfig-dev libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev \
    libx11-dev libx11-xcb-dev libxcb1-dev libxcb-xkb-dev libxi-dev libxrandr-dev \
    libvulkan-dev libwayland-dev libasound2-dev libzstd-dev \
    && rm -rf /var/lib/apt/lists/*
RUN rustup component add clippy rustfmt

# Cross build for Windows with mingw-w64: no Microsoft SDK needed.
FROM linux AS windows
RUN apt-get update && apt-get install -y --no-install-recommends mingw-w64 && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-pc-windows-gnu

FROM debian:trixie-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git socat python3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 1000 malachite && install -d -o malachite -g malachite -m 700 /data
ENV MLC_HOME=/data PATH=/app:$PATH
USER malachite
WORKDIR /home/malachite
ENTRYPOINT ["/app/mlcd"]
