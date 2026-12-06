# Pre-baked Debian 13 (trixie) CI job image for NekoTerm Windows cross-checks
# (scripts/ci/cross-windows.sh: LLVM 19 clang/lld-link/llvm-lib + Rust + cargo-xwin + sccache).
#
# Base pinned by digest (same image as .forgejo/workflows/ci.yml).
# Pass --build-arg BAKE_XWIN_SYSROOT=1 to bake and verify the pinned Windows sysroot under
# /opt/xwin-sdk (default 0 so public mirror builds do not download Microsoft's SDK unasked).
# Build and push (digest-pinned in .forgejo/workflows/ci.yml):
#   DOCKER_BUILDKIT=0 docker build --build-arg RUST_VERSION=1.98.1 --build-arg XWIN_VERSION=0.24.1 \
#     --build-arg BAKE_XWIN_SYSROOT=1 \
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
      nodejs git ca-certificates curl zstd xz-utils \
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

ARG BAKE_XWIN_SYSROOT=0
COPY scripts/ci/xwin-sysroot.sha256 scripts/ci/verify-xwin-sysroot.sh /tmp/xwin-pin/
RUN set -eux; \
    case "${BAKE_XWIN_SYSROOT}" in \
      1) \
        PIN_URL=$(sed -n 's/^url[[:space:]][[:space:]]*//p' /tmp/xwin-pin/xwin-sysroot.sha256 | head -n1 | tr -d '[:space:]'); \
        PIN_SHA=$(grep -E '^[0-9a-f]{64}[[:space:]]*$' /tmp/xwin-pin/xwin-sysroot.sha256 | head -n1 | tr -d '[:space:]'); \
        [ -n "${PIN_URL}" ]; \
        [ -n "${PIN_SHA}" ]; \
        curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 3 \
          -o /tmp/xwin-pin/windows-msvc-sysroot.tar.xz "${PIN_URL}"; \
        mkdir -p /opt/xwin-sdk/windows-msvc-sysroot /opt/xwin-sdk/_extract; \
        tar --no-same-owner -xJf /tmp/xwin-pin/windows-msvc-sysroot.tar.xz -C /opt/xwin-sdk/_extract; \
        rm -f /tmp/xwin-pin/windows-msvc-sysroot.tar.xz; \
        if [ -d /opt/xwin-sdk/_extract/windows-msvc-sysroot/lib ] && [ -d /opt/xwin-sdk/_extract/windows-msvc-sysroot/include ]; then \
          mv /opt/xwin-sdk/_extract/windows-msvc-sysroot /opt/xwin-sdk/windows-msvc-sysroot/windows-msvc-sysroot; \
        elif [ -d /opt/xwin-sdk/_extract/lib ] && [ -d /opt/xwin-sdk/_extract/include ]; then \
          mv /opt/xwin-sdk/_extract /opt/xwin-sdk/windows-msvc-sysroot/windows-msvc-sysroot; \
        else \
          echo "Unexpected windows-msvc-sysroot.tar.xz layout" >&2; \
          ls -la /opt/xwin-sdk/_extract >&2; \
          exit 1; \
        fi; \
        rm -rf /opt/xwin-sdk/_extract; \
        test -d /opt/xwin-sdk/windows-msvc-sysroot/windows-msvc-sysroot/lib/aarch64-unknown-windows-msvc; \
        test -d /opt/xwin-sdk/windows-msvc-sysroot/windows-msvc-sysroot/lib/x86_64-unknown-windows-msvc; \
        test -d /opt/xwin-sdk/windows-msvc-sysroot/windows-msvc-sysroot/include; \
        bash /tmp/xwin-pin/verify-xwin-sysroot.sh \
          /opt/xwin-sdk/windows-msvc-sysroot/windows-msvc-sysroot \
          /tmp/xwin-pin/xwin-sysroot.sha256; \
        INC=/opt/xwin-sdk/windows-msvc-sysroot/windows-msvc-sysroot/include; \
        if [ -f "${INC}/windows.h" ] && [ ! -e "${INC}/Windows.h" ]; then \
          ln -s windows.h "${INC}/Windows.h"; \
        fi; \
        printf '%s\n' "${PIN_URL}" > /opt/xwin-sdk/windows-msvc-sysroot/DONE; \
        printf '%s\n' "${PIN_SHA}" > /opt/xwin-sdk/windows-msvc-sysroot/VERIFIED_SHA256; \
        chmod -R a+rX /opt/xwin-sdk; \
        ;; \
      0) ;; \
      *) echo "Invalid BAKE_XWIN_SYSROOT=${BAKE_XWIN_SYSROOT} (expected 0 or 1)" >&2; exit 1 ;; \
    esac; \
    rm -rf /tmp/xwin-pin

LABEL org.opencontainers.image.title="nekoterm-ci-cross" \
      org.opencontainers.image.description="Debian 13 Windows cross-check image for NekoTerm (Rust ${RUST_VERSION}, LLVM 19, cargo-xwin ${XWIN_VERSION}, sccache ${SCCACHE_VERSION})" \
      org.opencontainers.image.version="${RUST_VERSION}-xwin-${XWIN_VERSION}"
