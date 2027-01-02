# Pre-baked Debian 13 (trixie) CI job image for NekoTerm Linux jobs:
# lint, test, selftest, docker, and end-to-end GUI suites.
#
# Base pinned by digest (same image as .forgejo/workflows/ci.yml).
# Build and push (digest-pinned in .forgejo/workflows/ci.yml):
#   DOCKER_BUILDKIT=0 docker build --build-arg RUST_VERSION=1.98.1 \
#     -t <registry>/nekoguntai-castle/nekoterm-ci-linux:rust-1.98.1 \
#     -f scripts/ci/images/nekoterm-ci-linux.Dockerfile .
#   docker push <registry>/nekoguntai-castle/nekoterm-ci-linux:rust-1.98.1
#   docker buildx imagetools inspect <registry>/nekoguntai-castle/nekoterm-ci-linux:rust-1.98.1 --format '{{.Manifest.Digest}}'
#
# Note: when updating the pinned image digest in .forgejo/workflows/ci.yml and
# .forgejo/workflows/cache-warm.yml to an image that adds `mold`, bump the 4 linker-using
# cache key versions (`build`, `update-hooks`, `test`, `ssh`) in lockstep across both
# workflows. Cargo hashes RUSTFLAGS into dependency fingerprints, so an unbumped exact
# cache hit on older `lld` caches would recompile dependencies on every PR without re-saving.
FROM docker.io/library/debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

