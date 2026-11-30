# AGENTS.md

Guidance for AI coding agents working in this repository. Read this before
making changes.

## Project overview

`kube-dns-rs` is a Kubernetes-aware DNS server written in Rust. It runs as a
container inside a Kubernetes cluster and answers DNS queries from three
sources, in precedence order:

1. `DnsRecord` custom resources (arbitrary A/AAAA/CNAME records) —
   `src/kubernetes/crd/`
2. Block/allow lists (blocked names → NXDOMAIN) — `src/blocker/`
3. Recursive resolution upstream over DoT (Quad9, Cloudflare) — `src/resolver/`

Plus one zone handler for the cluster domain that derives records from
Kubernetes `Service`/`EndpointSlice` objects — `src/kubernetes/svc/`.

Two binaries in `Cargo.toml`: `kube-dns-rs` (the server) and `crdgen`
(regenerates the `DnsRecord` CRD YAML from the Rust type).

## Architecture

The entry point is `src/bin/kube-dns-rs.rs`. The flow:

1. Parse CLI args (`src/args.rs`, `--config`, default
   `/etc/kube-dns-rs/config.yaml`).
2. Load YAML settings (`src/settings.rs`): blocker list URLs,
   `kubernetes.cluster_domain`, TCP/UDP listeners.
3. Build a kube client (`src/init.rs`) and a hickory `Catalog`.
4. Download block/allow lists **synchronously** before binding listeners (so
   blocking is active from the first query).
5. Register zone handlers: root zone gets `KubernetesCrdZoneHandler` →
   `BlockerZoneHandler` → `ResolverZoneHandler`; the cluster domain gets
   `KubernetesSvcZoneHandler`. Two internal catalogs are used for CNAME
   chasing:
   - `k8s_crd_catalog` (handed to `KubernetesCrdZoneHandler`): root zone gets
     `BlockerZoneHandler` → `ResolverZoneHandler`, cluster domain gets
     `KubernetesSvcZoneHandler`. It intentionally does **not** contain the CRD
     handler: CRD→CRD CNAME chains are followed through the CRD context with the
     per-client filter applied to every name, so there is no self-recursion and
     no per-client CRD leakage through a CNAME. Every non-CRD handler/zone added
     to the server catalog must be added here too if it should be reachable as a
     CRD CNAME target.
   - `k8s_svc_catalog` (handed to `KubernetesSvcZoneHandler`): root zone gets
     `BlockerZoneHandler` → `ResolverZoneHandler`. It intentionally does **not**
     contain the SVC or CRD handlers: in-zone CNAME chains are followed through
     the SVC context, so this catalog is only for targets leaving the cluster
     domain.
6. Bind UDP + TCP sockets (port 1053 by default), then run refresher/watcher
   tasks in a `tokio::select!` until `ctrl-c`, then shut down gracefully.

### Shared context pattern

Each feature keeps live state in a `*Context` struct (`#[derive(Default)]`,
plain `HashMap`/`Trie` fields), wrapped in `Arc<RwLock<...>>`, owned by its
handler and mutated by a watcher/refresher task (which the binary drives to
completion before/can run alongside the server):

- `BlockerContext` — `HashMap<url, Trie<ListType>>`, refreshed by
  `BlockerRefresher` every 48h.
- `KubernetesCrdContext` — `HashMap<k8s-ref, DnsRecord>` + a rebuilt
  `Trie<Vec<DnsRecordData>>` index; `KubernetesCrdWatcher` syncs it.
- `KubernetesSvcContext` — raw maps keyed by Kubernetes UID
  (`services: HashMap<uid, IndexableService>`,
  `endpoints: HashMap<uid, IndexableEndpointSlice>`) plus a materialized
  `by_name` index (`HashMap<LowerName, HashMap<RecordType, Vec<RData>>>`); the
  watcher rebuilds the index from the raw maps. EndpointSlices attach to a
  Service by the `ownerReferences` Service UID. `KubernetesSvcWatcher` runs two
  watcher tasks (Services + EndpointSlices) sharing one context.

Zone handlers implement hickory's `ZoneHandler` trait (see any `handler.rs`).
Shared record-set/aggregation helpers live in `src/utils/mod.rs`
(`TTL`, `new_record_set`, `continue_with_recordsets`, `cname_target`,
`cname_lookup`, `add_record_sets`, `records_to_lookup`,
`follow_cname_chain`, `follow_external`, `single_query`, `merge_lookups`,
`name_to_path`, `append_labels`). Domain matching uses the generic prefix trie
in `src/utils/trie.rs`.

