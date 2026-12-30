# The build images (`linux`, `windows`) and the Linux that the Windows app brings (`wsl`).
FROM rust:1-trixie AS linux
RUN apt-get update && apt-get install -y --no-install-recommends \
    clang lld mold pkg-config cmake git python3 rsync zsh netcat-openbsd bubblewrap \
    libssl-dev libfontconfig-dev libfreetype-dev libxkbcommon-dev libxkbcommon-x11-dev \
    libx11-dev libx11-xcb-dev libxcb1-dev libxcb-xkb-dev libxi-dev libxrandr-dev \
    libvulkan-dev libwayland-dev libasound2-dev libzstd-dev \
    && rm -rf /var/lib/apt/lists/*
# The tests run as this user; ssh-keygen wants to know who it is for. Not the $USER of the tests: their home folder is another one.
RUN rustup component add clippy rustfmt rust-analyzer rust-src && useradd -u 1000 -M -s /bin/sh tests

# Cross build for Windows with mingw-w64: no Microsoft SDK needed.
FROM linux AS windows
RUN apt-get update && apt-get install -y --no-install-recommends mingw-w64 && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-pc-windows-gnu

# The Linux Malachite brings to Windows: `docker build --target wsl -o type=tar,dest=…` writes what `wsl --import` reads.
# The programs of Malachite are not in here; script/build/wsl/install.sh puts them in, and each newer version of them.
FROM debian:trixie-slim AS wsl
RUN apt-get update && apt-get install -y --no-install-recommends \
    systemd systemd-sysv dbus libpam-systemd bubblewrap uidmap slirp4netns fuse-overlayfs iptables kmod socat \
    ca-certificates curl git git-lfs openssh-client python3 python3-venv ripgrep jq less procps iproute2 file patch \
    unzip zip xz-utils zsh build-essential pkg-config \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 1000 -s /bin/bash malachite && install -d -o malachite -g malachite -m 700 /data \
    && echo malachite:100000:65536 > /etc/subuid && cp /etc/subuid /etc/subgid \
    && systemctl mask getty.target console-getty.service systemd-networkd-wait-online.service apt-daily.timer apt-daily-upgrade.timer
# The Docker the agents build and test in (agents-docker.service): static programs, without root.
COPY --from=docker:29-dind-rootless /usr/local/bin/ /usr/local/bin/
COPY --from=docker:29-dind-rootless /usr/local/libexec/docker/cli-plugins/ /usr/local/libexec/docker/cli-plugins/
RUN rm -f /usr/local/bin/dind /usr/local/bin/*entrypoint.sh /usr/local/bin/modprobe
COPY wsl/wsl.conf /etc/wsl.conf
