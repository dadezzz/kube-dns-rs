FROM git.zarantonello.dev/infra/ci-rust:v2026.12.30.2@sha256:a07a1b9e6e41d82e9a2c1dd0ab24d781af2b394783aeb59b7fb67153d90e50e4 AS builder

WORKDIR /srv

COPY . .
ENV RUSTFLAGS="-C target-cpu=x86-64-v3"
RUN --mount=type=cache,sharing=locked,target=/usr/local/cargo/registry cargo build --release

# Final image.
FROM scratch

COPY --from=builder /srv/target/release/kube-dns-rs /usr/local/bin/kube-dns-rs

ENTRYPOINT ["/usr/local/bin/kube-dns-rs"]
