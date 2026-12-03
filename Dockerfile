# The image of adam-gateway:
#
#   docker build -t ghcr.io/vaam-apps/adam-gateway .
#
# The shape is ADORSYS-GIS/lightbridge-authz's: a static musl binary compiled on alpine, shipped on
# distroless `nonroot`. The `builder` stage compiles the workspace's dependencies once (cargo-chef), then the
# gateway, so an ordinary commit recompiles only our own crates.
#
# The Rust stages run on the BUILD platform and cross-compile to the target with zig (cargo-zigbuild)
# as the C compiler and linker, so an arm64 image, should one be wanted, costs one native-speed compile
# instead of a QEMU-emulated one; the final stage only COPYs, so nothing executes under the target
# architecture. Build either with:
#
#   docker buildx build --platform linux/amd64 ...
#   docker buildx build --platform linux/arm64 ...

ARG RUST_VERSION=1.98.1
# Overridable for a registry mirror: --build-arg RUST_IMAGE=mirror.gcr.io/library/rust:1.98.1-alpine
# Fully qualified: podman and buildah resolve a short name only when registries.conf says where.
ARG RUST_IMAGE=docker.io/library/rust:${RUST_VERSION}-alpine

FROM --platform=$BUILDPLATFORM ${RUST_IMAGE} AS chef

# rust-toolchain.toml names the same release as the base image; naming it here keeps rustup from
# trying to fetch the clippy/rustfmt components it lists for development.
ARG RUST_VERSION
ENV RUSTUP_TOOLCHAIN=${RUST_VERSION}

# reqwest uses rustls (no OpenSSL to link), but rustls' default provider, aws-lc, compiles C
# and assembly, which needs a C toolchain and cmake. `git` is for the adam-stream git dependency (Cargo.toml pins it to an
# exact rev).
# hadolint ignore=DL3018
RUN --mount=type=cache,target=/var/cache/apk \
    apk add musl-dev git build-base cmake py3-pip curl xz
# Fetch git dependencies with that `git`, not cargo's built-in libgit2, which gives up on a slow link.
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true

# `cargo auditable` embeds the dependency list in the binary. Without it Trivy scans the base
# image and ZERO Rust crates, and a green scan means nothing. cargo-chef splits the dependency
# build from ours (below). All three tools are pinned, so this layer only changes when we bump them.
#
# On an x86_64 build host (CI, most laptops) the three come as their releases' musl binaries,
# each checked against the SHA-256 below (a version bump needs its new hash: the release's own
# `.sha256` file has it). Anywhere else they are compiled, as cargo-zigbuild publishes no musl
# binary for aarch64. Downloading saves compiling them on every build that has no layer cache.
ARG CARGO_AUDITABLE_VERSION=0.7.7
ARG CARGO_CHEF_VERSION=0.1.78
#
# The cross toolchain: zig (from PyPI's `ziglang`, pinned by version AND wheel hash, one hash per
# build-host arch) and cargo-zigbuild, which wraps it as cargo's C compiler and linker. aws-lc-sys,
# ring and psm compile C for the target, so a Rust-only cross target is not enough. Both musl
# targets are installed, so the same layer serves either --platform.
ARG CARGO_ZIGBUILD_VERSION=0.24.0
ARG ZIGLANG_VERSION=0.17.0
ARG CARGO_AUDITABLE_SHA256=7676443367c5e33d9fb22acef63cccb5e9202de12dae1b0579995eb3e2bc7a18
ARG CARGO_CHEF_SHA256=aca691abfbfbbe00d482e0ed2249eec3091b65e96a0ce92947fb5b254d48b16d
ARG CARGO_ZIGBUILD_SHA256=52be2cb85ad3875682564a29bac1832b2ab3db68b1c504765c92d5249cc9b96f
RUN set -eu; \
    if [ "$(uname -m)" = x86_64 ]; then \
      fetch() { \
        dir="$3-x86_64-unknown-linux-musl"; \
        curl -sSfL -o /tmp/tool.tar.xz "https://github.com/$1/releases/download/v$2/${dir}.tar.xz"; \
        echo "$4  /tmp/tool.tar.xz" | sha256sum -c -; \
        tar -xJf /tmp/tool.tar.xz -C /tmp; \
        install -m 755 "/tmp/${dir}/$3" /usr/local/cargo/bin/; \
        rm -rf /tmp/tool.tar.xz "/tmp/${dir}"; \
      }; \
      fetch rust-secure-code/cargo-auditable "${CARGO_AUDITABLE_VERSION}" cargo-auditable "${CARGO_AUDITABLE_SHA256}"; \
      fetch LukeMathWalker/cargo-chef "${CARGO_CHEF_VERSION}" cargo-chef "${CARGO_CHEF_SHA256}"; \
      fetch rust-cross/cargo-zigbuild "${CARGO_ZIGBUILD_VERSION}" cargo-zigbuild "${CARGO_ZIGBUILD_SHA256}"; \
    else \
      cargo install --locked "cargo-auditable@${CARGO_AUDITABLE_VERSION}" "cargo-chef@${CARGO_CHEF_VERSION}" \
        "cargo-zigbuild@${CARGO_ZIGBUILD_VERSION}"; \
      rm -rf /usr/local/cargo/registry; \
    fi \
    && printf 'ziglang==%s --hash=sha256:%s --hash=sha256:%s\n' "${ZIGLANG_VERSION}" \
      97079827064a7492cce5541ceb438ae8003ce1e54e399676da2d62fb7a5dc08b \
      d2804f94f54f7fcf8169f4b212a619ad688a4e2e6592e976f0cf2e58e2cd8af3 > /tmp/zig.txt \
    && pip install --no-cache-dir --break-system-packages --require-hashes -r /tmp/zig.txt \
    && rm /tmp/zig.txt \
    && rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl

