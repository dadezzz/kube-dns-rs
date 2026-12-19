FROM git.zarantonello.dev/infra/ci-rust:v2026.12.18.1@sha256:9e7a2a62d29d64e0102cab259ca622f27dee58d237018e54d09e485aa4ef6bfe AS builder

WORKDIR /srv

COPY . .
ENV RUSTFLAGS="-C target-cpu=x86-64-v3"
RUN --mount=type=cache,sharing=locked,target=/usr/local/cargo/registry cargo build --release

# Final image.
FROM scratch

COPY --from=builder /srv/target/release/kube-dns-rs /usr/local/bin/kube-dns-rs

ENTRYPOINT ["/usr/local/bin/kube-dns-rs"]
