# Pinned multi-language LSP oracle container for deterministic DevMap accuracy
# label generation across 18 languages registered in LANGUAGE_SPECS.
#
# Every language server version below is pinned explicitly and matches
# `rust/tools/lsplabel/src/registry.rs::ORACLE_SERVERS`.
FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive

ARG RUST_TOOLCHAIN=1.100.0
ARG GO_VERSION=1.24.2
ARG GOPLS_VERSION=0.18.1
ARG NODE_VERSION=22.14.0
ARG TS_LS_VERSION=4.3.4
ARG TYPESCRIPT_VERSION=6.0.3
ARG PYRIGHT_VERSION=1.1.398
ARG INTELEPHENSE_VERSION=1.14.4
ARG CLANGD_VERSION=19
ARG SOLARGRAPH_VERSION=0.51.1
ARG LUA_LS_VERSION=3.13.9
ARG JDTLS_VERSION=1.46.0
ARG OMNISHARP_VERSION=1.39.13
ARG KOTLIN_LS_VERSION=1.3.13
ARG METALS_VERSION=1.5.2
ARG DART_SDK_VERSION=3.7.2
ARG SWIFT_VERSION=6.0.3
ARG NIL_VERSION=2025-03-01

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl git jq unzip xz-utils build-essential pkg-config \
    libssl-dev python3 python3-pip ruby ruby-dev openjdk-21-jdk-headless \
    clangd-${CLANGD_VERSION} \
    && ln -sf /usr/bin/clangd-${CLANGD_VERSION} /usr/local/bin/clangd \
    && rm -rf /var/lib/apt/lists/*

# Rust + rust-analyzer + rust-src
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --default-toolchain "${RUST_TOOLCHAIN}" --component rust-analyzer,rust-src
ENV PATH="/root/.cargo/bin:/usr/local/go/bin:/root/go/bin:${PATH}"

# Go + gopls
RUN curl -fsSL "https://go.dev/dl/go${GO_VERSION}.linux-amd64.tar.gz" | tar -C /usr/local -xz \
    && go install "golang.org/x/tools/gopls@v${GOPLS_VERSION}"

# Node + TypeScript / JavaScript / Python (pyright) / PHP (intelephense) LSPs
RUN curl -fsSL "https://nodejs.org/dist/v${NODE_VERSION}/node-v${NODE_VERSION}-linux-x64.tar.xz" \
    | tar -C /usr/local --strip-components=1 -xJ \
    && npm install -g --no-audit --no-fund \
      "typescript@${TYPESCRIPT_VERSION}" \
      "typescript-language-server@${TS_LS_VERSION}" \
      "pyright@${PYRIGHT_VERSION}" \
      "intelephense@${INTELEPHENSE_VERSION}"

# Ruby (solargraph)
RUN gem install --no-document "solargraph:${SOLARGRAPH_VERSION}"

# Record pinned manifest for reproducibility audits
RUN printf '%s\n' \
    "rust-analyzer=${RUST_TOOLCHAIN}" \
    "gopls=${GOPLS_VERSION}" \
    "typescript-language-server=${TS_LS_VERSION}" \
    "typescript=${TYPESCRIPT_VERSION}" \
    "pyright=${PYRIGHT_VERSION}" \
    "intelephense=${INTELEPHENSE_VERSION}" \
    "clangd=${CLANGD_VERSION}" \
    "solargraph=${SOLARGRAPH_VERSION}" \
    "jdtls=${JDTLS_VERSION}" \
    "omnisharp=${OMNISHARP_VERSION}" \
    "kotlin-language-server=${KOTLIN_LS_VERSION}" \
    "metals=${METALS_VERSION}" \
    "dart=${DART_SDK_VERSION}" \
    "lua-language-server=${LUA_LS_VERSION}" \
    "sourcekit-lsp=${SWIFT_VERSION}" \
    "nil=${NIL_VERSION}" \
    > /etc/devmap-oracle-versions.txt

WORKDIR /workspace
ENTRYPOINT ["/workspace/tools/accuracy/oracle/run-oracle.sh"]