ARG RUST_VERSION=1.98.1
ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN set -eux; \
    apt-get update -qq; \
    apt-get install -y -qq --no-install-recommends \
      nodejs git ca-certificates curl zstd \
      build-essential pkg-config lld mold \
      libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev \
      libwayland-dev libfontconfig-dev libvulkan1 libssl-dev \
      dbus-daemon python3 python3-dbus python3-gi openssl \
      xvfb x11-utils x11-apps python3-pil mesa-vulkan-drivers vulkan-tools \
      fontconfig fonts-dejavu-core fonts-noto-cjk libxkbcommon-x11-0 \
      docker-cli socat openssh-client netcat-openbsd \
      iproute2 procps bc tmux xauth libicu76; \
    rm -rf /var/lib/apt/lists/*

RUN set -eux; \
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 https://sh.rustup.rs \
      | sh -s -- -y --no-modify-path --profile minimal --default-toolchain "${RUST_VERSION}" \
        --component clippy --component rustfmt; \
    rustc --version; \
    cargo --version; \
    cargo clippy --version; \
    cargo fmt --version; \
    ld.lld --version; \
    mold --version; \
    docker --version; \
    python3 -c 'import PIL, dbus, gi; print("python deps ok")'; \
    chmod -R a+rX "${RUSTUP_HOME}" "${CARGO_HOME}"

RUN ln -sf "${CARGO_HOME}"/bin/* /usr/local/bin/

ARG PWSH_VERSION=7.7.0
ARG PWSH_SHA256=c89d9c682d2c403dfe726f3df948e359675235a5bd6fab535776de69729ca0cb
RUN set -eux; \
    [ "$(uname -m)" = x86_64 ]; \
    curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 \
      -o /tmp/pwsh.tar.gz \
      "https://github.com/PowerShell/PowerShell/releases/download/v${PWSH_VERSION}/powershell-${PWSH_VERSION}-linux-x64.tar.gz"; \
    echo "${PWSH_SHA256}  /tmp/pwsh.tar.gz" | sha256sum -c -; \
    mkdir -p "/opt/microsoft/powershell/${PWSH_VERSION}"; \
    tar --no-same-owner -xzf /tmp/pwsh.tar.gz -C "/opt/microsoft/powershell/${PWSH_VERSION}"; \
    chmod -R a+rX "/opt/microsoft/powershell/${PWSH_VERSION}"; \
    chmod a+rx "/opt/microsoft/powershell/${PWSH_VERSION}/pwsh"; \
    ln -sf "/opt/microsoft/powershell/${PWSH_VERSION}/pwsh" /usr/local/bin/pwsh; \
    rm -f /tmp/pwsh.tar.gz; \
    pwsh -NoProfile -Command '$PSVersionTable.PSVersion.ToString()'

ARG SCCACHE_VERSION=0.21.0
ARG SCCACHE_SHA256=178e37c0b0d48f8f95f72b6ea9e1f2c1327be93822dc98de36d25c851dc65c80
RUN set -eux; \
    [ "$(uname -m)" = x86_64 ]; \
    curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 \
      -o /tmp/sccache.tar.gz \
      "https://github.com/mozilla/sccache/releases/download/v${SCCACHE_VERSION}/sccache-v${SCCACHE_VERSION}-x86_64-unknown-linux-musl.tar.gz"; \
    echo "${SCCACHE_SHA256}  /tmp/sccache.tar.gz" | sha256sum -c -; \
    tar --no-same-owner --strip-components=1 -xzf /tmp/sccache.tar.gz \
      -C /usr/local/bin "sccache-v${SCCACHE_VERSION}-x86_64-unknown-linux-musl/sccache"; \
    chmod a+rx /usr/local/bin/sccache; \
    rm -f /tmp/sccache.tar.gz; \
    sccache --version

ARG NEXTEST_VERSION=0.9.152
ARG NEXTEST_SHA256=521c5f790ed07ee69d0a88403d9d86a8c8ab27977f12fc73f22aa4e7e14a0f71
RUN set -eux; \
    [ "$(uname -m)" = x86_64 ]; \
    curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 \
      -o /tmp/nextest.tar.gz \
      "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-${NEXTEST_VERSION}/cargo-nextest-${NEXTEST_VERSION}-x86_64-unknown-linux-musl.tar.gz"; \
    echo "${NEXTEST_SHA256}  /tmp/nextest.tar.gz" | sha256sum -c -; \
    tar --no-same-owner -xzf /tmp/nextest.tar.gz -C /usr/local/bin cargo-nextest; \
    chmod a+rx /usr/local/bin/cargo-nextest; \
    rm -f /tmp/nextest.tar.gz; \
    cargo nextest --version

ARG CARGO_AUDIT_VERSION=0.23.0
ARG CARGO_AUDIT_SHA256=4f01c74ed84b2dffd0b1d37012a62cdf2a92c96e25bdf8eec7fcc0d4d3eb7811
RUN set -eux; \
    [ "$(uname -m)" = x86_64 ]; \
    curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 \
      -o /tmp/cargo-audit.tgz \
      "https://github.com/rustsec/rustsec/releases/download/cargo-audit/v${CARGO_AUDIT_VERSION}/cargo-audit-x86_64-unknown-linux-musl-v${CARGO_AUDIT_VERSION}.tgz"; \
    echo "${CARGO_AUDIT_SHA256}  /tmp/cargo-audit.tgz" | sha256sum -c -; \
    tar --no-same-owner --strip-components=1 -xzf /tmp/cargo-audit.tgz \
      -C /usr/local/bin "cargo-audit-x86_64-unknown-linux-musl-v${CARGO_AUDIT_VERSION}/cargo-audit"; \
    chmod a+rx /usr/local/bin/cargo-audit; \
    rm -f /tmp/cargo-audit.tgz; \
    cargo audit --version

LABEL org.opencontainers.image.title="nekoterm-ci-linux" \
      org.opencontainers.image.description="Debian 13 CI image for NekoTerm (Rust ${RUST_VERSION}, mold, lld, sccache ${SCCACHE_VERSION}, nextest ${NEXTEST_VERSION}, cargo-audit ${CARGO_AUDIT_VERSION}, GUI/Vulkan/D-Bus/Docker test deps)" \
      org.opencontainers.image.version="${RUST_VERSION}"