WORKDIR /app

# The dependency list of the workspace, without its sources: `recipe.json` changes only when a
# Cargo.toml or Cargo.lock does (cargo-chef masks our own crates' versions, so a release-please
# version bump does not count).
FROM chef AS planner
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder

ARG TARGETARCH

# SOURCE_DATE_EPOCH is declared before the dependency build: the `cc` crate (behind ring, aws-lc-sys and
# psm) reruns its build script when it changes, so setting it only for the last step would rebuild those
# crates and everything above them, half the dependencies. CI passes none, so it stays empty and this layer
# stays cached.
#
# Empty must mean UNSET, not "": zig (the cross C compiler, via cargo-zigbuild) rejects an empty
# value outright ("environment variable 'SOURCE_DATE_EPOCH' ('') must be a non-negative decimal
# integer"). An ARG is still exported to every RUN, empty or not, so each cargo step below unsets
# it first when it is empty; there is deliberately no ENV for it.
#
# Each cargo step also raises its open-file soft limit to the hard limit. zig compiles musl's
# libc.a on first use with one clang process per source file in parallel, which overruns the
# common 1024 default ("sub-compilation of musl libc.a failed ... ProcessFdQuotaExceeded").
# Raising soft to hard needs no privilege. `ulimit -H` is not POSIX (hence the SC3045 ignores),
# but the alpine builder's /bin/sh is busybox ash, which has it.
ARG SOURCE_DATE_EPOCH=""

# The Cargo profile the image is compiled with: `prod` (Cargo.toml: release plus fat LTO, one
# codegen unit, stripped symbols), so an image runs the most optimised build cargo can make.
# `--build-arg CARGO_PROFILE=release` gives a quicker local image with the same code.
ARG CARGO_PROFILE=prod

# The dependencies of the whole workspace (no `-p`, as the build below asks for none, so cargo
# resolves the same features and reuses every one of them), compiled into a layer of their own.
COPY --from=planner /app/recipe.json recipe.json
# hadolint ignore=SC3045
RUN [ -n "${SOURCE_DATE_EPOCH}" ] || unset SOURCE_DATE_EPOCH; \
  ulimit -n "$(ulimit -Hn)"; \
  case "$TARGETARCH" in \
    "amd64") echo x86_64-unknown-linux-musl > /rust-target ;; \
    "arm64") echo aarch64-unknown-linux-musl > /rust-target ;; \
    *) echo "Unsupported TARGETARCH: $TARGETARCH"; exit 1 ;; \
  esac; \
  cargo chef cook --profile "${CARGO_PROFILE}" --locked --zigbuild --target "$(cat /rust-target)" --recipe-path recipe.json

COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY crates ./crates

# Build stamp, for whoever has to answer "which build is this?" from a running pod. The context
# carries no `.git`, so it arrives as a build arg; unset, it is empty rather than guessed.
ARG GIT_SHA=""
ENV GIT_SHA=${GIT_SHA}

# hadolint ignore=SC3045
RUN [ -n "${SOURCE_DATE_EPOCH}" ] || unset SOURCE_DATE_EPOCH; \
  ulimit -n "$(ulimit -Hn)"; \
  cargo auditable zigbuild --profile "${CARGO_PROFILE}" --locked --target "$(cat /rust-target)" -p adam-gateway --bins; \
  mkdir -p /app/bin \
  && cp "./target/$(cat /rust-target)/${CARGO_PROFILE}/adam-gateway" /app/bin/

# `static`, not `base`: the binary is fully static (musl, rustls), so it needs no libc in the image.
FROM gcr.io/distroless/static-debian12:nonroot AS runtime

LABEL org.opencontainers.image.description="adam-gateway: the model gateway"

# The IMAGE's identity, which did not exist when the binary was compiled. Not the digest -- a
# digest cannot be baked into the artifact it identifies; IMAGE_TAG carries the immutable
# `:sha-<commit>` tag, which resolves to exactly one digest.
ARG IMAGE_BUILD_SHA=""
ARG IMAGE_TAG=""
ARG IMAGE_BUILD_TIME=""
ENV IMAGE_BUILD_SHA=${IMAGE_BUILD_SHA} \
    IMAGE_TAG=${IMAGE_TAG} \
    IMAGE_BUILD_TIME=${IMAGE_BUILD_TIME}

WORKDIR /app

COPY --from=builder /app/bin/adam-gateway /usr/local/bin/adam-gateway

# The gateway listens on 3010 (`PORT`). No HEALTHCHECK: distroless has no shell or curl to run one, and
# Kubernetes ignores it anyway. The chart probes `GET /healthz` and `GET /readyz`.
EXPOSE 3010

USER 65532:65532

ENTRYPOINT ["adam-gateway"]
