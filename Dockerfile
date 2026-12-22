FROM git.zarantonello.dev/infra/ci-rust:v2026.12.21.1@sha256:af076b5f64d74b0551e825428970b8f1549e6d8b7e558faa48a455669bcceb50 AS builder

WORKDIR /srv

COPY . .
ENV RUSTFLAGS="-C target-cpu=x86-64-v3"
RUN --mount=type=cache,sharing=locked,target=/usr/local/cargo/registry cargo build --release

# Final image.
FROM scratch

COPY --from=builder /srv/target/release/kube-dns-rs /usr/local/bin/kube-dns-rs

ENTRYPOINT ["/usr/local/bin/kube-dns-rs"]
