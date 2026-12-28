# Ourios Helm chart

Deploys [Ourios](https://github.com/jensholdgaard/ourios) — a log storage and
query backend on Apache Parquet, a Drain-derived template miner, and Apache
DataFusion — backed by **S3-compatible object storage** (RFC 0019).

"S3" here means the S3 API, **not AWS specifically**: the store works with AWS
S3 and any S3-compatible provider — MinIO, Cloudflare R2, Ceph/RADOS Gateway,
Google Cloud Storage via its S3 interop endpoint, and so on. Point `storage.s3.endpoint` at a non-AWS provider (see
[Credentials](#credentials)).

Ourios is one binary (`ourios-server`) running three roles. This chart deploys
them as three workloads sharing a data + audit store on object storage:

- **receiver** — OTLP log ingest, a **StatefulSet** with a per-replica
  write-ahead-log PVC;
- **querier** — the logs-DSL query API, a stateless **Deployment** that scales
  independently and reads the store (no PVC);
- **compactor** — the always-on background compactor, a singleton
  **Deployment**.

## Topology

![Ourios Helm chart topology](https://raw.githubusercontent.com/jensholdgaard/ourios/5a5b1ed398f60ee23117d4f4032f564691a7a1a7/deploy/helm/ourios/docs/topology.png)

Text fallback (for `helm show readme` in a terminal):

```
            OTLP                         query
              │                            │
   ┌──────────▼──────────┐     ┌───────────▼───────────┐
   │ receiver StatefulSet │     │  querier Deployment    │
   │  4317/gRPC 4318/HTTP │     │      4319/HTTP         │
   │  WAL PVC per replica │     │  stateless (N replicas)│
   └──────────┬──────────┘     └───────────┬───────────┘
              │  Parquet write              │  read
              └──────────────┬──────────────┘
                             ▼
                   ┌───────────────────┐        ┌──────────────────────┐
                   │  object store     │◀───────│ compactor Deployment  │
                   │  (S3 API)         │ sweep  │     (1 replica)       │
                   │ (data/audit/man.) │        │                      │
                   └───────────────────┘        └──────────────────────┘
```

Only the data/audit/manifest live on object storage. The **WAL is always a
local durable PVC, never object storage**: a batch is acknowledged only after
it is fsynced to the WAL. Object storage becomes the source of truth for those
records once the Parquet writer has checkpointed them there (RFC 0008).

Diagram source: `docs/topology.py` in the repo checkout (regeneration
instructions in its docstring). The image URL above is pinned to the
commit that last regenerated the PNG — re-pin it when regenerating.

## Install

**S3 backend on AWS (production):**

```sh
helm install ourios deploy/helm/ourios \
  --set image.tag=<release> \
  --set storage.backend=s3 \
  --set storage.s3.bucket=my-ourios-bucket \
  --set storage.s3.region=us-east-1 \
  --set storage.s3.existingSecret=ourios-s3   # OR use IRSA (see below)
```

**S3-compatible backend (MinIO / R2 / Ceph / … — production):** the
same, plus `storage.s3.endpoint`:

```sh
helm install ourios deploy/helm/ourios \
  --set image.tag=<release> \
  --set storage.backend=s3 \
  --set storage.s3.bucket=my-ourios-bucket \
  --set storage.s3.endpoint=https://<provider-s3-endpoint> \
  --set storage.s3.region=auto \
  --set storage.s3.existingSecret=ourios-s3
```

The chart **fails to render** an `s3` backend with no `storage.s3.bucket`, so a
broken store can never install.

**Local backend (the default — single-node / dev only):**

```sh
helm install ourios deploy/helm/ourios        # storage.backend=local
```

`local` provisions one shared `ReadWriteOnce` PVC mounted by all three
workloads. That is coherent **only on a single node** (the pods must
co-schedule) **or with a `ReadWriteMany` StorageClass** — on a typical
multi-node RWO cluster some workloads will stay `Pending`. It is intended for
kick-the-tires / dev; **use `s3` in production**, where the workloads share the
store over object storage and scale independently.

Verify:

```sh
helm test ourios
```

> The image tag defaults to the chart's `appVersion`, the release the chart
> was published alongside, so a pinned chart version deploys a fixed image.
> Set `image.tag` to deploy another release, or a variant such as
> `<version>-static`.

> **Warning: a default install runs unauthenticated and over plaintext.**
> Authentication and listener TLS are opt-in, so with no `auth` values the
> install runs in RFC 0026 **open mode**: any client that can reach the
> receiver or querier Services can write or read any tenant. The install
> notes repeat this warning. Turn them on as described in
> [Authentication and TLS](#authentication-and-tls), or keep both Services
> inside a trusted network boundary.

## Authentication and TLS

The chart renders the server's `auth` section (static tokens, OIDC, OpenFGA),
the listener TLS blocks and the MCP switch into the receiver and querier
config files. The compactor binds no listener and gets none of it. The
server-side behaviour is documented in
[the authentication guide](https://github.com/jensholdgaard/ourios/blob/main/docs/guides/authentication.md).

**Secrets only through Secret references.** The chart never takes a secret
value. Each token names an existing Secret and key; the chart injects it as
an env var with `secretKeyRef` and the config file holds only the
`${env:…}` reference (the server refuses an inline token). TLS material is
mounted read-only from existing Secrets. The token and OpenFGA Secret names
and keys appear only in the Pod spec, never in the rendered ConfigMap, and
no secret value appears anywhere in the chart's output; the chart renders no
Secret object. The ConfigMap does hold the TLS file paths, which include the
client CA's key name (`client_ca_file: /etc/ourios-tls/<listener>-client-ca/<key>`):
that path is not secret.
Rotating a token Secret needs `kubectl rollout restart` of the receiver and
querier, and of the compactor too when `auth.openfga.visibility` binds an
object (the compactor then carries the auth section and the token env);
rotated TLS Secrets are picked up in place when
`reloadIntervalSecs` is set.

Static tokens and OIDC (either or both):

```yaml
auth:
  tokens:
    - name: edge-collector          # audit/metric label, never secret
      tenants: [checkout, payments] # or ["*"]
      secretKeyRef:
        name: ourios-tokens         # kubectl create secret generic ourios-tokens \
        key: edge-collector         #   --from-literal=edge-collector=<token>
  oidc:
    enabled: true
    issuer: https://dex.example.com
    audience: ourios
    tenantClaim: groups             # optional once openfga binds the tenants
```

OpenFGA binds the tenants of whatever tokens or OIDC authenticate, so it
needs one of them.

```yaml
auth:
  openfga:
    enabled: true
    apiUrl: http://openfga.openfga.svc:8080
    storeId: 01M07RYMXRDW4ND5M7XQV04W8R
    authorizationModelId: ""        # empty = the store's latest model
    apiToken:
      secretKeyRef: {name: openfga-token, key: token}
```

Layer-2 visibility inside a tenant (RFC 0047, RFC 0048) goes under
`auth.openfga.visibility`. The object column, `selfPrincipalColumn` and
any identity columns you list must be promoted attributes (see
[Configuration](#configuration)); the server checks this at startup.
`contentColumns` names the fields masked from a metadata-only reader and
needs no promotion (`body` is one). A custom `contentColumns` list
**replaces** the default (`body` plus the GenAI message, instruction and
tool-call attributes), so it must keep every field you still want masked,
`body` included. Binding a `conversation` object turns on the graph emitter on the
receiver and the compactor. The compactor's config then carries the same
`auth` section and token env, so the `graph` verbs run from its pod:

```yaml
storage:
  promotedAttributes:
    log: [gen_ai.conversation.id, user.hash]
auth:
  openfga:
    visibility:
      objects:
        - type: conversation
          column: attr.gen_ai.conversation.id
      selfPrincipalColumn: attr.user.hash   # optional
      listTimeoutMs: 2000                   # must stay below serverListObjectsDeadlineMs
```

```sh
kubectl exec deploy/<fullname>-compactor -- \
  /usr/local/bin/ourios-server --config /etc/ourios/config.yaml graph backfill --tenant <tenant>
```

Listener TLS, per listener, from a `kubernetes.io/tls` Secret (`tls.crt`,
`tls.key`; cert-manager issues these). A client CA turns on mTLS:

```yaml
receiver:
  tls:
    grpc:                           # OTLP/gRPC :4317
      existingSecret: ourios-receiver-tls
      clientCA:
        existingSecret: ourios-client-ca
        key: ca.crt
      reloadIntervalSecs: 300
    http:                           # OTLP/HTTP :4318
      existingSecret: ourios-receiver-tls
querier:
  mcp:
    enabled: true                   # /mcp on :4319, behind the same auth
  tls:
    http:                           # query API and /mcp :4319
      existingSecret: ourios-querier-tls
```

Each Secret mounts at `/etc/ourios-tls/<listener>/` (client CAs at
`/etc/ourios-tls/<listener>-client-ca/`), without `subPath`, so the
kubelet refreshes the files when the Secret changes.

With auth on, `helm test` only checks that the querier port accepts a
connection, because an anonymous query is refused by design. The TCP
probes keep working with TLS and mTLS.

The default stays open mode so that existing installs upgrade without
change. Outbound HTTPS from the server (the OIDC issuer, an `https://`
OpenFGA URL) is verified against the public web PKI roots, so an issuer
behind a private CA cannot be reached.

## Configuration

The chart renders an RFC 0020 **configuration file** — a per-role key in a
`ConfigMap` — and mounts it into each workload at `/etc/ourios/config.yaml`,
passing `--config` to the binary. The file is the authoritative source of
Ourios's data-plane configuration (storage, roles, compaction); the `values.yaml`
settings map onto it. Object-store credentials are **not** written into the file
— they appear as `${env:OURIOS_S3_*}` references resolved from the `Secret` via
`envFrom` (see [Credentials](#credentials)). The self-telemetry `OTEL_*` settings
and the AWS SDK region stay plain environment variables — those are read by their
own SDKs, never modelled in the config (RFC 0020 §3.8). A `checksum/config` pod
annotation rolls the workloads when the rendered config changes.

`storage.promotedAttributes` lists the attributes that get their own Parquet
columns (RFC 0022), so a query filtering on them prunes row groups. It is
rendered into every role's config, because the receiver, compactor and
querier must agree on the set. An entry is a bare key (string class) or
`{key, type}` with `type` `string`, `i64` or `f64` (RFC 0042):

```yaml
storage:
  promotedAttributes:
    resource: [k8s.namespace.name]
    log:
      - gen_ai.conversation.id
      - key: http.response.status_code
        type: i64
```

## Self-telemetry

Ourios is a telemetry backend, so it is instrumented as one.
`otel.exporterEndpoint` carries **three** signals, not just metrics:

| Signal | What it carries |
|---|---|
| Metrics | the per-subsystem meters — miner counters, ingest/query latency, pruning — plus the process metrics below |
| Logs | Ourios's own structured logs, bridged to OTLP |
| Traces | request-scoped spans on ingest, query, `/mcp` and sweep (RFC 0038), continuing an inbound caller's trace (RFC 0039), with a DataFusion operator span tree under a query (RFC 0040) |

The metrics include the upstream OpenTelemetry
[process metrics](https://opentelemetry.io/docs/specs/semconv/system/process-metrics/),
under their upstream names and read when the SDK collects. Every signal's resource
carries `process.pid` and `process.creation.time` beside `service.name`, so
replicas and restarts stay apart:

| Metric | Instrument | Unit |
|---|---|---|
| `process.memory.usage` | UpDownCounter | `By` (resident set size) |
| `process.cpu.time` | Counter, by `cpu.mode` (`user`, `system`) | `s` |
| `process.thread.count` | UpDownCounter | `{thread}` |
| `process.unix.file_descriptor.count` | UpDownCounter | `{file_descriptor}` |
| `process.uptime` | Gauge | `s` |

`process.memory.usage` is the signal to alert on before the kernel's OOM
killer acts: compare it with the pod's memory limit, which is deployment
configuration rather than a process metric. CPU utilisation is not emitted;
derive it from the rate of `process.cpu.time`, as the OTel CPU guidance
recommends. All five come from `/proc/self` on Linux; on macOS only the
descriptor count and the uptime are emitted. A Collector's `hostmetrics`
receiver (`process` scraper) can report the same process from outside instead.

The endpoint is the **only** OTel knob the chart models — it is deployment
topology, which the chart owns. Everything about how the SDK *behaves* is the
OpenTelemetry SDK's own env-var contract, which its users already know, so the
chart passes it through verbatim in `extraEnv` (globally and per role) instead
of wrapping it in chart-specific keys. The authoritative lists:

- [General SDK configuration](https://opentelemetry.io/docs/specs/otel/configuration/sdk-environment-variables/)
  — `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_SERVICE_NAME`, `OTEL_TRACES_SAMPLER`,
  `OTEL_{TRACES,METRICS,LOGS}_EXPORTER`, `OTEL_METRIC_EXPORT_INTERVAL`,
  `OTEL_SDK_DISABLED`, …
- [OTLP exporter configuration](https://opentelemetry.io/docs/specs/otel/protocol/exporter/)
  — `OTEL_EXPORTER_OTLP_PROTOCOL`, per-signal `_ENDPOINT` overrides,
  `_HEADERS`, `_TIMEOUT`, `_COMPRESSION`, …

The transport is `grpc` unless `OTEL_EXPORTER_OTLP_PROTOCOL` (or a per-signal
`OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_PROTOCOL`, which wins) is
`http/protobuf`. Ourios keeps gRPC as its default where the OTLP spec defaults
to `http/protobuf`, so existing deployments pointed at a `:4317` endpoint keep
working. `http/json` and unknown values are not supported: the signal falls
back to gRPC, and start-up logs one `ourios.server.telemetry.protocol_unsupported`
warning per affected signal naming the requested value
(`ourios.server.telemetry.requested_protocol`) and the exporter actually built
(`otel.component.type`, e.g. `otlp_grpc_log_exporter`). Over
`http/protobuf`, `otel.exporterEndpoint` is the base URL (e.g.
`http://collector:4318`) and the SDK appends `/v1/traces`, `/v1/metrics` and
`/v1/logs`; TLS verifies against the system CA store.

Two things worth setting deliberately before running this in anger:

- **Sampling.** The SDK default is `parentbased_always_on`, so *every* request
  is traced. Spans are request-scoped and never per log record, so the volume
  tracks request rate rather than ingest rate — but a receiver taking large
  OTLP batches at a high rate will still produce a lot. Trim it in `extraEnv`:

  ```yaml
  extraEnv:
    - name: OTEL_TRACES_SAMPLER
      value: parentbased_traceidratio
    - name: OTEL_TRACES_SAMPLER_ARG
      value: "0.01"
  ```

  Because it is *parent*-based, a caller that already sampled its trace still
  gets its Ourios spans — RFC 0039 keeps the caller's decision authoritative.
- **Don't self-export directly.** Pointing `exporterEndpoint` at this same
  release's receiver is a feedback loop: ingesting a batch emits logs and spans
  about ingesting it, which are then ingested. Dogfooding is supported and
  intended — route it through a Collector, and drop or sample Ourios's own
  telemetry there.

Each role also takes its own `extraEnv`, appended after the global one —
Kubernetes resolves a duplicate name to the last entry, so the receiver and
querier can carry *different* values for the same variable:

```yaml
receiver:
  extraEnv:
    - name: OTEL_RESOURCE_ATTRIBUTES
      value: deployment.environment.name=production,service.namespace=ingest
querier:
  extraEnv:
    - name: OTEL_RESOURCE_ATTRIBUTES
      value: deployment.environment.name=production,service.namespace=query
```

## Credentials

Credentials are **never** chart config as plaintext, and never written into the
mounted config file — the file references them as `${env:…}` (RFC 0020 §3.5) and
they are injected as environment variables at startup. Static credentials use the
**S3-named** keys Ourios reads (`OURIOS_S3_*`, RFC 0019 §3.4) — not AWS-specific;
they work against AWS S3 and every S3-compatible provider (MinIO, R2,
Ceph, …). Supply exactly one of:

1. **`storage.s3.existingSecret`** — the name of a `Secret` holding
   `OURIOS_S3_ACCESS_KEY_ID` and `OURIOS_S3_SECRET_ACCESS_KEY` (and optionally
   `OURIOS_S3_SESSION_TOKEN`). Injected via `envFrom`. Works for AWS S3 **and any
   S3-compatible provider**. Create it yourself:

   ```sh
   kubectl create secret generic ourios-s3 \
     --from-literal=OURIOS_S3_ACCESS_KEY_ID=... \
     --from-literal=OURIOS_S3_SECRET_ACCESS_KEY=...
   ```

2. **IRSA** (AWS EKS only) — leave `storage.s3.existingSecret` empty and set the
   role ARN on the service account (this path uses the AWS credential chain):

   ```sh
   --set serviceAccount.annotations."eks\.amazonaws\.com/role-arn"=arn:aws:iam::<acct>:role/<role>
   ```

   The pod assumes the role; no static keys exist anywhere. This mode is
   AWS-specific; on other providers use `storage.s3.existingSecret`. It requires
   `serviceAccount.create=true` (the default) so the chart renders the
   ServiceAccount and applies the annotation — the chart fails render if a
   role-arn is set with `serviceAccount.create=false`. To use an existing SA,
   annotate it out-of-band instead.

Setting **both** `storage.s3.existingSecret` and the IRSA `role-arn` annotation
**fails render** — the static keys would shadow the web-identity credentials, so
exactly one mode must be chosen.

For a **non-AWS provider**, also set `storage.s3.endpoint` to its S3 endpoint URL
(e.g. `http://minio:9000`, a Cloudflare R2 endpoint, …) and
`storage.s3.region` to the provider's region (or a placeholder like `us-east-1`
if it has none).

## Per-role IAM (least privilege)

A single credential shared by all three workloads holds the union of their
privileges — a compromised querier could then delete data it never needed to
touch. The roles' object-store needs are strictly narrower, and they split
cleanly:

| Role      | S3 actions (keys under `storage.s3.prefix`)                                                                 | Holds delete? |
| --------- | ----------------------------------------------------------------------------------------------------------- | ------------- |
| querier   | `GetObject` on `data/*`, `audit/*`; `ListBucket` for `data/*`, `audit/*` (see cache note)                    | no            |
| receiver  | `PutObject` on `data/*`, `audit/*`, `miner/*`; `GetObject` on `miner/*`; `ListBucket` for `miner/*`; for a bootstrap only, `ListBucket` and reads on `data/` and `audit/` (see below); with the replicated WAL, `GetObject` and `PutObject` on `wal/*` and `DeleteObject` on `wal/log_ids.json` only (see below) | `wal/log_ids.json` only, replicated WAL |
| compactor | `GetObject`, `PutObject`, `DeleteObject` on `data/*`, `erasure/*`, `backfill/*`; `PutObject` on `audit/*`; `ListBucket` for `data/*`, `erasure/*`, `backfill/*`; `GetObject` on `wal/replicated/cluster.json` and `ListBucket` for `wal/replicated/` only (see below) | **only one** |

Every key lives under one of six top-level prefixes, each written by one
role:

- `data/`: record files and partition manifests. The receiver writes new
  files; the compactor writes compacted files and manifests and deletes
  compacted inputs, orphans and erased rows' files.
- `audit/`: audit events. The receiver writes them, and the compactor writes
  the erasure events. The querier's template-map cache sits here too.
- `miner/`: the template-id high-water (RFC 0059). Only the receiver writes it,
  and **nothing may delete it**.
- `wal/`: the replicated WAL's records (RFC 0065), present only with
  `receiver.wal.backend: replicated`: the voting layout
  (`wal/replicated/cluster.json`), each group's formation record, checkpoint
  bundles and pointer (`wal/replicated/groups/*`, `wal/replicated/logs/*`),
  and the log-id lock `wal/log_ids.json`. The voters and the tail pool write
  them, all under the receiver's ServiceAccount.
- `erasure/` and `backfill/`: the RFC 0048 erasure markers and backfill locks.
  The compactor's sweep advances and removes them; the `graph erase` and
  `graph backfill` verbs create them, so run those with the compactor's
  credentials (`kubectl exec` into the compactor pod; `graph backfill` needs
  `auth.openfga.visibility.objects` set, see
  [Authentication and TLS](#authentication-and-tls)).

`ListBucket` is a bucket action: AWS checks it against the bucket arn, never
an object arn, so it is scoped with an `s3:prefix` condition rather than a
resource path. Without the condition it would allow listing every key in the
bucket. Object actions go on object arns, one per prefix, so no role can
write or delete outside its own prefixes. Every policy below also carries an
explicit `Deny` of `s3:DeleteObject` on `miner/*`, so the high-water stays
undeletable even if a later grant widens a delete.

The receiver *writes* data/audit objects and never deletes. Since RFC 0059
(durable template-id allocation) it also keeps one small object,
`miner/template_ids.v1.json`, so it needs:

- **always:** `GetObject` and `PutObject` on the objects `miner/*`, and
  `ListBucket` on the bucket for the prefix `miner/*`. The reservation writes
  with `If-Match` / `If-None-Match` conditional puts, which need only
  `PutObject`.
- **for a bootstrap only** (the first start against a store, and a
  quiesced re-bootstrap):
  - `ListBucket` on the bucket for the prefixes `data/*` and `audit/*`.
    **Every** first start needs it, a fresh install over an empty store
    included: listing both prefixes is how the receiver tells an empty
    store from one that already holds data.
  - `GetObject` on the objects `data/*` and `audit/*`. When the store
    already holds files (the upgrade), the receiver reads every file's
    footer once to compute the high-water.

  Grant these **before** the first start (for the upgrade, before the
  scale-to-one step). Once the high-water exists, revoking them is a
  **required** step: no later start lists or reads `data/` or `audit/`, so
  the steady-state policy below carries neither.

The policies use `<prefix>/` for `storage.s3.prefix`; with no prefix, drop
`<prefix>/` from every resource and every `s3:prefix` value. The
receiver's policy for a bootstrap:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": "s3:PutObject",
      "Resource": [
        "arn:aws:s3:::<bucket>/<prefix>/data/*",
        "arn:aws:s3:::<bucket>/<prefix>/audit/*",
        "arn:aws:s3:::<bucket>/<prefix>/miner/*"
      ]
    },
    {
      "Effect": "Allow",
      "Action": "s3:GetObject",
      "Resource": [
        "arn:aws:s3:::<bucket>/<prefix>/miner/*",
        "arn:aws:s3:::<bucket>/<prefix>/data/*",
        "arn:aws:s3:::<bucket>/<prefix>/audit/*"
      ]
    },
    {
      "Effect": "Allow",
      "Action": "s3:ListBucket",
      "Resource": "arn:aws:s3:::<bucket>",
      "Condition": {
        "StringLike": {
          "s3:prefix": ["<prefix>/miner/*", "<prefix>/data/*", "<prefix>/audit/*"]
        }
      }
    },
    {
      "Effect": "Deny",
      "Action": "s3:DeleteObject",
      "Resource": "arn:aws:s3:::<bucket>/<prefix>/miner/*"
    }
  ]
}
```

And its steady-state policy, once the high-water exists:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": "s3:PutObject",
      "Resource": [
        "arn:aws:s3:::<bucket>/<prefix>/data/*",
        "arn:aws:s3:::<bucket>/<prefix>/audit/*",
        "arn:aws:s3:::<bucket>/<prefix>/miner/*"
      ]
    },
    {
      "Effect": "Allow",
      "Action": "s3:GetObject",
      "Resource": "arn:aws:s3:::<bucket>/<prefix>/miner/*"
    },
    {
      "Effect": "Allow",
      "Action": "s3:ListBucket",
      "Resource": "arn:aws:s3:::<bucket>",
      "Condition": {
        "StringLike": {
          "s3:prefix": ["<prefix>/miner/*"]
        }
      }
    },
    {
      "Effect": "Deny",
      "Action": "s3:DeleteObject",
      "Resource": "arn:aws:s3:::<bucket>/<prefix>/miner/*"
    }
  ]
}
```

**With the replicated WAL** (`receiver.wal.backend: replicated`), grant the
receiver these as well, **before** the first start, since the voters
record the layout and their groups' formation as they form. The tail pool
runs under the same ServiceAccount, and its flusher writes the checkpoints.
Conditional puts need only `PutObject`. The listing grant is what makes
S3 answer a missing key with 404 rather than 403: a first start reads
`wal/replicated/cluster.json` and `wal/log_ids.json` before they exist. The
one delete is of the log-id lock a start created over another start's
object, and only that key:

```json
{
  "Effect": "Allow",
  "Action": ["s3:GetObject", "s3:PutObject"],
  "Resource": "arn:aws:s3:::<bucket>/<prefix>/wal/*"
},
{
  "Effect": "Allow",
  "Action": "s3:ListBucket",
  "Resource": "arn:aws:s3:::<bucket>",
  "Condition": { "StringLike": { "s3:prefix": ["<prefix>/wal/*"] } }
},
{
  "Effect": "Allow",
  "Action": "s3:DeleteObject",
  "Resource": "arn:aws:s3:::<bucket>/<prefix>/wal/log_ids.json"
}
```

**Switching an existing deployment to the replicated WAL is not an in-place
upgrade.** A store a local-WAL receiver has written holds a template-id
high-water but no `wal/log_ids.json`, and a replicated start refuses that
store rather than risk reissuing log ids (RFC 0065 §6.6);
`templateIdsAllowBootstrap` does not lift the refusal. Start a replicated
deployment on a fresh bucket or `storage.s3.prefix`.

**The upgrade to RFC 0059**, in order:

1. Grant the bootstrap policy above, including the bootstrap-only listing
   and reads.
2. Scale `receiver.replicas` to `0`, so no older receiver is running.
3. Start **one** upgraded replica with `receiver.templateIdsAllowBootstrap=true`
   (rendered as `receiver.template_ids_allow_bootstrap: true` in the config
   file the chart mounts; the chart runs the binary with `--config`, which
   reads no bare `OURIOS_TEMPLATE_IDS_ALLOW_BOOTSTRAP` env var). A store that already holds data refuses to bootstrap
   without it.
4. Wait for it to seat: it logs `ourios.receiver.template_ids.bootstrapped`
   and writes `snapshots/TEMPLATE_IDS_SEATED` under its WAL root. Then remove
   the setting, replace the bootstrap policy with the steady-state one, and
   scale out.

**How long step 3 takes.** The bootstrap runs during startup recovery,
before the receiver's listeners open, so the replica accepts no logs until
it ends. It reads one footer per data and audit file, 16 at a time, so it
takes about the store's `*.parquet` file count divided by that concurrent
read rate: with footer reads answered in 80 ms, about 200 files a second, or
a few minutes for 30,000 files. Let compaction catch up first on a store with
many small files, since every file is one more read. The replica prints its
start, its progress at least every 30 seconds, and its end on stderr whatever
the logs exporter. A SIGTERM during the scan stops it between reads with
nothing written, and the next start scans again from the beginning, so a
restart mid-scan loses the work done. The OTLP/HTTP port stays closed while
the replica scans; the receiver's startup probe (see [Probes](#probes)) gives
it an hour by default before the kubelet restarts it. Raise
`receiver.startupProbe.failureThreshold` first if the scan needs longer.

Downgrading below RFC 0059 is not supported once the high-water exists.

A denied call fails startup with an error naming the missing action
(`s3:GetObject`, `s3:ListBucket` or `s3:PutObject`). Never grant a delete on
`miner/`: the object must not be deleted (a seated receiver that finds it
gone refuses to start), and a bucket policy or object lock protecting
`miner/template_ids.v1.json` is recommended. Manifest swaps (conditional
`PutObject`) belong to the compaction path, and reclaiming compacted inputs is
the compactor's job alone; the querier only reads. With this split, a
compromised receiver can pollute but neither read nor destroy history, a
compromised querier can read but not destroy, and *nothing* except the
singleton compactor can delete data.

**Querier cache note (RFC 0033):** after a cache miss the querier attempts a
*best-effort* write-through of its template-map cache artifact (and cleanup of
the stale v1 key). Without that grant this publish simply fails —
**by contract that never fails a query** (it is a telemetry-only outcome), but
the cache never populates, so every query re-pays the audit fold. To keep the
cache warm without widening the read path, grant the querier `PutObject` +
`DeleteObject` scoped to the one cache key it writes:
`arn:aws:s3:::<bucket>/audit/tenant_id=*/template_map*` (with a
`storage.s3.prefix`, `arn:aws:s3:::<bucket>/<prefix>/audit/tenant_id=*/template_map*`;
the querier policy below includes it) — the querier still cannot touch data
objects.

Each role opts into its own ServiceAccount (falling back to the shared
`serviceAccount` otherwise), carrying its own IRSA role:

```sh
helm install ourios ./ourios \
  --set storage.backend=s3 --set storage.s3.bucket=<bucket> \
  --set receiver.serviceAccount.create=true \
  --set receiver.serviceAccount.annotations."eks\.amazonaws\.com/role-arn"=arn:aws:iam::<acct>:role/ourios-receiver \
  --set querier.serviceAccount.create=true \
  --set querier.serviceAccount.annotations."eks\.amazonaws\.com/role-arn"=arn:aws:iam::<acct>:role/ourios-querier \
  --set compactor.serviceAccount.create=true \
  --set compactor.serviceAccount.annotations."eks\.amazonaws\.com/role-arn"=arn:aws:iam::<acct>:role/ourios-compactor \
  --set serviceAccount.create=false
```

(The last flag skips the shared ServiceAccount — with all three roles on
their own accounts it would be rendered but unused.)

Because IRSA credentials come from STS, they are **short-lived and rotated
automatically** — no static key exists to leak or forget to rotate. Each IAM
role's trust policy federates to its ServiceAccount
(`system:serviceaccount:<namespace>:<fullname>-<role>` — check the
rendered name with `helm template`, since the chart's fullname collapses
to the release name when it already contains "ourios"); `eksctl create
iamserviceaccount` or the Terraform `iam-role-for-service-accounts` module wires
this in one step. The compactor's permission policy, the only one holding a
delete, scoped to the prefixes it deletes in and never `miner/`:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": ["s3:GetObject", "s3:PutObject", "s3:DeleteObject"],
      "Resource": [
        "arn:aws:s3:::<bucket>/<prefix>/data/*",
        "arn:aws:s3:::<bucket>/<prefix>/erasure/*",
        "arn:aws:s3:::<bucket>/<prefix>/backfill/*"
      ]
    },
    {
      "Effect": "Allow",
      "Action": "s3:PutObject",
      "Resource": "arn:aws:s3:::<bucket>/<prefix>/audit/*"
    },
    {
      "Effect": "Allow",
      "Action": "s3:GetObject",
      "Resource": "arn:aws:s3:::<bucket>/<prefix>/wal/replicated/cluster.json"
    },
    {
      "Effect": "Allow",
      "Action": "s3:ListBucket",
      "Resource": "arn:aws:s3:::<bucket>",
      "Condition": {
        "StringLike": {
          "s3:prefix": [
            "<prefix>/data/*",
            "<prefix>/erasure/*",
            "<prefix>/backfill/*",
            "<prefix>/wal/replicated/"
          ]
        }
      }
    },
    {
      "Effect": "Deny",
      "Action": "s3:DeleteObject",
      "Resource": "arn:aws:s3:::<bucket>/<prefix>/miner/*"
    }
  ]
}
```

Before each erasure the compactor looks for the replicated WAL's voting
layout, `wal/replicated/cluster.json` (RFC 0065 §3.8): it names the voters
`compaction.wal` proposes the erasure entries to, and without
`compaction.wal` its presence holds the erasure pending. A compactor
without `compaction.wal` finds it by listing `wal/replicated/` one level
deep, which the `ListBucket` grant allows for exactly that prefix (S3
tells a caller a key is absent only if it may list it); one with
`compaction.wal` reads it. The listing grant is needed with the local WAL too,
where the object is absent: a denied listing leaves every erasure pending.
Neither writes or deletes anything under `wal/`.

The querier's, with the optional template-map cache grant. The
`wal/replicated/` read is for the replicated backend, whose layout,
group formations and checkpoints a querier reads to find the tail (RFC
0065 §3.8); it is read-only, and a denied read fails the query.

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": "s3:GetObject",
      "Resource": [
        "arn:aws:s3:::<bucket>/<prefix>/data/*",
        "arn:aws:s3:::<bucket>/<prefix>/audit/*",
        "arn:aws:s3:::<bucket>/<prefix>/wal/replicated/*"
      ]
    },
    {
      "Effect": "Allow",
      "Action": ["s3:PutObject", "s3:DeleteObject"],
      "Resource": "arn:aws:s3:::<bucket>/<prefix>/audit/tenant_id=*/template_map*"
    },
    {
      "Effect": "Allow",
      "Action": "s3:ListBucket",
      "Resource": "arn:aws:s3:::<bucket>",
      "Condition": {
        "StringLike": {
          "s3:prefix": [
            "<prefix>/data/*",
            "<prefix>/audit/*",
            "<prefix>/wal/replicated/*"
          ]
        }
      }
    },
    {
      "Effect": "Deny",
      "Action": "s3:DeleteObject",
      "Resource": "arn:aws:s3:::<bucket>/<prefix>/miner/*"
    }
  ]
}
```

A test (RFC0059.17) parses every JSON policy in this README and fails if any
allowed delete could reach `miner/template_ids.v1.json` or a policy lacks the
`Deny`.

Two hardening notes:

- **Second control on deletes**: S3 versioning (or object lock) on the bucket
  makes the compactor's `DeleteObject` reversible — destructive action then
  requires defeating two independent mechanisms, not one.
- **Non-AWS providers**: the same split works anywhere the provider offers
  scoped credentials (MinIO policies, Ceph users, R2 API tokens) — issue three
  static credentials with the table's permissions and give each role its own
  `Secret` out-of-band. The chart's `storage.s3.existingSecret` currently wires
  one shared Secret; per-role static Secrets need per-role values files or
  out-of-band env injection.

For mTLS identity rotation (SPIRE, cert-manager): the binary hot-reloads its TLS
listener certificates (RFC 0030), so a sidecar like `spiffe-helper` writing
rotating certs to a shared volume would integrate without restarts. The chart
mounts listener certificates from Secrets (see
[Authentication and TLS](#authentication-and-tls)); with cert-manager, a
rotated Secret plus `reloadIntervalSecs` covers rotation without a sidecar.

## Compactor topology

The `ourios-server` binary runs the compaction role by default. To avoid every
pod sweeping, the receiver and querier disable compaction in their config file
(`compaction.enabled: false`), so a **single dedicated `compactor` Deployment
(1 replica)** is the only sweeper.

Keep it at **1 replica**. The Deployment uses the `Recreate` strategy, so an
upgrade stops the old compactor pod before it starts the new one (RFC0009.24).
On the local (PVC) backend the manifest commit is last-writer-wins, so two
compactors running at once can lose rows. On S3 the publish-CAS commit
(RFC0013.3–.4) keeps concurrent sweeps correct for the data, but a second
sweeper can still recreate graph tuples that an erasure deleted (#1034).
A `replicas: 1` Deployment self-heals (k8s reschedules a dead pod; a brief gap
in this background maintenance is harmless), so leader election isn't needed and
is intentionally out of scope. Tune the cadence via `compactor.intervalSecs`.

> **One compactor per store, not per release.** RFC 0047 requires exactly
> one compactor per store for erasure to hold. The chart guarantees one per
> release only, so never point two releases, or any other compactor (a bare
> `ourios-server`, another cluster), at the same bucket and
> `storage.s3.prefix`. Give each release its own bucket or prefix.

## Key values

| Key | Default | Description |
| --- | --- | --- |
| `image.repository` | `ghcr.io/jensholdgaard/ourios` | Image repository. |
| `image.tag` | `""` (→ `appVersion`) | Image tag; empty deploys the chart's `appVersion`. |
| `image.pullPolicy` | `IfNotPresent` | Image pull policy. |
| `imagePullSecrets` | `[]` | Pull secrets for every workload. |
| `nameOverride` / `fullnameOverride` | `""` | Override the chart name / the full resource-name prefix. |
| `storage.backend` | `local` | `local` (single-node/dev) or `s3` (production — the S3 API, AWS or any S3-compatible provider). |
| `storage.s3.bucket` | `""` | **Required for s3** (`OURIOS_S3_BUCKET`); render fails if empty. |
| `storage.s3.endpoint` | `""` | S3-compatible endpoint URL — set for any non-AWS provider (MinIO/R2/Ceph/LocalStack); empty targets AWS. |
| `storage.s3.region` | `""` | Bucket region; drives both `OURIOS_S3_REGION` and `AWS_DEFAULT_REGION`. |
| `storage.s3.prefix` | `""` | Key prefix within the bucket. |
| `storage.s3.existingSecret` | `""` | Secret with the S3-named credential keys (`OURIOS_S3_ACCESS_KEY_ID`/`OURIOS_S3_SECRET_ACCESS_KEY`), injected via `envFrom`. Used by any S3-compatible provider. |
| `storage.local.bucketRoot` | `/var/lib/ourios/data` | Data dir for the local backend. |
| `storage.local.size` | `10Gi` | Local data PVC size. |
| `storage.local.storageClassName` / `.accessModes` | `""` / `[ReadWriteOnce]` | Local data PVC StorageClass and access modes. |
| `storage.promotedAttributes.{resource,log}` | `[]` | Promoted attribute columns (RFC 0022), a bare key or `{key, type}` (RFC 0042). Rendered into every role's config. |
| `miner.upstreamTemplates` | `""` | RFC 0050 dial: `ignore` (server default), `observe` or `adopt`. Receiver only. |
| `miner.upstreamTemplateByteLimit` / `.upstreamAssociationLimit` | `""` | Server defaults 8192 bytes (0 disables) and 4 associations. Receiver only. |
| `receiver.enabled` | `true` | OTLP ingest StatefulSet (gRPC `:4317` + HTTP `:4318`). |
| `receiver.replicas` | `1` | Receiver replicas (each gets its own WAL PVC). |
| `receiver.templateIdsAllowBootstrap` | `false` | RFC 0059: authorise the one-time template-id bootstrap over a store that already holds data. For the upgrade step only; see the upgrade notes in `values.yaml`. |
| `receiver.startupProbe.periodSeconds` / `.failureThreshold` | `10` / `360` | Startup budget (default 1 h) for WAL replay and the RFC 0059 bootstrap scan. |
| `receiver.service.type` | `ClusterIP` | Receiver Service type. |
| `receiver.wal.size` | `2Gi` | WAL PVC size (`OURIOS_WAL_ROOT`, always local). |
| `receiver.wal.storageClassName` | `""` | WAL StorageClass (`""` = cluster default). |
| `receiver.wal.mountPath` / `.accessModes` | `/var/lib/ourios/wal` / `[ReadWriteOnce]` | WAL mount path and access modes. |
| `receiver.wal.backend` | `local` | `local`, one WAL per receiver, or `replicated` (RFC 0065): an export is acknowledged once a quorum of the receivers has fsynced it. `replicated` needs `storage.backend: s3`, at least `replicationFactor` receivers, the peer certificates and `tailClients`, and renders the `walTail` pool. |
| `receiver.wal.replicated.groups` / `.replicationFactor` | `16` / `3` | Raft groups and voters per group (3 or 5). Both are fixed once the cluster has formed, as `receiver.replicas` is (the voters are its pods): a change to any of the three fails the voting-layout check at start. `walTail.replicas` is not fixed. |
| `receiver.wal.replicated.tailReplicas` | `""` | Tail replicas per group; empty = the server default (1). |
| `receiver.wal.replicated.tailClients` | `[]` | The queriers' client-certificate identities (URI or DNS SANs) a tail replica will serve tail reads to. Required with `replicated`; not yet enforced, since the tail read path (RFC 0065 §6.7) is still being built. |
| `receiver.wal.replicated.eraseClients` | `[]` | The compactors' client-certificate identities (URI or DNS SANs) a voter admits to `Erase` (RFC 0065 §6.8). They may call nothing else, and a certificate also listed in `tailClients` may do neither. Empty admits no one: an erasure requested of the cluster then stays pending. |
| `receiver.wal.replicated.tls.existingSecret` / `.clientCA.existingSecret` / `.clientCA.key` | `""` / `""` / `ca.crt` | Mutual TLS between the replicas on port 4320, which only the headless Services expose. The peers are addressed by their fully qualified names, so the certificate's SANs can be one wildcard per Service: `*.<fullname>-receiver-headless.<namespace>.svc.<clusterDomain>` and `*.<fullname>-wal-tail-headless.<namespace>.svc.<clusterDomain>`, where `<fullname>` is the chart's full name (`<release>-ourios`, or `fullnameOverride`); take the Service names from the rendered chart. rustls refuses a wildcard with fewer than two labels after it. Required with `replicated`. |
| `receiver.wal.replicated.clusterDomain` | `cluster.local` | The cluster's DNS domain, which the peers' names end in. |
| `walTail.replicas` | `1` | The replicated WAL's tail pool, a second StatefulSet (`-wal-tail`) that mines and publishes. Scaling it changes `tail_peers` only, never the voting layout, but it rolls the voters one at a time, since they read `tail_peers` only at start (#1357). A write quorum stays up; each leader restart costs a moment of retryable rejections. |
| `walTail.wal.size` / `.storageClassName` / `.accessModes` | `4Gi` / `""` / `[ReadWriteOnce]` | Each tail replica's volume: every hosted group's log above the checkpoint plus its row cache. RFC 0065 sizes it at twice 24 hours of the ingest rate. |
| `walTail.resources` / `.podAnnotations` / `.podLabels` | `{}` | As the receiver's, for the tail pool. |
| `receiver.encodeWorkers` | `""` | Encode pool size (RFC 0035); empty = available cores, the node's count without a CPU limit. |
| `querier.enabled` | `true` | Querier Deployment (HTTP `:4319`). |
| `querier.replicas` | `2` | Querier replicas (scales independently, no PVC). |
| `querier.service.type` | `ClusterIP` | Querier Service type. |
| `querier.defaultWindowSecs` | `3600` | Default look-back for a query with no `range(...)`. |
| `compactor.enabled` | `true` | Dedicated singleton compactor Deployment. Setting `false` **fails render** (the only sweeper — hazard #4). |
| `compactor.intervalSecs` | `300` | Compaction sweep cadence (used only by the dedicated compactor). |
| `compactor.wal.tls.existingSecret` | `""` | With `receiver.wal.backend: replicated`, a `kubernetes.io/tls` Secret holding the compactor's client certificate for `Erase` (RFC 0065 §3.8). It must chain to `receiver.wal.replicated.tls.clientCA`, which also verifies the voters, and its identity must be in `eraseClients`. Unset, the compactor still compacts but leaves every erasure pending, naming `compaction.wal`. Refused with the local WAL. |
| `serviceAccount.create` / `.automount` / `.name` | `true` / `true` / `""` | The shared ServiceAccount, used by every role without its own. |
| `serviceAccount.annotations` | `{}` | AWS EKS IRSA `eks.amazonaws.com/role-arn` goes here (alternative to `storage.s3.existingSecret`). One identity for all roles — prefer the per-role split. |
| `<role>.serviceAccount.create` | `false` | Role-scoped ServiceAccount for `receiver`/`querier`/`compactor` — the least-privilege IAM seam ("Per-role IAM" above). `false` falls back to the shared `serviceAccount`. |
| `<role>.serviceAccount.annotations` | `{}` | The role's own IRSA `role-arn` (querier read-only, receiver no-delete, compactor sole delete-holder). |
| `<role>.serviceAccount.name` | `""` | With `create=true`: overrides the rendered `<fullname>-<role>` name. With `create=false`: binds an **existing** ServiceAccount of that name (managed out-of-band). |
| `otel.exporterEndpoint` | `""` | `OTEL_EXPORTER_OTLP_ENDPOINT` — where Ourios exports **all three** of its own signals (metrics, logs, traces). The only OTel knob the chart models; SDK behaviour is configured through the standard `OTEL_*` variables in `extraEnv` — see [Self-telemetry](#self-telemetry). |
| `extraEnv` | `[]` | Env vars appended verbatim to every container (the place for `OTEL_*`). No plaintext creds. |
| `<role>.resources` | `{}` | Container resources per role. |
| `podAnnotations` / `podLabels` | `{}` | Added to every pod. |
| `<role>.podAnnotations` / `<role>.podLabels` | `{}` | Added to that role's pods; a role entry wins over a global one. |
| `<role>.extraEnv` | `[]` | Role-only env, appended after the global `extraEnv` (a duplicate name resolves to the role's value) — e.g. per-role `OTEL_RESOURCE_ATTRIBUTES`. |
| `auth.tokens` | `[]` | Static bearer tokens: `name`, `tenants`, `secretKeyRef` (`name`, `key`). An inline `token` fails render. |
| `auth.oidc.enabled` | `false` | OIDC bearer JWTs; needs `issuer`, `audience`, and `tenantClaim` unless OpenFGA is on. |
| `auth.oidc.{nameClaim,clockSkewSecs,agentClaim,groupsClaim}` | `""` | Optional; empty takes the server default (`sub`, 60 s, unset, unset). |
| `auth.openfga.enabled` | `false` | OpenFGA tenant binding; needs `apiUrl`, `storeId`, and tokens or OIDC. API token via `apiToken.secretKeyRef`. |
| `auth.openfga.authorizationModelId` | `""` | Pinned model id; empty = the store's latest. |
| `auth.openfga.{sessionTtlSecs,consistency,requestTimeoutSecs,serverListObjectsDeadlineMs}` | `""` | Optional; empty takes the server default (60 s, `minimize_latency`, 5 s, 3000 ms). |
| `auth.openfga.visibility.*` | empty | Layer-2 visibility: `objects`, `identities.{userColumns,agentColumns}`, `selfPrincipalColumn`, `contentColumns`, `maxObjects`, `listTimeoutMs`. A bound object gives the compactor the `auth` section too. |
| `receiver.tls.{grpc,http}.existingSecret` | `""` | `kubernetes.io/tls` Secret for that listener; empty = plaintext. |
| `querier.tls.http.existingSecret` | `""` | `kubernetes.io/tls` Secret for the query API and `/mcp`; empty = plaintext. |
| `<listener>.clientCA.existingSecret` / `.key` | `""` / `ca.crt` | Client CA for mTLS on that listener. |
| `<listener>.minVersion` / `.reloadIntervalSecs` | `""` | `"1.2"` or `"1.3"`; re-read the mounted files every N seconds. |
| `querier.mcp.enabled` | `false` | Serve the RFC 0027 MCP surface at `/mcp`. |
| `podSecurityContext` | nonroot uid 65532, `fsGroup` 65532, `seccompProfile: RuntimeDefault` | Pod security context for every workload. |
| `securityContext` | no privilege escalation, read-only root, all capabilities dropped | Container security context for every workload. |
| `nodeSelector` / `tolerations` / `affinity` | `{}` / `[]` / `{}` | Scheduling, applied to all three workloads. |

The image runs as nonroot (uid 65532) with a read-only root filesystem and the
runtime's default seccomp profile, which Pod Security "restricted" requires;
the chart sets `fsGroup` so the process can write the WAL PVC.

## Probes

The binary exposes no HTTP health route yet (the OTLP and query endpoints are
POST-only), so the chart uses **TCP socket probes** on the bound role ports
(receiver `:4318`, querier `:4319`). The compactor has no listening port and
no probe; it is supervised by the process. Swap these for HTTP probes once a
`/healthz` endpoint lands.

The receiver opens its port only once startup recovery has finished: it
replays its WAL and, on the upgrade to RFC 0059, reads every data and audit
footer in the store (see "How long step 3 takes" above). Either can take
minutes. So the receiver also has a **startup probe** on the same port, and
its liveness and readiness probes start only once it passes. The budget is
`receiver.startupProbe.periodSeconds` x `receiver.startupProbe.failureThreshold`,
10 s x 360 = one hour by default. The querier has no such phase: it binds its
port right after reading its configuration, so it keeps only the two probes.
