FROM git.zarantonello.dev/infra/ci-rust:v2026.12.02.1@sha256:604063cd4adb0ce2697cd952d72330e4620e7aa3dfc4b06deb1dd940c6b45d3c AS builder

WORKDIR /srv

COPY . .
ENV RUSTFLAGS="-C target-cpu=x86-64-v3"
RUN --mount=type=cache,sharing=locked,target=/usr/local/cargo/registry cargo build --release

# Final image.
FROM scratch

COPY --from=builder /srv/target/release/kube-dns-rs /usr/local/bin/kube-dns-rs

ENTRYPOINT ["/usr/local/bin/kube-dns-rs"]