## Conventions & gotchas

- **Language**: Rust 2024 edition with the dependencies in `Cargo.toml`. crates
  named like `hickory-server`, `hickory-resolver`, `kube`, `tokio`, `schemars`
  are forks/vendored variants published by Zarantonello (see the Cargo.lock). Do
  not "standardize" imports or APIs to upstream Rust crates — the project
  intentionally uses these.
- **Config**: YAML via `config` crate; structs must derive `Deserialize` (see
  `src/settings.rs`). Keep `examples/config.yaml` and
  `examples/kubernetes/configmap.yaml` config-data in sync with any schema
  change. `kubernetes.dns_service` identifies the Service that fronts this DNS
  server (used as the SOA MNAME).
- **CRDs**: the `DnsRecordCrd` type (`src/kubernetes/crd/mod.rs`) is the single
  source of truth; regenerate with
  `cargo run --bin crdgen > examples/crds/dnsrecord.yaml` after changing it.
- **Behavioral rules to preserve**:
  - Block lists are fetched synchronously at startup, before listeners bind.
  - Allow lists take priority over block lists (tie-break in
    `BlockerContext::lookup`).
  - Blocked names → `NXDOMAIN` (`break_with_nxdomain`); unknown CRD names →
    `Skip` (fall through to resolver); known-but-wrong-type → `Empty`.
  - A CRD `CNAME` is followed by the CRD handler itself: CRD→CRD targets are
    resolved directly through the context (multi-level), other targets through
    the internal catalog (blocker/resolver/SVC), and the `CNAME` RRs are
    returned in the answer section together with the terminal records (TTL
    30s). Loops return `SERVFAIL`; a blocked/missing target propagates its error
    (so the whole name becomes `NXDOMAIN`/empty `NOERROR` without the `CNAME`).
    The `clients:` net filter applies to every CRD name in the chain; a
    restricted target falls through to the blocker/resolver. Targets must be
    FQDNs to match the catalog zones. A `DnsRecord` cannot mix a `CNAME` with
    other data (`KubernetesCrdError::MultipleCNAMEs`).
  - Don't hold a `*Context` read guard across an `.await` in a handler: tokio's
    `RwLock` is fair, so a pending watcher write blocks all later readers.
  - Headless services resolve from ready, non-terminating EndpointSlice
    endpoints; task referencing a k8s name is resolved via
    `<endpoint>.<svc>.<ns>.svc`. An existing headless service with no ready
    endpoints is NODATA, not NXDOMAIN.
  - `ExternalName` services produce a `CNAME`; the SVC handler follows the
    chain (in-zone through the context, out-of-zone through `k8s_svc_catalog`)
    and returns the terminal records with the CNAME, because musl libc clients
    don't chase CNAMEs themselves. Loops return `SERVFAIL`. Named ports produce
    `SRV` records with A/AAAA additionals.
  - The SVC watcher only rebuilds the name index on `Apply`/`Delete` and
    `InitDone`; `InitApply` only stores raw entries (initial list is indexed
    once at `InitDone`). Each task clears only its own raw map on `Init`.
    Services and EndpointSlices are keyed/removed by UID, so a delete/recreate
    with the same name cannot inherit stale records.
  - The cluster-domain `SOA` is served by the SVC handler at the apex; its
    MNAME is `<name>.<namespace>.svc.<cluster_domain>` from
    `kubernetes.dns_service`.
  - Refresher/watcher `run()` methods keep the process alive when there are no
    tasks (spawn a pending task) — don't remove that.
- **Lifecycle**: tasks live in `JoinSet`s and are aborted on `Drop`; the binary
  calls `server.shutdown_gracefully()` on ctrl-c.

## Testing

Run:

```sh
cargo build          # or cargo build --release
cargo run --bin crdgen   # regenerate CRD YAML
```

There are no Rust unit tests; validation happens through the CI checks in
`.forgejo/workflows/` (format, yamllint, prettier, commitizen, build) and by
running the server against a real cluster (see `examples/kubernetes` for RBAC
and deployment).

## CI / release

- Forgejo workflows in `.forgejo/workflows/`.
- Commits must be Conventional Commits (enforced by `check-commitizen` on PR
  titles).
- Releases: `semantic-release` + `forgejo-release` plugin, `.releaserc.json` on
  `main`; building/pushing the container image is triggered by `v*` tags
  (`build.yaml`).
- Dependency updates are automated (Renovate, `.renovaterc.jsonc`); routine
  dependency bumps typically don't need feature-adjacent changes.
