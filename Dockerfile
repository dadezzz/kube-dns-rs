FROM git.zarantonello.dev/infra/ci-rust:v2026.12.13.1@sha256:4a142116ae61c6e728245c3e251801cee5fef4741cd744927bc4dc3efa71a2dd AS builder

WORKDIR /srv

COPY . .
ENV RUSTFLAGS="-C target-cpu=x86-64-v3"
RUN --mount=type=cache,sharing=locked,target=/usr/local/cargo/registry cargo build --release

# Final image.
FROM scratch

COPY --from=builder /srv/target/release/kube-dns-rs /usr/local/bin/kube-dns-rs

ENTRYPOINT ["/usr/local/bin/kube-dns-rs"]
