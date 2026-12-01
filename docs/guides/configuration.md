# Configuration

Two mutually exclusive sources ([RFC
0020](../rfcs/0020-configuration-file.md) /
[RFC 0004](../rfcs/0004-configuration-policy.md)):

- **A YAML file** via `--config <path>` — the file is then the *sole*
  source; the environment participates only through `${env:NAME}`
  substitution inside it (with `${env:NAME:-default}` defaults, `$$`
  escaping — the OTel Collector data model).
- **`OURIOS_*` environment variables** when no `--config` is given —
  the container/dev posture.

Parsing is **strict**: a malformed value is a startup error in either
mode, and in config-file mode an unknown YAML key is rejected too
(unrecognised `OURIOS_*`-lookalike env vars are simply not read —
there is no unknown-key concept in the environment).

## A complete file example

```yaml
storage:
  # local (a filesystem directory as the store — dev/single-node) or
  # s3 (object storage as the source of truth — production; RFC 0019).
  backend: s3
  s3:
    bucket: ourios-logs
    region: eu-central-1
    # Any S3-compatible provider: AWS, MinIO, R2, Ceph/RGW, …
    endpoint: https://s3.eu-central-1.amazonaws.com
    prefix: prod                      # optional key prefix inside the bucket
    # Secret hygiene is enforced: credentials MUST be ${env:…}
    # references — inline literals fail startup.
    access_key_id: ${env:OURIOS_S3_ACCESS_KEY_ID}
    secret_access_key: ${env:OURIOS_S3_SECRET_ACCESS_KEY}
    # session_token: ${env:OURIOS_S3_SESSION_TOKEN}   # temporary credentials
  # With backend: local, set the store directory instead:
  # local:
  #   bucket_root: /var/lib/ourios/store
  # RFC 0022: per-key promoted attribute columns (service.name is
  # always promoted). See "Promoted attributes" below.
  promoted_attributes:
    resource: [k8s.namespace.name]
    log:
      - http.route
      - { key: http.response.status_code, type: i64 }

receiver:
  enabled: true
  grpc_addr: 0.0.0.0:4317
  http_addr: 0.0.0.0:4318
  # RFC 0030: native TLS per listener (omit a block for plaintext).
  # Keys: cert_file + key_file (required together), client_ca_file
  # (mTLS), min_version ("1.2" | "1.3"), reload_interval_secs.
  grpc_tls:
    cert_file: /etc/ourios/tls/tls.crt
    key_file: /etc/ourios/tls/tls.key
    client_ca_file: /etc/ourios/tls/ca.crt
    reload_interval_secs: 60
  http_tls:
    cert_file: /etc/ourios/tls/tls.crt
    key_file: /etc/ourios/tls/tls.key
  # The WAL stays on local disk by design, S3 or not (RFC 0019).
  wal_root: /var/lib/ourios/wal
  # RFC 0035: concurrent Parquet-encode workers (default: all cores).
  encode_workers: 4
  # RFC 0063: flush a quiet partition to Parquet once its oldest record
  # is this old (1..300, default 300). Lower means fresher queries and
  # more small files for the compactor; keep the default in production.
  max_buffer_age_secs: 300
  # RFC 0061: the largest OTLP Export either listener accepts, in bytes,
  # on the wire and after decompression (1..16773120, default 16773120).
  # A larger one gets gRPC RESOURCE_EXHAUSTED or HTTP 413, not retried.
  max_request_bytes: 16773120

querier:
  enabled: true
  http_addr: 0.0.0.0:4319
  default_window_secs: 3600
  http_tls:                           # RFC 0030; also covers /mcp
    cert_file: /etc/ourios/tls/tls.crt
    key_file: /etc/ourios/tls/tls.key
  mcp:
    enabled: false
  template_map:
    refresh:                          # RFC 0060: warm template maps off the query path
      enabled: true
      interval: 5m                    # idle time between passes; ms/s/m/h, at least 10s

compaction:                           # RFC 0009; on unless disabled
  enabled: true
  interval_secs: 300                  # time between sweeps (default 300)

miner:                                # RFC 0050: upstream log.record.template values
  upstream_templates: ignore          # ignore (default) | observe | adopt
  upstream_template_byte_limit: 8192  # default 8192; 0 turns the handling off
  upstream_association_limit: 4       # default 4

auth:
  # See the Authentication guide. Omit the whole section for open
  # mode (development only — the server warns once at startup).
  tokens:
    - name: edge-collector
      token: ${env:OURIOS_EDGE_TOKEN}
      tenants: [checkout, payments]
  oidc:
    issuer: https://dex.example.com
    audience: ourios-collector
    tenant_claim: groups              # optional once openfga binds the tenants
    name_claim: name
    clock_skew_secs: 60               # exp/nbf leeway (default 60)
    # RFC 0047: agent principals + group claims for the graph resolver
    agent_claim: ourios_principal_type=agent
    groups_claim: groups
  openfga:                            # RFC 0047 — the graph binds tenants
    api_url: http://openfga.auth.svc:8080
    store_id: 01M07RYMXRDW4ND5M7XQV04W8R
    authorization_model_id: 01M07RZE9RHPVPTYCV22RX0TDA   # pinned; omit = latest
    api_token: ${env:OURIOS_OPENFGA_TOKEN}                 # ${env:…} only
    session_ttl_secs: 60
    consistency: minimize_latency     # or higher_consistency
    request_timeout_secs: 5
    server_list_objects_deadline_ms: 3000
    visibility:                       # RFC 0047 §3.4 — layer 2 inside a tenant
      objects:
        - type: conversation
          column: attr.gen_ai.conversation.id
      # Optional (RFC 0048 §3.2). Which promoted columns carry the
      # principals in a conversation. An omitted list takes the semconv
      # default shown here and is exempt from the promoted-column check;
      # every EXPLICITLY listed entry must be a promoted column (startup
      # error otherwise). self_principal_column, when set, must be a
      # promoted column AND one of user_columns.
      # identities:
      #   user_columns: [attr.user.hash, attr.enduser.pseudo.id]
      #   agent_columns: [attr.gen_ai.agent.id]
      self_principal_column: attr.user.hash
      # Optional. REPLACES the default set (body + the GenAI content
      # attributes) — list every column to mask; must not be empty.
      # content_columns: [body, attr.gen_ai.input.messages, attr.gen_ai.output.messages]
      max_objects: 10000
      list_timeout_ms: 2000           # must be < server_list_objects_deadline_ms
```

