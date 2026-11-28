# Pre-baked Debian 13 (trixie) CI job image for NekoTerm Windows cross-checks
# (scripts/ci/cross-windows.sh: LLVM 19 clang/lld-link/llvm-lib + Rust + cargo-xwin).
#
# Base pinned by digest (same image as .forgejo/workflows/ci.yml).
# Build and push (digest-pinned in .forgejo/workflows/ci.yml):
#   DOCKER_BUILDKIT=0 docker build --build-arg RUST_VERSION=1.98.1 --build-arg XWIN_VERSION=0.24.1 \
#     -t <registry>/nekoguntai-castle/nekoterm-ci-cross:rust-1.98.1-xwin-0.24.1 \
#     -f scripts/ci/images/nekoterm-ci-cross.Dockerfile .
#   docker push <registry>/nekoguntai-castle/nekoterm-ci-cross:rust-1.98.1-xwin-0.24.1
#   docker buildx imagetools inspect <registry>/nekoguntai-castle/nekoterm-ci-cross:rust-1.98.1-xwin-0.24.1 --format '{{.Manifest.Digest}}'
FROM docker.io/library/debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

ARG RUST_VERSION=1.98.1
ARG XWIN_VERSION=0.24.1
ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    LLVM_BIN=/usr/lib/llvm-19/bin \
    PATH=/usr/lib/llvm-19/bin:/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN set -eux; \
    apt-get update -qq; \
    apt-get install -y -qq --no-install-recommends \
      nodejs git ca-certificates curl zstd \
      build-essential pkg-config libssl-dev \
      clang-19 lld-19 llvm-19; \
    rm -rf /var/lib/apt/lists/*

RUN set -eux; \
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 https://sh.rustup.rs \
      | sh -s -- -y --no-modify-path --profile minimal --default-toolchain "${RUST_VERSION}" \
        --component clippy --component rustfmt \
        --target aarch64-pc-windows-msvc --target x86_64-pc-windows-msvc; \
    cargo install cargo-xwin --locked --version "${XWIN_VERSION}"; \
    rm -rf "${CARGO_HOME}/registry" "${CARGO_HOME}/git"; \
    rustc --version; \
    cargo xwin --version; \
    clang --version; \
    lld-link --version; \
    llvm-lib --version; \
    chmod -R a+rX "${RUSTUP_HOME}" "${CARGO_HOME}"

RUN ln -sf "${CARGO_HOME}"/bin/* /usr/local/bin/ && \
    ln -sf /usr/lib/llvm-19/bin/clang /usr/lib/llvm-19/bin/lld-link /usr/lib/llvm-19/bin/llvm-lib /usr/local/bin/

LABEL org.opencontainers.image.title="nekoterm-ci-cross" \
      org.opencontainers.image.description="Debian 13 Windows cross-check image for NekoTerm (Rust ${RUST_VERSION}, LLVM 19, cargo-xwin ${XWIN_VERSION})" \
      org.opencontainers.image.version="${RUST_VERSION}-xwin-${XWIN_VERSION}"
