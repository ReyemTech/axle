# Docker Hub images via mirror.gcr.io: anonymous Docker Hub pulls from CI hit 429s.
FROM mirror.gcr.io/library/rust:1.100-bookworm@sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85 AS builder
# aws-lc-rs (via rustls) builds from source and needs a C toolchain and cmake on some targets.
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake clang \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src

# Dependency layer: build against stub sources so it is cached until the manifests change.
COPY Cargo.toml Cargo.lock build.rs ./
# The workspace's thin `axl` member: cargo loads every member's manifest.
COPY crates/axl/Cargo.toml crates/axl/Cargo.toml
RUN mkdir -p src migrations \
    && echo 'fn main() {}' > src/main.rs \
    && touch src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src target/release/deps/axl* target/release/.fingerprint/axl* target/release/axl*

COPY migrations ./migrations
COPY src ./src
COPY templates ./templates
COPY static ./static
# COPY keeps old mtimes; make cargo see the real sources as newer than the stubs.
RUN touch src/main.rs src/lib.rs \
    && cargo build --release --locked \
    && install -D target/release/axl /out/usr/local/bin/axl \
    && mkdir -p /out/data

# PR smoke runs the compiled binary in Ubuntu 24.04, whose glibc ABI supports the test binary.
# The full production image below validates the pinned Debian 12 distroless runtime on queue/main/nightly.
FROM mirror.gcr.io/library/ubuntu:24.04@sha256:168a88cc61bdd95c8f871e3903d4e0a525e340c2b28a70dadd6d1503ecc7c391 AS smoke
RUN mkdir -p /data && chown 65532:65532 /data
COPY --chown=65532:65532 target/debug/axl /usr/local/bin/axl
VOLUME /data
EXPOSE 7420
USER 65532:65532
ENTRYPOINT ["axl"]
CMD ["serve", "--bind", "0.0.0.0:7420"]

FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
COPY --from=builder /out/usr/local/bin/axl /usr/local/bin/axl
COPY --from=builder --chown=65532:65532 /out/data /data
VOLUME /data
EXPOSE 7420
USER nonroot
ENTRYPOINT ["axl"]
CMD ["serve", "--bind", "0.0.0.0:7420"]