## Environment variables (no `--config`)

| Variable | Meaning |
|---|---|
| `OURIOS_STORAGE_BACKEND` | `local` (default) or `s3` |
| `OURIOS_BUCKET_ROOT` | local-backend store root |
| `OURIOS_S3_BUCKET` / `OURIOS_S3_REGION` / `OURIOS_S3_ENDPOINT` / `OURIOS_S3_PREFIX` | S3 addressing |
| `OURIOS_S3_ACCESS_KEY_ID` / `OURIOS_S3_SECRET_ACCESS_KEY` / `OURIOS_S3_SESSION_TOKEN` | S3 credentials |
| `OURIOS_RECEIVER_ENABLED` / `OURIOS_RECEIVER_GRPC_ADDR` / `OURIOS_RECEIVER_HTTP_ADDR` | receiver role |
| `OURIOS_WAL_ROOT` | WAL directory (receiver) |
| `OURIOS_RECEIVER_ENCODE_WORKERS` | concurrent encode pool size (RFC 0035; default: all cores) |
| `OURIOS_RECEIVER_MAX_BUFFER_AGE_SECS` / `receiver.max_buffer_age_secs` | flush age in seconds, `1`–`300` (RFC 0063; default 300) |
| `OURIOS_RECEIVER_MAX_REQUEST_BYTES` / `receiver.max_request_bytes` | OTLP request-size limit in bytes for both listeners, `1`–`16773120` (RFC 0061; default 16773120, 16 MiB − 4 KiB) |
| `OURIOS_RECEIVER_WAL_BACKEND` / `receiver.wal.backend` | `local` (default) or `replicated`; see [the WAL backend](#the-wal-backend) |
| `OURIOS_RECEIVER_WAL_NODE_ID` / `_LISTEN_ADDR` / `_PEERS` / `_TAIL_PEERS` / `_GROUPS` / `_REPLICATION_FACTOR` / `_TAIL_REPLICAS` / `_TAIL_CLIENTS` / `_HEARTBEAT_INTERVAL_MS` / `_ELECTION_TIMEOUT_MIN_MS` / `_ELECTION_TIMEOUT_MAX_MS` | the `receiver.wal.replicated.*` keys of the same names |
| `OURIOS_TEMPLATE_IDS_ALLOW_BOOTSTRAP` / `receiver.template_ids_allow_bootstrap` | authorise the one-time template-id bootstrap over existing data, for the upgrade to RFC 0059 only (default off); see [the bootstrap's cost](#the-template-id-bootstrap) |
| `OURIOS_QUERIER_ENABLED` / `OURIOS_QUERIER_HTTP_ADDR` / `OURIOS_QUERIER_DEFAULT_WINDOW_SECS` | querier role |
| `OURIOS_QUERIER_MCP_ENABLED` | the `/mcp` agent surface (RFC 0027) |
| `OURIOS_QUERIER_TAIL_PEERS` / `querier.tail.tail_peers` | the tail pool a querier reads the replicated WAL's tail from; see [the querier's tail](#the-queriers-tail) |
| `OURIOS_COMPACTION_ENABLED` / `OURIOS_COMPACTION_INTERVAL_SECS` | background compactor |

Auth configuration is **file-only** — there are deliberately no
`OURIOS_AUTH_*` variables; token values reach the file through
`${env:…}` references.

## Promoted attributes

`storage.promoted_attributes.resource` and `.log` list attribute keys
to store as their own columns
([RFC 0022](../rfcs/0022-queryable-attribute-columns.md)). They are
file-only. A query needs a promoted key to group by it
(`count by attr.<key>`) or to aggregate it (`sum(attr.<key>)`);
without one the query fails and names the key to add. Predicates work
on any attribute. `service.name` is always promoted. Each key costs
bytes on every row, and promotion applies only to data written after
the change.

An entry is either a bare key (a string column) or a mapping with a
type ([RFC 0042](../rfcs/0042-typed-numeric-promotion.md)):

| `type` | Column | A value is stored when it is |
|---|---|---|
| `string` (default) | string | a string |
| `i64` | 64-bit integer | an int |
| `f64` | 64-bit float | a double or an int |

A value of any other type, including a number sent as a string, is
stored as NULL. An unknown `type`, a key listed twice, or a numeric
`type` on `service.name` under `resource` fails startup: `service.name`
is always promoted as a string. Declaring it as `string` there is
redundant but allowed, and `service.name` under `log` is an ordinary
key that may take any type.

## The `miner` and `compaction` sections

`miner.*` covers only the upstream-template handling of
[RFC 0050](../rfcs/0050-upstream-derived-templates.md); the miner's other
settings are not configurable. These keys are file-only.
`compaction.enabled` and `compaction.interval_secs` are the file
spellings of `OURIOS_COMPACTION_ENABLED` and
`OURIOS_COMPACTION_INTERVAL_SECS`. Compaction is on unless set to
`0`, `false`, `no` or `off`.

## The template-id bootstrap

The upgrade to [RFC 0059](../rfcs/0059-durable-template-id-allocation.md)
starts one receiver with `receiver.template_ids_allow_bootstrap` set. That
start reads the footer of every data and audit `*.parquet` file during
startup recovery, before the receiver's listeners open (and, in a process
that also runs the querier, before the querier's), so it accepts no logs
until it ends:

- **Cost.** One footer read per file, 16 at a time, so about the store's
  file count divided by that concurrent read rate. Let compaction catch up
  first on a store with many small files.
- **Progress.** The start, progress at least every 30 seconds, and the end
  are printed on stderr whatever the logs exporter, and logged as
  `ourios.receiver.template_ids.bootstrap.progress` and
  `ourios.receiver.template_ids.bootstrapped`.
- **Interruptions.** SIGTERM or SIGINT during the scan stops it between
  reads and exits cleanly with nothing written. The next start scans again
  from the beginning.
- **Done.** Remove the setting only once the receiver has logged
  `ourios.receiver.template_ids.bootstrapped` or written
  `snapshots/TEMPLATE_IDS_SEATED` under its WAL root.

## The WAL backend

### The disk under `wal_root`

The WAL acknowledges a batch only after an fsync, so the disk under
`wal_root` must keep what an fsync wrote. Use a local filesystem on a
volume that also writes each sector atomically: a write cut off by power
loss leaves the sector's old contents or its new ones, never zeros or a
mix. A product name is not enough: check that your volume, under the
conditions you run it in, documents the guarantee. For example, AWS EBS
prevents torn writes for aligned 4, 8 and 16 KiB writes on Nitro
instances; GCP Hyperdisk writes 128 KB units atomically within 1 MB
boundaries; an NVMe drive declares the atomic write unit it keeps across
a power failure (AWUPF). Consumer drives without power-loss protection
give no such promise, and can lose data that was already fsynced.

After a crash, recovery cuts a torn tail off the newest WAL segment: a
partial frame, or a run of zeros from the end of the last valid frame to
the end of the file
([RFC 0068](../rfcs/0068-wal-zero-tail-recovery.md)). Those bytes were
never acknowledged. Each cut logs a `WARN`
`ourios.wal.recovery.tail.truncated` event and adds the bytes cut to
`ourios.wal.recovery.truncated.size`. Any other damage stops recovery
with an error naming the segment and offset.

`receiver.wal.backend` chooses where the receiver's write-ahead log
lives. `local` (the default) keeps one WAL under `wal_root`. `replicated`
([RFC 0065](../rfcs/0065-replicated-wal.md)) is validated at startup but
not available yet: a receiver configured for it refuses to start. Its
keys, under `receiver.wal.replicated`, are read only when it is selected:

| Key | Meaning |
|---|---|
| `node_id` | required; this node's id, which must appear in exactly one of `peers` and `tail_peers` |
| `listen_addr` | the peer listener (default `0.0.0.0:4320`) |
| `peers` | required; the voting replicas, `id=host:port,…`, ids unique |
| `tail_peers` | required; the tail pool, `id=host:port,…`, no id also in `peers` |
| `groups` | integer from 1 to 256 (default 16) |
| `replication_factor` | voters per group, `3` (default) or `5`, at most the number of `peers` |
| `tail_replicas` | tail replicas per group, `1` (default) up to the number of `tail_peers` |
| `tail_clients` | required; comma-separated querier certificate identities allowed to read the tail |
| `tls` | required, file-only; a [TLS block](#listener-tls) whose `client_ca_file` is set (peer mTLS) |
| `heartbeat_interval_ms` | the Raft heartbeat interval, and each append's deadline, in milliseconds (default 50) |
| `election_timeout_min_ms` | the shortest election timeout in milliseconds (default 150) |
| `election_timeout_max_ms` | the longest election timeout in milliseconds (default 300) |

```yaml
receiver:
  wal_root: /var/lib/ourios/wal
  wal:
    backend: replicated
    replicated:
      node_id: ${env:POD_NAME}
      peers: ${env:OURIOS_RECEIVER_WAL_PEERS}
      tail_peers: ${env:OURIOS_RECEIVER_WAL_TAIL_PEERS}
      tail_clients: querier
      tls:
        cert_file: /etc/ourios/peer-tls/tls.crt
        key_file: /etc/ourios/peer-tls/tls.key
        client_ca_file: /etc/ourios/peer-tls/ca.crt
```

Each invalid value fails startup with an error naming its
`receiver.wal.*` key. The three timings are positive integers with
`heartbeat_interval_ms < election_timeout_min_ms <
election_timeout_max_ms`, and apply to every group on the node. A node
whose disk is slow to fsync raises the heartbeat interval, and the
election timeouts with it, at the cost of a slower failover. Because `tls` is file-only, `replicated` cannot be
selected from the environment alone.

`replicated` needs S3 or an S3-compatible store: on the local filesystem
store, which has no conditional updates, startup fails naming
`storage.backend`. The first start records the voting layout (the `peers`
ids, `groups` and `replication_factor`) in the store at
`wal/replicated/cluster.json`, and every later start compares its
configuration with that record. A difference fails startup with an error
naming the key and both values; the order of `peers` does not matter.
Changing the voting layout is not supported yet. `tail_peers`,
`tail_replicas` and `tail_clients` are not part of the layout and may
change at any time. Each replica also writes its identity to
`wal_root/replica.id` on its first start; a start that finds that file
unreadable or malformed fails rather than replacing it.

### The querier's tail

A replicated WAL acknowledges records before they reach Parquet. A
querier reads those records from the tail replicas under `querier.tail`
([RFC 0065](../rfcs/0065-replicated-wal.md) §3.8):

| Key | Meaning |
|---|---|
| `tail_peers` | the tail pool, `id=host:port,…`, in the receivers' `tail_peers` format |
| `tls` | file-only; the querier's client certificate and the CA it verifies the tail replicas against (`client_ca_file` required) |

```yaml
querier:
  enabled: true
  tail:
    tail_peers: ${env:OURIOS_QUERIER_TAIL_PEERS}
    tls:
      cert_file: /etc/ourios/querier-tls/tls.crt
      key_file: /etc/ourios/querier-tls/tls.key
      client_ca_file: /etc/ourios/querier-tls/ca.crt
```

Set both keys or neither. One without the other, a `tls` block without
`client_ca_file`, or a malformed `tail_peers` fails startup naming the
key. Because `tls` is file-only, `OURIOS_QUERIER_TAIL_PEERS` alone is
refused. The querier's certificate identity must be listed in the
receivers' `tail_clients`.

The querier takes the voting layout from the store's
`wal/replicated/cluster.json`, not from its own configuration. Its store
credentials need read access to `wal/replicated/`. A read the store
denies fails the query; it is never treated as "not replicated".
`tail_peers` may differ from the receivers' while the tail pool changes.
A peer that no longer hosts a group is asked last.

A query whose tail cannot be read still answers with the records already
in Parquet, and names each group whose tail went unread in a top-level
`tail_unavailable` array, omitted when every tail was read. The MCP
`query_logs` tool carries the same array in its result and structured
content. A client that ignores the field sees the response it always
has, so set `require_complete` wherever a missing record must not pass
for "nothing happened", such as in alerting rules:

```sh
curl -s http://localhost:4319/v1/query \
  -H 'X-Ourios-Tenant: checkout' \
  -H 'Content-Type: application/json' \
  -d '{"query": "severity >= error | count", "require_complete": true}'
```

With it, the query fails with a retryable `503` instead, naming what was
unread and returning no rows. `query_logs` takes `require_complete` as an
argument and fails as a tool error with the same object as its
structured content:

```json
{
  "error": { "kind": "incomplete", "message": "..." },
  "tail_unavailable": [ { "group": 3 } ]
}
```

`require_complete` is a JSON boolean on a JSON body, the `{"query": …}`
wrapper or the structured form alike; a plain-text body cannot carry it.
A query also fails, `require_complete` or not, when the querier cannot
read a group's cuts or the store's layout at all: it cannot then name
every group it would miss.

A querier **without** `querier.tail` refuses to start over a store that
holds a replicated layout, naming `querier.tail`. It also checks for one
before every query, so a layout written after it started fails its next
query.

## Listener TLS

TLS is **file-only** too ([RFC 0030](../rfcs/0030-tls-mtls-listeners.md));
without `--config` every listener speaks plaintext. Each listener takes
its own block — `receiver.grpc_tls`, `receiver.http_tls`,
`querier.http_tls` — with the same keys:

| Key | Meaning |
|---|---|
| `cert_file` | PEM certificate chain; required together with `key_file` to enable TLS |
| `key_file` | PEM private key |
| `client_ca_file` | optional; PEM CA — set it to require and verify client certificates (mTLS) |
| `min_version` | optional; `"1.2"` (default) or `"1.3"` |
| `reload_interval_secs` | optional; positive integer — re-read the files on this interval and swap in changed material (unset: never reload) |

Setting any other key without the `cert_file` / `key_file` pair is a
startup error, as is an unreadable or malformed PEM file. Paths accept
`${env:…}` substitution like any other value. See the
[authentication guide](./authentication.md#tls) for how TLS composes
with bearer auth.

There is no tenant-derivation configuration: the tenant is named **out of
band on every export** (RFC 0046) — the `X-Ourios-Tenant` header over
OTLP/HTTP, `x-ourios-tenant` metadata over OTLP/gRPC — exactly as the
querier's `X-Ourios-Tenant`. It is required in open mode too (no default
tenant) and, with auth on, must be one of the credential's tenants. A
Collector sets it once, e.g. `exporters.otlp.headers.x-ourios-tenant: acme`
(or per request via the `headers_setter` extension). Resource attributes such
as `service.name` describe the producer and never choose the tenant.
