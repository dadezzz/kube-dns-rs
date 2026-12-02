FROM git.zarantonello.dev/infra/ci-rust:v2026.12.01.1@sha256:ac0565d1f908d13a4d982ac495eeeadd4fd1a23be12d1f510ad351a8ca8d208a AS builder

WORKDIR /srv

COPY . .
ENV RUSTFLAGS="-C target-cpu=x86-64-v3"
RUN --mount=type=cache,sharing=locked,target=/usr/local/cargo/registry cargo build --release

# Final image.
FROM scratch

COPY --from=builder /srv/target/release/kube-dns-rs /usr/local/bin/kube-dns-rs

ENTRYPOINT ["/usr/local/bin/kube-dns-rs"]
