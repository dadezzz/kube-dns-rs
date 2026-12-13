FROM git.zarantonello.dev/infra/ci-rust:v2026.12.12.1@sha256:8064769e42749b082d0363fd53201bbc4a81465563e2679e583a45878e5f3295 AS builder

WORKDIR /srv

COPY . .
ENV RUSTFLAGS="-C target-cpu=x86-64-v3"
RUN --mount=type=cache,sharing=locked,target=/usr/local/cargo/registry cargo build --release

# Final image.
FROM scratch

COPY --from=builder /srv/target/release/kube-dns-rs /usr/local/bin/kube-dns-rs

ENTRYPOINT ["/usr/local/bin/kube-dns-rs"]
