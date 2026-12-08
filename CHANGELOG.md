# Changelog

All notable changes to this project will be documented in this file.
Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) · SemVer.
## [0.17.1] - 2026-12-08

### Security

- **RUSTSEC-2026-0650 (denial of service): upgrade if you accept OTLP/JSON.**
  With `serde_json` before 1.0.157, a crafted OTLP/JSON export, nesting
  through `serde_json`'s private `RawValue` key, overflows the stack in the
  receiver's lenient decode and aborts the process. Any client that passes
  authentication, or any client with auth disabled, can crash an ingester
  this way. 0.17.1 ships `serde_json` 1.0.157, and a regression test sends
  the advisory's payload through the receiver's decoder and the stored-body
  decoder. The same bump fixes RUSTSEC-2026-0649 and RUSTSEC-2026-0659.
- `url` 2.5.9 (RUSTSEC-2026-0592) and `pin-project-lite` 0.2.19 (0.2.17 was
  yanked as unsound), both lockfile-only.
- Not affected, so left on the 0.17 line (fixed on `main` by larger
  upgrades):
  - `rmcp` RUSTSEC-2026-0462: HTTP clients only; Ourios is an MCP server.
  - `curve25519-dalek` RUSTSEC-2026-0620: the AVX-512 backend needs a
    nightly opt-in.
  - `arrow` RUSTSEC-2026-0595: Ourios never writes encrypted Parquet.
  - `xattr` RUSTSEC-2026-0486: test-only.

### Fixed

- Update serde_json to 1.0.157 for RUSTSEC-2026-0650 (2bc54ec)

## [0.17.0] - 2026-11-07

### Breaking (summary)

- **OTLP request-size limit (RFC 0061, #1154).** An oversize OTLP/gRPC
  Export, over the request limit or over the WAL frame, now fails with
  `RESOURCE_EXHAUSTED`. Before, it failed with `INVALID_ARGUMENT`, or
  with tonic's retryable `OUT_OF_RANGE` for frames over 4 MiB. The
  gRPC and HTTP limits rise to 16 773 120 bytes (16 MiB less 4 KiB),
  from tonic's 4 MiB default on gRPC. `receiver.max_request_bytes`
  lowers either.
- **Attribute paths into map values (query grammar v2.0, RFC 0062,
  #1155).** `attr.user.id == "u7"` now also matches a record whose
  `user` attribute is the map `{id: "u7"}`. A saved query can lose rows
  in three cases:
  - a comparison that matched only through a pair nested in another
    attribute's map (already removed by #1137);
  - a negated comparison, such as `not (attr.user.id == "u7")`, on a
    record that holds the value only inside a map;
  - a query with `limit` whose new map matches displace rows it
    returned before.

### Upgrade notes

- **OTLP clients:** an oversize Export now gets `RESOURCE_EXHAUSTED`.
  The Collector's OTLP exporter retries that only when the response
  carries `RetryInfo`, so an oversize batch is now dropped where an
  `OUT_OF_RANGE` one was retried. Keep batches under the limit, for
  example with the batch processor's `send_batch_max_size`. Set
  `receiver.max_request_bytes` to keep a lower ceiling.
- **Saved queries and dashboards:** re-check those that compare a
  dotted attribute path, especially negated ones and ones with `limit`.
- **Replicated WAL (RFC 0065):** the storage, peer transport, mTLS and
  group host are in this release but not usable yet. A receiver with
  `receiver.wal.backend: replicated` validates its layout, then refuses
  to start. Keep `local`.

### Added

- Rfc 0065 group host and cluster harness (#1177) (ef8a8ab)
- Rfc 0065 peer mtls for the raft transport (#1174) (78f848e)
- Rfc 0065 pipelined stream_append for the peer transport (#1169) (e3536e6)
- Rfc 0065 raft peer transport over grpc (#1167) (59ef3ec)
- Rfc 0065 raft log storage over the rfc 0008 wal (#1162) (15372fa)
- Rfc 0065 recorded voting layout and replica identity (#1161) (c47658b)
- Rfc 0065 wal config section and placement hashes (#1159) (fbf7706)
- **BREAKING** Resolve a dotted attribute key into map values (#1155) (d80918c)
- **BREAKING** Configurable otlp request-size limit (rfc 0061) (#1154) (94a70f0)
- Configurable receiver flush age (rfc 0063) (#1145) (3152c06)

### CI

- Free runner disk before the clusterfuzzlite builds (#1156) (eb832d5)

### Chore

- Pin ourios-semconv v0.3.25 for the wal tail truncation names (#1179) (ab524db)
- Accept the astral-tokio-tar unmaintained advisory (#1173) (4e237fc)
- Update arrow + parquet to v59.3.2 (#1148) (e286442)
- Update taiki-e/install-action digest to 1919c4a (#1147) (fb88fb6)

### Documentation

- Record an installed snapshot before its purge (#1180) (a192a4e)
- State the openraft write path and forward (#1176) (aeafd09)
- Describe stream_append in the peer protocol (#1172) (35e9910)
- Draft wal recovery from a zero-filled tail (amends rfc 0008) (#1166) (b14fbdf)
- List openraft's peer calls in the peer protocol (#1168) (3fa561f)
- Name the openraft main api the storage uses (#1164) (d807617)
- Move the peer port off the querier's 4319, state the list format (#1160) (e134eb3)
- Fix the byte encoding of the rendezvous placement score (#1158) (e373c16)
- Meta, broker-replicated acks under wal-before-ack (drafted) (#1150) (38fec93)
- Enact rfc 0064 in agents.md and hazards (#1149) (0209ea6)
- Draft the otlp request-size limit (amends rfc 0018 §3.2) (#1135) (d39fa9e)
- Attribute paths into map values (#1138) (f993785)
- Replicated wal with a queryable tail (#1146) (cbd2084)
- Use a quick-start query the querier accepts (#1140) (1820c56)
- Rfc 0063 configurable receiver flush age (specified) (#1143) (45d3088)

### Fixed

- Name the aggregate in its promotion hint (#1178) (fdc3199)
- Attribute == and != match the top-level key only (#1137) (8cd141b)
- Render the global extraEnv on its own line (#1139) (6f5797c)

### Tests

- Red, the §5 stubs land, status specified→red (#1153) (3c5a602)
- Red, the §5 stubs land, status drafted→red (#1152) (4309b89)
- Red, the §5 stubs land, status drafted→red (#1151) (0505601)
- Red, the §5 stubs land, status specified→red (#1144) (706ecc3)

## [0.16.2] - 2026-10-30

### Security

- **RUSTSEC-2026-0410** (`zstd-sys`): bumped to 2.1.2.
- **RUSTSEC-2026-0391, -0398, -0403** (`zstd` 0.13, `zstd-safe` 7): waived as unreachable. parquet and arrow-ipc 59.3.1, pinned through DataFusion 55, require `zstd` 0.13, and none of the affected functions is called (#1124). The waivers expire on 2026-12-31; remove them when arrow moves to `zstd` 0.14.

### Chore

- Update quay.io/kubescape/prometheus-exporter docker tag to v0.2.27 (#1114) (01f99af)
- Update quay.io/kubescape/operator docker tag to v0.2.197 (#1113) (db621a4)
- Update github-actions (#1111) (0c61859)
- Pin ourios-semconv v0.3.24 for the bridge thread-count wording (#1110) (e04eaed)

### Documentation

- Agents-only repo, local setup script, agents.md citations (rfc 0057) (#1130) (d5676dd)
- Record the agents-only amendment and the enactment (e3b0412)
- Make agents.md agent-neutral (rfc 0057) (9cdd772)
- Move claude.md to agents.md (rfc 0057) (1b3b0a8)
- Record maintainer approval and resolve the open questions (#1128) (f05751e)
- Cite rfcs instead of claude.md in the published chart (#1127) (c1119c4)
- Bound the per-service gauge tallies (§6.8, RFC0001.8) (#1126) (c2862dd)

### Fixed

- Bound the per-service metric tallies (#1123) (50d11c7)
- Bump zstd-sys and waive unreachable zstd 0.13 advisories (#1124) (7bf3e8f)
- Record an expected absence as success, not not_found (#1121) (b0d634c)
- Cap the bridge runtime's blocking pool (#1120) (804219f)

### Performance

- Answer the per-file head from the resolving listing (#1131) (99c9637)

### Tests

- Cover bridge thread reuse on the s3 backend (#1109) (f599b11)

## [0.16.1] - 2026-10-25

### Security

- tokio 1.54.1 for RUSTSEC-2026-0386 (#1087).
- quinn-proto 0.11.18 for RUSTSEC-2026-0338 to -0342 (#1097). quinn-proto is in the lockfile only, not in any built binary.
- RUSTSEC-2026-0387 (`crypto-bigint` via jsonwebtoken's p256/p384) is accepted as verify-only: Ourios only verifies JWT signatures with public keys (#1087).

### Helm chart

- The image tag now defaults to the chart's `appVersion` instead of `latest`, and pods run with a `RuntimeDefault` seccomp profile (#1098). Pin `image.tag` if you relied on `latest`.
- New keys: `storage.promotedAttributes`, `auth.openfga.visibility` (which also gives the compactor its `auth` section), `miner.*` and `receiver.encodeWorkers` (#1093).

### CI

- Name the bench corpus dir after its tag and share the chart publish steps (#1089) (10a70d5)

### Changed

- Add a poison-recovering lock helper and stop shared sinks panicking (#1095) (2c16b27)

### Chore

- Pin ourios-semconv v0.3.23 for the audit-sink dropped event (#1108) (a49af3d)
- Give the two bare clippy allows a reason (#1107) (157a414)
- Drop the encode_audit_event stub and unused ingester deps (#1104) (6922aa1)

### Documentation

- Drop stale compaction-env and image-tag comments from the chart templates (#1100) (6d602d0)
- Make the quickstart, docker and cookbook examples run on v0.16.0 (#1099) (0ed1cab)
- Align hazards, glossary, verification and talk with the code (#1094) (95dc0cc)
- Point stale test references at their current paths (3/3) (#1092) (1fc57fe)
- Point stale test references at their current paths (2/3) (#1090) (83cfd44)
- Point stale test references at their current paths (1/3) (#1088) (25b99c5)
- Refresh readme, contributing and roadmap against current main (#1091) (2de2f51)

### Fixed

- Fail the sweep on a blocking-task panic and log audit drops via tracing (#1105) (9b1eb87)
- Default the image tag to appVersion and set a runtimedefault seccomp profile (#1098) (9a56f67)
- Render promoted attributes, openfga visibility, miner dial and encode workers (#1093) (83e3b6b)
- Bump rmcp to 3.7.0 for the session-less post 400 fix (#1096) (05a6486)
- Bump lockfile-only quinn-proto to 0.11.18 for rustsec-2026-0338..0342 (#1097) (abfa1ae)
- Build the recovery bench root through one wal so rfc 0052 accepts it (#1085) (105d0d7)
- Bump tokio for rustsec-2026-0386, accept verify-only rustsec-2026-0387 (#1087) (af2257c)


## [0.16.0] - 2026-10-23

### Behaviour change

- A string-body line whose best candidate template is below `similarity_floor` now gets a template of its own, as a line with no candidate always did, instead of failing parse with `below_floor` (RFC 0001 §6.3 amendment, #1007). Such lines previously had no `template_id`, and a recurring event that first arrived in an occupied bucket could never get one. Expect fewer `ourios.miner.parse_failures` and more templates on tenants with varied lines; the template ceiling (`max_templates`) still bounds them. Lossy-zone body retention is unchanged.

### Added

- Mint a clean template for a below-floor line instead of failing it (#1084) (6aaaf75)

### Documentation

- Mint a template for a below-floor line instead of failing it (#1083) (b168001)
- Require one compactor per store for erasure (#1082) (11af23e)

## [0.15.1] - 2026-10-22

### Security

- RUSTSEC-2026-0381, RUSTSEC-2026-0382, RUSTSEC-2026-0383: the S3 client's TLS stack could accept certificate chains through distrusted emSign intermediates. `rustls-webpki` 0.103.16 rejects them; `webpki-roots` and `webpki-root-certs` 1.0.10 drop the emSign ECC root. Upgrade recommended (#1081).

### Documentation

- Write rfc0001.17 and .19 template text with `<*>` wildcards (#1080) (32aedb8)

### Fixed

- Bump rustls-webpki and webpki roots for the emsign advisories (#1081) (ce7d94b)

## [0.15.0] - 2026-10-20

### Upgrade note

- The miner now masks whole-token timestamps (`TS`) and decimals (`NUM`), per the RFC 0001 §6.2 amendment.
- The first deploy is a one-time step change:
  - Lines with such a token in the routing prefix start new templates with new ids.
  - Other lines may widen existing templates. Each widening is audited and keeps the id.
- Old snapshots restore unchanged, no template id is reused, and stored records and their OTLP time fields are untouched.

### Added

- Mask whole-token timestamps and decimals (#1073) (d11561b)

### CI

- Give the corpus prune enough time for dsl_parse (#1075) (47a3357)

### Chore

- Update arrow + parquet to v59.3.1 (#1071) (ba3fc22)
- Update helm/kind-action action to v1.15.1 (#1072) (4b15026)
- Pin rust crate serde-saphyr to =1.3.0 (#1069) (96c02b9)
- Update github-actions (#1070) (8b9d79e)
- Upgrade rmcp to 3.5.1 (#1067) (2abbd00)
- Export the closed-loop Ourios's own telemetry over otlp/http (#1062) (5da88d7)

### Documentation

- Amend §6.2 masking with whole-token timestamps and decimals (#1068) (e1453cc)
- Document orphan template ids after a crash (#1060) (0fd7894)

### Fixed

- Reject a restored literal `<*>` path token not recorded as routed (#1074) (a4096ec)

### Tests

- Cover rfc0001.17-.19 and .21 masking scenarios (#1078) (a769612)
- Pin rfc0001.20 otlp fidelity under timestamp masking (#1077) (3979a7b)
- Seed artifact_decode with the literal-wildcard-route reproducers (#1076) (4f0e3b0)
- Pin rfc0059.20, orphan id after a crash and none after a cut (#1066) (f982b10)

## [0.14.0] - 2026-10-18

### Added

- Finer confidence buckets near 1.0 and per-tenant zero points (#1058) (0eea0fb)
- Count the batch on the ingest span and tenant the ingest counters (#1053) (3d4d59f)
- Warn at start-up when an otlp protocol falls back to grpc (#1054) (0056f40)
- Count unsealed partitions on the plan partitions span (#1055) (34611e8)
- Confirm an erasure by partition generation and wait for erasure_settle (#1043) (0dcb0e8)
- Span and count the orphan gc pass (#1041) (1129b89)
- **BREAKING** Record consumed flush files in the manifest so a late write stays live (#1038) (a710c68)
- Name each output for its generation and keep in-flight outputs from gc (#1037) (a37492b)

### Changed

- Drop the bootstrap manifest; the first commit creates it (#1040) (b43c251)

### Chore

- Capture Claude Code prompts and tool details locally and strip them from spans (#1057) (ebb5a75)
- Run the closed loop in the background and make its OTLP backend configurable (#1046) (2168833)
- Add a local closed loop that sends Claude Code and Ourios telemetry to Dash0 (#1044) (59305a1)

### Documentation

- Require the unsealed count on the plan partitions span (#1056) (18f59e4)
- Amend §6.8 for finer confidence buckets and per-tenant zero points (#1052) (e1fc508)
- Amend for an observable orphan gc pass (#1039) (a003c85)

### Fixed

- Keep the /mcp server span open until the tool result streams (#1048) (bacffc8)
- Keep the store bridge's idle blocking threads for ten minutes (#1047) (f454954)
- Record ourios.tenant on execute_tool spans (#1050) (df2ee76)
- Export self-telemetry over otlp/http when the protocol env selects http/protobuf (#1045) (4614a73)
- Resolve again when a scan fails over a file set a commit replaced (#1042) (7249af2)
- Roll the compactor with the recreate strategy so two never run at once (#1036) (ec87bed)

### Tests

- Spawn every served-binary test without the ambient otel env (#1049) (4379f7a)

## [0.14.0-rc.1] - 2026-10-17

### Added

- Finer confidence buckets near 1.0 and per-tenant zero points (#1058) (0eea0fb)
- Count the batch on the ingest span and tenant the ingest counters (#1053) (3d4d59f)
- Warn at start-up when an otlp protocol falls back to grpc (#1054) (0056f40)
- Count unsealed partitions on the plan partitions span (#1055) (34611e8)
- Confirm an erasure by partition generation and wait for erasure_settle (#1043) (0dcb0e8)
- Span and count the orphan gc pass (#1041) (1129b89)
- **BREAKING** Record consumed flush files in the manifest so a late write stays live (#1038) (a710c68)
- Name each output for its generation and keep in-flight outputs from gc (#1037) (a37492b)

### Changed

- Drop the bootstrap manifest; the first commit creates it (#1040) (b43c251)

### Chore

- Capture Claude Code prompts and tool details locally and strip them from spans (#1057) (ebb5a75)
- Run the closed loop in the background and make its OTLP backend configurable (#1046) (2168833)
- Add a local closed loop that sends Claude Code and Ourios telemetry to Dash0 (#1044) (59305a1)

### Documentation

- Require the unsealed count on the plan partitions span (#1056) (18f59e4)
- Amend §6.8 for finer confidence buckets and per-tenant zero points (#1052) (e1fc508)
- Amend for an observable orphan gc pass (#1039) (a003c85)

### Fixed

- Keep the /mcp server span open until the tool result streams (#1048) (bacffc8)
- Keep the store bridge's idle blocking threads for ten minutes (#1047) (f454954)
- Record ourios.tenant on execute_tool spans (#1050) (df2ee76)
- Export self-telemetry over otlp/http when the protocol env selects http/protobuf (#1045) (4614a73)
- Resolve again when a scan fails over a file set a commit replaced (#1042) (7249af2)
- Roll the compactor with the recreate strategy so two never run at once (#1036) (ec87bed)

### Tests

- Spawn every served-binary test without the ambient otel env (#1049) (4379f7a)

## [0.13.5] - 2026-10-16

### Added

- Skip the artifact read a refresh pass's listing proves unchanged (#1031) (4dd80d7)
- Span the sweep's planning phase as plan partitions (#1029) (a34132a)

### Documentation

- Draft the late-write amendment so a late file stays live (#1033) (89db4cf)
- Correct the plan partitions counts for the one-listing planner (#1035) (3737f9f)
- Skip the artifact read a pass's listing proves unchanged (#1028) (bce1571)
- Plan each tenant from one listing, not a read per partition (#1027) (04c1b74)
- Draft a plan partitions span under the compaction sweep (#1025) (3a919ec)

### Performance

- Plan each tenant from one listing, skip settled partitions (#1030) (8e682da)

## [0.13.4] - 2026-10-16

### Added

- Record the file-set listing and manifest counts on resolve files (#1023) (f265be6)
- Record ourios.tenant on the per-partition compaction metrics (#1022) (92600e7)
- Record client.address, client.port and user_agent.original on http server spans (#1021) (df13f95)
- Span the union-schema footer inference as infer schema (#1018) (21c2115)

### Documentation

- Mark rfc0038.1's query arm green (#1024) (b72dc47)
- Amend §3.7 with an infer schema phase span (#1017) (427ff72)

### Performance

- Plan each tenant once per sweep (#1020) (14abb6c)

## [0.13.3] - 2026-10-15

### Added

- Record ourios.tenant on the ingest logs and derive template_map spans (#1015) (70150a9)

### CI

- Collect coverage through nextest, as the test job runs (#1012) (cfcb58e)

### Fixed

- Record the query endpoint's 400s on query.duration with error.type (#1013) (bbd3d0f)

## [0.13.2] - 2026-10-14

### Added

- Registry description and unit at every ourios.* instrument (#1003) (ce2e366)

### Chore

- Pin ourios-semconv v0.3.18 for metric description and unit constants (#1002) (f25c365)

### Fixed

- Bump rustls to 0.23.46 for RUSTSEC-2026-0346/0347/0348 (#1010) (86904d6)

### Performance

- Read partition manifests concurrently in resolve files (#1011) (fdcad8c)
- Read the union schema's footers concurrently (#1009) (a38ce58)

## [0.13.1] - 2026-10-13

### Added

- Run the template-map refresh task in the served role (rfc 0060 stage 2) (#1000) (29c0c4d)
- Background template-map refresh task (rfc 0060 stage 1) (#997) (cc197c1)
- Span file-set resolution as a query phase (#985) (bbeb537)

### Chore

- Pin ourios-semconv v0.3.17 for the template-map refresh names (#996) (d9d2449)

### Documentation

- Rfc 0060 background template-map refresh (specified) (#994) (1e7cde1)
- Rfc 0033 amendment to announce a binding conflict once (#992) (0475a08)

### Fixed

- Log the withheld detail of a query 5xx as an exception event (#995) (a042b2c)
- Announce a template binding conflict once, not every derive (#993) (ef7ab83)
- Lead put_if_match with the etag spelling that last won (#991) (17cd1a4)

### Tests

- Red, the §5 stubs land, status specified→red (#999) (3b3b55f)
- Land the audit file before the frontier-moved flag (#998) (96c6093)

## [0.13.0] - 2026-10-12

### Added

- Report derive mode and fallback reason (#976) (75bd27d)
- Fold only new audit files when a stale artifact's guard passes (#975) (01fdfe9)
- Persist template-map fold state and publish through unique temps (#974) (eb0b2ed)
- Span the template-map acquisition and add query-phase s3 client spans (#965) (3a8334c)
- Version every meter and tracer scope and set span error status (#963) (9169e20)
- Lower accepted dsl queries to their plan in dsl_parse (#964) (c7611d4)

### Chore

- Update cargo (minor/patch) (#972) (68ae75a)
- Update rust:1.99.0-bookworm docker digest to 114c7a4 (#971) (9ca3e4f)
- Update gcr.io/oss-fuzz-base/base-builder-rust docker digest to 3428d0a (#969) (ee561fd)
- Update github-actions (#970) (b8e5c3b)

### Documentation

- Rfc 0020 amendment for verbatim config scalars (#980) (d8c6a1a)
- Rfc 0033 amendment for a guarded incremental template-map fold (#962) (89bf4fa)
- Add the derive and wait template-map spans to rfc 0038 (#966) (9f3987c)

### Fixed

- Parse the yaml config with a maintained pure-rust parser (#978) (8758721)
- Reject a malformed regex pattern as an invalid query (#961) (7fc73ce)
- Reject text operators on body as invalid until logical-body matching is specified (#960) (bbe90cb)

### Tests

- Spawn the parked task before the runtime metrics register (#982) (c86538c)

## [0.12.3] - 2026-10-11

### Added

- Fuzz the audit reader behind the parquet panic boundary (#958) (5bc2632)
- Fuzz the persisted artifacts read back from object storage (#955) (b05f4e9)
- Make the harness oracles test the §3.1/§3.3 invariants and parser round trips (#951) (8b38e14)
- Export the code under test's own OTel metrics from smoke-fuzz (#946) (5eae153)

### CI

- Consolidate the fuzzing workflows, build once, prune and bound (#950) (8cc0189)

### Fixed

- Turn upstream decoder panics into typed errors (#956) (4562836)
- Reject a snapshot slot type the restore cannot keep (#957) (ff2a2c7)
- Ignore the embedded arrow schema so a corrupt one cannot panic (#954) (fc798bd)
- Give every histogram explicit bucket boundaries (#953) (1f6339d)
- Reject dsl float literals that overflow to infinity (#952) (f8f65d8)
- Ignore blank lines when comparing the default render (#948) (1debab4)
- Register the observable gauges once per provider (#947) (de53f78)

## [0.12.2] - 2026-10-11

### Added

- Record template-map derive cost and per-query reads (#935) (ebd2b40)
- Object-store client, blocking-bridge and async-runtime metrics (#937) (32649a8)
- Add service.version to the telemetry resource (#941) (0baa83f)
- Memory, spill, input-shape and in-sweep progress metrics (#936) (56e5c92)
- Render auth, listener tls, mcp and openfga from chart values (#929) (37a6f3a)
- Report template-binding conflicts from the template-map fold (#931) (b2c41f5)
- Emit the upstream otel process metrics (#930) (31f518e)

### Fixed

- Read bootstrap footers concurrently, show progress, stop on SIGTERM (#933) (bace7c3)

## [0.12.1] - 2026-10-09

### Documentation

- Add a read-only check for pre-0.12 template-id collisions (#922) (7988a98)
- Bound RFC 0036 phase-2 merge memory in bytes (#918) (176ca75)

### Fixed

- Record progress and emit events per committed partition (#914) (2a8fbe2)
- Single-flight the template-map acquisition per tenant (#917) (fb987f6)
- Bound the merge by bytes, not rows (#916) (05e26a4)

### Performance

- Read audit files concurrently in the template-map fold (#915) (8a33796)

## [0.12.0] - 2026-10-06

### CI

- Pin the rust toolchain to 1.99.0 and let renovate bump it (#906) (09e493e)

### Chore

- Pin dependencies (#902) (3945d51)
- Update quay.io/kubescape/kubescape docker tag to v3.0.48 (#905) (93b6bcf)
- Update taiki-e/install-action digest to e407f7b (#904) (e1ec838)
- Update gcr.io/oss-fuzz-base/base-builder-rust docker digest to 4129299 (#903) (f548852)

### Documentation

- Sync RFC 0059 with the implementation's gate round (#913) (18a6942)
- Add rfc 0059, durable template-id allocation (#910) (6d4f986)

### Fixed

- **BREAKING** Allocate template ids from a durable high-water (rfc 0059) (#911) (b2f8a38)
- Prepend the new changelog section instead of regenerating the file (#907) (03c6873)

### Tests

- Red, all nineteen §5 stubs land, status specified→red (#912) (78fdaa3)

## [0.11.2] - 2026-10-02

### Upgrade notes

- **Fixes the idle out-of-memory loop from #895 (part 1).** Compaction no
  longer decodes a whole partition into memory before sorting it. The
  in-memory sort was gated on the partition's *encoded* size (256 MiB),
  so a partition of many small files (e.g. 1,555 files, about 15 MB of
  Parquet) decoded past 1.5 GiB on the first sweep after every start.
  Sort memory is now bounded by an estimate of the *decoded* size
  (64 MiB budget): the sort spills to sorted runs and merges them. Peak
  is the budget plus one input while reading, then (fan-in + 1) × one
  batch while merging, whatever the file count. Output is byte-identical
  and still one file per partition. Partitions that now spill compact
  somewhat slower (about 26% on the 64-file bench). If you disabled
  compaction (`OURIOS_COMPACTION_ENABLED=0`) as a workaround, re-enable
  it; the small-file backlog drains over the next sweeps.
- **Fixes the query out-of-memory from #895 (part 2) / #853.** Deriving the
  template map on a cold or stale cache no longer holds the tenant's
  whole decoded audit history. The fold streams one audit file at a time
  and keeps only the winning event per `(template_id, version)`. Results
  are identical. The derived map is published once a derive completes,
  so later queries and restarts load it instead of re-deriving. Still
  open: a stale map re-reads the full audit history from object storage
  (memory-bounded, but I/O scales with history; #897), and alias events
  plus the freshness listing still grow with the audit set (#853).
- RFC 0036 (write-side layout) is **reopened at `red`**: #895 invalidated
  its memory criterion RFC0036.3. With this release that criterion
  passes again. The RFC returns to `accepted` once the compaction
  benches are re-recorded.

### Documentation

- Reopen RFC 0036 at red with a decoded-row budget for the §3.2 sort (#899) (2cf3632)

### Fixed

- Bound compaction sort memory by decoded footprint (#900) (42a003c)
- Stream the template-map fold so audit history cannot oom (#896) (7999a23)
- Keep clippy green on rust 1.99 (#901) (6eb8642)

## [0.11.1] - 2026-10-01

### Upgrade notes

- **Fixes #892:** v0.11.0 could not restore the miner snapshots it wrote
  itself once a tenant's template tree routed a leaf through a node's
  `<*>` child. That happens after a node collects `max_node_children`
  (default 100) distinct tokens. Every restart then rebuilt the miner
  from the WAL, and templates first seen in already-reclaimed frames
  re-minted (drift).
- **The miner snapshot format is now version 3.** Snapshots record the
  route each leaf took through the tree, and that field is required.
  Every snapshot written by 0.11.0 (format 2) is **discarded once** on
  upgrade (`ourios.receiver.snapshot.discarded`,
  `error.type=unknown_version`, "snapshot format version 2") and rebuilt
  from the WAL that remains. Templates first seen in frames already
  reclaimed get new ids, which the RFC 0010 drift query shows. Snapshots
  written from 0.11.1 on restore normally.
- **Known limitation, by decision:** a WAL root still on the RFC 0052
  legacy branch that restarted on 0.11.0 before its first version-2
  checkpoint has no restorable mark for its tenants, and still refuses
  to start (`LegacyStaleGap`). Roots that stamped a checkpoint under
  0.11.0 are not affected.
- **Restore equivalence:** template-id choice no longer depends on map
  iteration order or history. Convergence lookups and similarity ties
  pick the lowest `template_id`, so a restored miner allocates exactly
  as the live one would have (RFC 0001 §6.9, RFC0050.6 amendments).
- A discarded snapshot's warning now carries the restore error's detail.

### Documentation

- Amend rfc 0001 §6.9 with the leaf wildcard route (#894) (2ee597a)

### Fixed

- **BREAKING** Restore snapshots of trees routed through a wildcard child (#893) (ca237dd)

## [0.11.0] - 2026-09-30

### Security

- Bump rustls to 0.23.45 for **RUSTSEC-2026-0285** (#808) (8db320f)

### Breaking (summary)

- **WAL reclamation (RFC 0052, now `green`).** The WAL now reclaims
  segments behind a publication barrier and a checkpoint, under a
  housekeeping timer. The on-disk layout changes: the new `RECLAIM`
  sidecar, `CHECKPOINT` v2 and `SEGMENT_VERSION` 2 (#821), and the
  RECLAIM slot write moved (#869). Rotation now retries up to a bound and
  then enters a terminal state (#828). There is no migration tooling
  (pre-production layout policy): an existing WAL root opens on the
  legacy branch and upgrades at its first checkpoint.
- **Miner snapshot format v2 (#882).** Snapshots record each tenant's
  own folded horizon. Upgrading **discards every v1 snapshot**. Each
  discard emits `ourios.receiver.snapshot.discarded` with
  `error.type=unknown_version` (#887), and the tenant's miner is rebuilt
  from the WAL frames that remain. If the WAL was already reclaimed past
  a v1 snapshot, templates first seen in the reclaimed frames re-mint;
  the RFC 0010 drift query shows the effect. The v1 snapshot's
  high-water mark is still read, for the legacy stale-gap check only.
  An upgraded root whose WAL has a real gap past it **refuses to start**
  and names the tenant, rather than silently re-minting.
- `recovery::write_snapshots` is removed; `write_folded_snapshots` is the
  only snapshot writer (#882).
- OTLP error responses now carry the `Status` body the spec requires
  (#794).
- The comparative Loki label set is machine-checked per RFC0031.10
  (#797). This is a bench/test contract change only.

### Added

- Green RFC 0052 slice F2 — bounded WAL growth under reclamation (#888) (71173fb)
- Emit an event when recovery discards a snapshot (#887) (908c585)
- Green RFC 0052 slice F1 — crash recovery under reclamation (#886) (595112e)
- **BREAKING** Snapshot v2 with per-tenant folded horizons (#882) (aa8be8c)
- Green RFC 0052 slice E2 — WAL telemetry and registry-named events (#878) (d45543e)
- Green RFC 0052 slice E1 — housekeeping timer and cadence panic policy (#875) (226d479)
- Green RFC 0052 slice D2 — the publisher thread and its respawning lane (#867) (073d1e1)
- Green RFC 0052 slice D — the publication barrier and its checkpoint (#831) (e333b61)
- **BREAKING** Green RFC 0052 slice C — rotation under a bounded retry and its terminal state (#828) (2494114)
- Green RFC 0052 slice B — the segment ledger and the capped housekeeping pass (#823) (ef321d8)
- **BREAKING** Wire the RECLAIM sidecar in and bump three layouts (RFC 0052 slice A2) (#821) (f23615c)
- Add the RECLAIM sidecar codec (RFC 0052 slice A1) (#820) (b3d4db4)

### CI

- Export each profile by name so the bob is not empty (#850) (3e6f6d9)
- Stop exporting containerprofiles the storage API does not serve (#849) (a93b5de)
- Add one-off Kubescape BoB capture workflow (dispatch-only) (#812) (538eede)
- Group the opentelemetry crate family into its own PR (#818) (138acac)

### Changed

- Name cluster imports and move the builder into cluster/build.rs (#868) (9401fd3)
- Move the cluster tests out of cluster/mod.rs and split them by topic (#840) (1abdc21)

### Chore

- Bump the registry pin to v0.2.0 (RFC 0052 names) (#874) (9f9149a)
- Update quay.io/kubescape/host-scanner docker tag to v1.0.78 (#861) (e55aa88)
- Update quay.io/kubescape/http-request docker tag to v0.2.23 (#862) (26307ac)
- Update gcr.io/oss-fuzz-base/base-builder-rust docker digest to 5fc0de2 (#859) (765480f)
- Update github-actions (#860) (ce3dea7)
- Update cargo (minor/patch) (#815) (9d0c460)
- Update codecov/codecov-action action to v7.1.1 (#816) (bd904e2)
- Update gcr.io/oss-fuzz-base/base-builder-rust docker digest to 30133d6 (#813) (8c3dad9)
- Update github-actions (#814) (1870f54)
- Update helm/kind-action action to v1.15.0 (#805) (7464f20)
- Add an rfc-check triage skill (#806) (57780d2)
- Update github-actions (#804) (aa45dd5)
- Update cargo (minor/patch) (#790) (aa9d2b9)
- Update github-actions (#789) (afc6cc7)
- Put an osv-scanner config beside the fuzz lockfile (#785) (e5d343a)

### Documentation

- Flip RFC 0052 to green, moving the PUBLISHED legs to RFC0055.5 (#891) (0bc5d29)
- Narrow 0052's publisher queue to detached partitions only (#876) (ad15c06)
- Amend 0038 with query-phase and object-store client spans (#864) (2e353cf)
- Draft RFC 0058, query resource limits (#863) (bd12642)
- Refresh stale crate-level headers (#855) (1e72757)
- Refresh stale internal docs against code and RFC front matter (#856) (e68ead1)
- Refresh stale user-facing docs from the 2026-09-28 audit (#854) (83a5087)
- Draft meta RFC 0057, move CLAUDE.md to AGENTS.md (#847) (804815e)
- Amend 0052 §3.5/§3.7 figures and record the server-terminal class in 0018 §3.2 (#838) (0e8a193)
- Editorial follow-ups from the RFC 0053 split (#817) (76c6a08)
- Editorial follow-ups from the RFC 0053 split (#811) (9f370f7)
- Draft RFC 0053 — WAL backpressure, with 0054–0056 split out (#802) (87f2a02)
- Draft RFC 0052 — WAL reclamation and quiesce recovery, stage 1 (#798) (cc8c5f8)
- Code of conduct is about the work, and only the work (#788) (77ff550)

### Fixed

- Keep restored snapshot horizons across an idle restart (#881) (dc4d18f)
- Tighten three checks and docs flagged after merge (#879) (17fc6f0)
- Report a terminal rotation before the data sync (#880) (0bdea08)
- Bound stalled and idle listener connections with transport deadlines (#870) (08c698f)
- **BREAKING** Write the RECLAIM slot outside the journal guard (#869) (8b87819)
- Allow the unit-typed tuple gather without the openfga feature (#871) (b9c821b)
- Satisfy a churned-out tenant's reclaim entry by absence (#848) (5b58fe5)
- Run s3 connections on the bridge runtime and cap the idle pool (#866) (53fd0b7)
- List only the query window's partitions and resolve them off the runtime (#858) (62563f3)
- Poll bridged store futures on the bridge runtime, not a thread per call (#857) (f87e29e)
- Retry an unquoted etag swap and surface lost commits (#841) (24fc620)
- Pin the client-cert verifier to the ring provider (#845) (7abbea8)
- Keep a stranded planned row from wedging the reclaim record (#844) (d8c8208)
- Fsync every ancestor directory prepare_root creates (#842) (5738acc)
- Allow clippy 1.98's unused_async_trait_impl on the auth helpers (#839) (705dd9c)
- Bump rustls to 0.23.45 for RUSTSEC-2026-0285 (#808) (8db320f)
- **BREAKING** Carry the Status body OTLP requires on error responses (#794) (91b7792)
- Count a cadence-sweep panic so a dead age sweep is alertable (#795) (aecbb0e)
- Fuzz osv-scanner config is a guarded copy, not a symlink (#787) (64f7870)
- Regenerate fuzz/Cargo.lock in the release commit (#786) (b343143)

### Tests

- Record which loki stream labels the comparative corpus triggers (#843) (6bbf041)
- Red — all fourteen §5 stubs land, status specified→red (#819) (776aa30)
- **BREAKING** Machine-check the comparative Loki label set per RFC0031.10 (#797) (6301aa6)
- Tolerate a post-response reset when reading a raw HTTP reply (#801) (46cdce6)

## [0.10.0] - 2026-09-05

### CI

- Guard the fuzz nightly against drift and the workspace msrv (#780) (a827dae)

### Changed

- **BREAKING** Datafusion 55 / arrow 59 / parquet 59 (rfc 0021 phase 2a) (#773) (c8e9aa7)
- **BREAKING** Delete the RFC 0051 receiver compatibility shims (#769) (9aa71d5)
- Decompose ingest_bound into named phases (#768) (e79cab6)
- Compile.rs becomes plan/ on a &DFSchema seam (#767) (48d3d2a)
- Http auth as a tower layer matching the gRPC one (#766) (e08900f)
- **BREAKING** Move the OIDC and OpenFGA clients to ourios-serving (#763) (03bde8d)
- **BREAKING** Extract shared serving infrastructure (RFC 0051) (#762) (6bc3742)
- Shared BufferedParquetWriter core for data + audit writers (#758) (63011a9)
- Per-section input structs for the config builders (#759) (93d11ff)
- One accessor family decodes for both readers (#757) (56677d3)
- One IngestFailure classification, two thin adapters (#756) (4690cc7)
- One execute_plan; listing-table schema as an argument (#754) (b64781b)
- Cluster.rs becomes cluster/ with plan.rs + persist.rs (#755) (9ebb854)
- Config resolution moves to the config::resolve lib module (#753) (5c546aa)
- One expression of the fresh-leaf retention rule (#752) (9ecd422)
- Lib.rs sheds four modules; audit listing dedup (#751) (d002b3e)
- Compactor.rs becomes the compactor/ directory (#750) (e47ec91)
- Compaction.rs becomes the compaction/ directory (#749) (d84b3cc)
- Drop dead public surface (#748) (9082f88)
- Consume the extracted ourios-semconv registry at a pin (#743) (dcca25d)

### Chore

- Mirror deny.toml's accepted advisories into osv-scanner.toml (#784) (fee37cc)
- Retire red-gate scaffolding the criteria outgrew (#783) (f179d2a)
- Refresh the fuzz lockfile and gate it in ci (#782) (5483b14)
- Update cargo (minor/patch) (#776) (27815d2)
- Group arrow with parquet and hold zstd to parquet's pin (#781) (e9920a2)
- Pin dependencies (#774) (2154962)
- Update otel/opentelemetry-collector-contrib docker tag to v0.160.0 (#777) (4583958)
- Update github-actions (#775) (aed4084)

### Documentation

- Rfc 0046 §7 — record the four resolutions (#772) (fe2b644)
- Rfc 0051 green — all seven criteria pass (#765) (358e732)
- Rfc 0051 — ourios-serving crate extraction (drafted) (#760) (2255b55)
- Rfc 0051 restructured to the house template (e4165c4)
- Auth guide names the tenant out-of-band (RFC 0046) (#744) (a5d7440)

### Fixed

- Override the oss-fuzz nightly that trails the workspace msrv (#779) (c21dacf)
- Bound dsl nesting and drop the untagged predicate node (#778) (dd77e14)
- Dex expiry arm waits on the token's own exp claim (#770) (5c5c7fb)
- Update yanked chacha20 0.10.1 -> 0.10.2 (#761) (256d874)
- Audit decode accepts Utf8View like the data path (#746) (9992222)

### Tests

- Dsl_parse target — the parsers RFC 0015 predates (#771) (4d45d24)
- Env-substitution census over every config leaf (#747) (6d8c3b2)

## [0.9.0] - 2026-08-25

### Added

- Rfc 0050 slice 6a — drift query reports the provenance set (#735) (b0c24dd)
- Rfc 0050 slice 5 — vocabulary pair: registry entries + read-path template string (#734) (b268808)
- Rfc 0050 slice 4 — miner.* config section reaches the receiver (#733) (5cf3457)
- Rfc 0050 slice 3 — ignore/observe/adopt modes, template_adopted audit, processed counter (#731) (d8694e2)
- Rfc 0050 slices 1+2 — upstream grammar/alignment + provenance and associations (#730) (ce9d10c)

### Chore

- Update gcr.io/distroless/static-debian12 docker digest to d75cdd7 (#728) (6770c28)
- Update gcr.io/distroless/cc-debian12 docker digest to e5d81dd (#727) (be6b7be)

### Documentation

- Resolve rfc 0010's §9 gate (accepted); rfc 0002 readability sheet (#742) (be2ba96)
- Flip the completed backlog to accepted (maintainer sign-off) (#741) (32c8046)
- Rfc 0050 upstream-derived templates — green (#739) (95c0e14)
- Rfc 0050 — rejections ride a dedicated processed counter, not parse_failures (#732) (84162c3)
- Rfc 0050 — accept upstream-derived templates; align on log.record.template (#729) (77e947d)

### Tests

- Rfc 0050 — full-record equivalence for .1; counter assertions for .5 (#740) (e57fbe7)
- Rfc 0050 — close the two §5 coverage gaps (RFC0050.1, RFC0050.6 alias) (#738) (5b4e191)
- Rfc 0050 — real drainprocessor pass through the interop harness (#737) (5f7e4b5)
- Rfc 0050 — mixed-stream scenario through the served binary (RFC0050.3) (#736) (b86b2f1)

## [0.8.0] - 2026-08-23

### Added

- Operator verbs are instrumented CLI programs (OTel CLI semconv) (#720) (0761666)
- Rfc 0048 §3.6 deadline event; status green (#719) (25e6fc8)
- Rfc 0048 slice 5 — graph backfill, fenced against erasure (#718) (236cb2f)
- Rfc 0048 slice 4 — graph erase and erasures verbs (#717) (7b02984)
- Rfc 0048 slice 3 — contextual tuples are a sealed carrier (#716) (25e7d84)
- Rfc 0048 slice 2 — graph identity keys are configuration (#715) (9412a68)
- **BREAKING** Rfc 0048 slice 1 — one tenant grammar, verbatim graph objects (#714) (f49493e)
- Rfc 0047 slice 4 — emitter + erasure (RFC0047.10–.11), RFC green (#708) (1139009)
- Rfc 0047 slice 3 — tool gate (RFC0047.9) (#707) (5dadcc2)
- Rfc 0047 slice 2 — planner two-step + visibility (RFC0047.4–.8) (#706) (4452220)
- Rfc 0047 slice 1 — openfga resolver (RFC0047.1–.3) (#705) (0aafcd1)
- **BREAKING** Out-of-band tenancy — RFC 0046 implementation (#702) (5e7b31b)
- **BREAKING** Composite tenant derivation — RFC 0045 implementation (#692) (69f4b3f)

### CI

- An expired SCORECARD_TOKEN must degrade, not 401 the whole run (#725) (611c71a)

### Chore

- Satisfy the lints and rustdoc of Rust 1.98 (#721) (348197a)
- Add the OpenFGA modelling skill (openfga/agent-skills) (#701) (ead5952)
- Update cargo (minor/patch) — futures 0.3.34, rcgen 0.14.9, uuid 1.24.1 (#698) (dbaba69)
- Update rust:1.97-bookworm docker digest to 0e2bcae (#694) (3810bbb)
- Update gcr.io/distroless/static-debian12 docker digest to 6447365 (#691) (e16c0f0)
- Update gcr.io/distroless/cc-debian12 docker digest to 6e1871c (#690) (ba6cc5e)
- Update otel/opentelemetry-collector-contrib docker tag to v0.158.0 (#697) (d5459e9)
- Update github-actions (#693) (6fcf484)
- Update cargo (minor/patch) (#686) (eaa0496)
- Update dependency sigstore/cosign to v2.6.5 (#687) (a2bc540)
- Update rust:1.97-bookworm docker digest to 14bc9c5 (#685) (99804ec)
- Update github-actions (#684) (2a5e986)
- Update cargo (minor/patch) (#683) (1e21e27)
- Update ossf/scorecard-action action to v2.4.4 (#682) (4bf28f5)
- Update gcr.io/oss-fuzz-base/base-builder-rust docker digest to 433319e (#680) (659d81f)
- Update github-actions (#681) (bd7d36c)

### Documentation

- Rfc 0049 — agent delegation, refusing silent impersonation (specified) (#724) (a39a97e)
- Rfc 0047 + 0048 accepted (maintainer sign-off) (#723) (868d179)
- Rfc 0048 — pin the 256-cap semantics; flag streamed-deadline truncation (#712) (e021edc)
- Rfc 0048 — graph operational surfaces (specified) (#711) (a536df7)
- Flip RFC 0046 to green and RFC 0045 to superseded (#703) (a269df8)
- Rfc 0047 review round 2 — in-tree evidence, fga job cwd (25d02eb)
- Rfc 0047 review round 1 — binding, metadata branch, scoped stream (5122ab2)
- Rfc 0047 — in-tree OpenFGA model + .fga.yaml tests, fga CI gate, yaml enum fix (b57f343)
- Draft RFC 0047 — ReBAC resolver (OpenFGA) and graph-fed visibility inside a tenant (bdaaec1)
- Draft RFC 0046 — out-of-band tenancy (#699) (8a0f273)
- Flip RFC 0045 to green — all ten criteria pass (#692) (#695) (fed995a)
- Draft RFC 0045 — operator-configured composite tenant derivation (#689) (24b478d)

### Fixed

- Object cap covers the full type:id string, not the id half (#713) (e01a42d)
- Rfc 0047 erasure read→delete loop; encoded-object real-server test (#710) (0528e1a)
- Rfc 0047 erasure rewrites count as compactions (#709) (5cc0777)

## [0.7.0] - 2026-07-31

### Added

- Promote the OTel GenAI semconv keys alongside the flat set (#679) (54e3d35)
- Agentic VCR capture mode for the demo corpus workflow (#678) (c23c805)
- Two-arm body equality — the template arm (RFC 0044 slice 2) (#672) (752c455)
- Plan-time body-literal candidate matcher (RFC 0044 slice 1) (#671) (f7b0c36)
- Derive event_name from the legacy event.name attribute (RFC 0043 slice 1) (#668) (feb55d5)

### Documentation

- Flip RFCs 0043 and 0044 to accepted — maintainer sign-off (#677) (36e21cd)
- Flip RFC 0044 to green — all nine criteria pass (#676) (f51a6e1)
- Flip RFC 0043 to green — all seven criteria pass (#670) (8a31f61)
- Draft RFC 0043 — event_name from the legacy event.name attribute (#666) (260ad52)
- Draft RFC 0044 — template-aware body equality (closes-by-design #664) (#667) (378eeb0)
- Record RFC0041.5 deferral closed — matrix + typed sums landed (#665) (5dbf502)

### Tests

- Rfc0044.9 property — every mined line findable by its body (#675) (dd5608e)
- Rfc0044.7/.8 pruning fixtures; unwrap the eq arm (slice 4) (#674) (7e3a783)
- Rfc0044.6 — renames and reversions, no alias expansion (#673) (cbc38d2)
- Rfc0043 slices .5/.6 — query end-to-end + keying observable (#669) (6b6d926)

## [0.6.0] - 2026-07-28

### Added

- Promote cost_usd + token counts for the FinOps loop (#646) (44d2046)
- Numeric-class predicates + cast-free aggregation (RFC 0042 slice 3b) (#652) (318e5ff)
- Mixed-schema scans via the §3.3 no-coercion adapter (RFC 0042 slice 3a) (#651) (da13581)
- Typed promoted-attribute config entries (RFC 0042 slice 2) (#650) (2f7a339)
- Typed promotion classes — writer side (RFC 0042 slice 1) (#649) (9bc8436)
- Expose the traces and logs signals, not just metrics (#644) (b807e18)

### Chore

- Update gcr.io/distroless/static-debian12 docker digest to a9fcaed (#658) (f5010bb)
- Update gcr.io/oss-fuzz-base/base-builder-rust docker digest to 574eb28 (#659) (56a0f60)
- Update gcr.io/distroless/cc-debian12 docker digest to e8e7ee4 (#656) (a84e247)
- Pin dependencies (#655) (b5a010c)
- Bump quinn-proto 0.11.14 -> 0.11.15 (GHSA-4w2j-m93h-cj5j) (#648) (5a4681a)

### Documentation

- Flip RFCs 0040, 0041, 0042 to accepted — maintainer sign-off (#663) (b0fb749)
- Flip RFC 0041 to green — plugins shipped, dashboard verified (#662) (4ea4d76)
- Commit the RFC0041.6 FinOps dashboard artifact (#661) (b223917)
- Flip RFC 0041 to specified — Perses first, separate repo (#660) (25f476f)
- Flip RFC 0042 to green — RFC0042.9 verified on live spend (#657) (0607949)
- Draft RFC 0042 — typed numeric promotion (RFC 0022 amendment) (#647) (c017e42)
- Refresh §3 through RFC 0041 (#643) (d38291a)
- Draft RFC 0041 — dashboard datasource plugins (Grafana / Perses) (#640) (3ea7bfe)

### Fixed

- Per-signal OTLP endpoints need explicit /v1/<signal> paths (#654) (1082038)
- **BREAKING** Configure the OTel SDK via verbatim extraEnv, not chart keys (#645) (bb54780)
- **BREAKING** Unspecified severity bypasses a minimum-severity floor (RFC0002.21) (#641) (4bacd20)
- Regenerate THIRD-PARTY-LICENSES.md during release (#639) (a2e61e5)

### Tests

- Compaction re-projects across a re-typing (RFC 0042 slice 4) (#653) (3d6916d)

## [0.5.0] - 2026-07-25

### Added

- Wire ourios-df-otel at the scan_stats call sites (RFC 0040 slice 3) (#634) (dc7eab8)
- Register datafusion.operator.* attributes (RFC 0040 slice 2) (#633) (e7b0617)
- Post-hoc ExecutionPlan -> OTel operator span crate (RFC 0040 slice 1) (#632) (f14e2cc)
- Give /mcp a SERVER span that continues the caller's trace (RFC 0039 slice 3) (#629) (e73b810)
- Continue the caller's trace across the ingest spawn (RFC 0039 slice 2) (#628) (e5b9e6e)
- Continue the caller's trace on the query span (RFC 0039 slice 1) (#627) (8b4edd7)
- Standard HTTP + tenant attributes on the query span (§3.5) (#625) (f4da161)
- Canonical gen_ai.*/mcp.* attributes on MCP tool spans (RFC0038.7) (#623) (ada046b)
- **BREAKING** Per-signal disable via universal OTEL_*_EXPORTER env vars (closes #618) (#621) (a214f5e)
- **BREAKING** Metric export interval via OTEL_METRIC_EXPORT_INTERVAL (part of #618) (#620) (577b8ff)
- **BREAKING** Configure traces via universal OTel env vars (RFC 0038 slice 4 → green) (#619) (abc60a2)
- Align span names to OTel idiom + query/sweep span tests (RFC 0038 slice 3) (#616) (0b1cac4)
- Request-scoped spans on ingest, query, mcp, sweep (RFC 0038 slice 2) (#615) (7332fd3)
- Tracer foundation for self-tracing (RFC 0038 slice 1) (#614) (d431653)
- Sum/min/max/avg scalar aggregation (RFC0002.17-.20) (#609) (702477a)
- Group count by a promoted attribute column (RFC 0037 §3.3) (#601) (3b474d1)
- Observe structured-body size via a histogram (RFC 0037 §3.2) (#600) (be6cbb0)
- Key structured templates on event_name (RFC 0037 §3.1) (#599) (109933a)
- Rfc0036 adaptive compacted row-group threshold (target-K) (#595) (6a4655f)
- Rfc 0036 real-corpus window-materialization before/after (§9.29) (#594) (e52ace7)
- Rfc0036 §7 compacted-threshold tunable seam + sweep (#592) (09cdbb7)
- Rfc 0036 green — window-materialization scanned-count bound (.2) (#590) (5e5aa66)
- Rfc 0036 sorted compaction — run spill + capped k-way merge (.1/.4) (#587) (8329469)

### CI

- Nightly hygiene canary for clippy + advisory drift (#631) (47f6565)

### Changed

- Extract the trace-viewing stack to dev/observability/ (#638) (cbf497c)
- Make the Collector the single OTLP front door (#637) (22ebb05)

### Chore

- Add jaeger-up/jaeger-down/jaeger-env for local trace viewing (#635) (07214fa)
- Promote GenAI attributes in dogfood for native count-by aggregation (#608) (5dd9b93)
- Enable Ourios MCP in dogfood so a source can query its own telemetry (#606) (c411840)
- Just recipes to dogfood OTLP telemetry into a local server (#605) (b1d0fc8)
- Third-party license attribution via cargo-about (#596) (8458bfc)

### Documentation

- Specify RFC 0039 (inbound trace propagation) + 0040 (DataFusion operators) (#626) (66336eb)
- RFC 0038 — self-tracing (specified) (#613) (60f33bb)
- Add 'Observe your coding agent' — the telemetry → MCP loop (#612) (c711799)
- Brand on workload fit, not on being better than others (#611) (de863a3)
- Show the Ourios brand mark at the top (#610) (a60390d)
- RFC 0037 → green — all five §5 scenarios pass (#602) (fcea44a)
- Specify RFC 0037 — GenAI / structured-event log handling (#598) (a117d59)
- Adopt DCO sign-off + enforcing CI gate (#597) (028d369)
- Accept RFC 0031/0034/0036 + correct the §9.28 row-cap finding (#593) (d3b4324)
- Validate — in-repo before/after (1.43×) + baseline no-regression (§9.26/§9.27) (#591) (b402ce5)
- Roadmap to 2026-07-21 (rfc 0034-0036) + rfc 0031 validated (#585) (e4112e2)
- RFC 0036 — write-side layout: compacted clustering + row-group sizing (#584) (5f5af1b)
- §9.24 — authoritative comparative rerun, all frozen gates pass (#583) (cc8e3dd)
- Adopt the e2 mark — sail + mirrored log-line wind (favicon, landing page) (#582) (380661c)

### Fixed

- Let the MCP query_logs tool run count aggregations (#607) (e7d941f)
- Lenient shim strips null-valued AnyValue fields (upstream #3603 case) (#604) (e8d26e8)
- Byte-scale bucket boundaries for structured-body-size histogram (#603) (743b6cc)
- Quiesce in-flight sweep publishes before stamping the high-water (#578) (#581) (9deecb1)

### Tests

- RFC0040.6 unsampled-path guard + flip RFC 0040 to green (#636) (84c8a42)
- Assert the caller's sampling decision governs (RFC 0039 slice 4) (#630) (7e89677)
- Global-tracer span tests for RFC0038.1 MCP arm + RFC0038.3 (#617) (59f718c)
- Rfc 0036 green — no read-path or schema regression (.5) (#589) (b5def9b)
- Rfc 0036 green — compaction properties preserved (.3) (#588) (02de0fe)
- Red — all five §5 stubs land, status specified→red (#586) (d99e5fd)

## [0.4.0] - 2026-07-21

### Added

- Rfc 0035 green — receiver.encode_workers config + default pool wiring (468ecf7)
- Rfc 0035 green — submission under the gate + encode-drain-and-flush barrier (ab4f8fc)
- Rfc 0035 green — bounded encode pool + queue-depth instrument (cd036fc)
- Rfc 0035 green — ordered-phase capture + concurrent sink emit (e8419b6)
- In-process multi-tenant soak load (--tenants N) (#570) (bc92ce8)

### Documentation

- §9.23 asserting soak — enact rfc 0034 d1 recast, rfc 0035 green (#580) (b32edbc)
- Unlink private append_off_lock from emit_concurrent rustdoc (a38a465)
- Configuration — receiver.encode_workers (RFC 0035) (f2c85a9)
- Rfc 0034 — status specified (follow-up to #575) (#576) (22d3bbd)
- Rfc 0034 — d1 re-scope on measured premises (#575) (b6be711)
- §9.21 + §9.22 — in-process ceiling, profile, design a a/b (#574) (5d1fbe2)
- Rfc 0035 — name the bit-partitioned u64 as design b's cheaper shape (#573) (66d1ca3)
- Rfc 0035 — ingest concurrency (relax global miner serialization) (#572) (9ad3158)

### Fixed

- Rfc 0035 review fixes — capture-slot unwind safety, honest barrier docs (#579) (d2c622e)

### Tests

- Rfc 0035 green — §5 acceptance suites (.1/.2/.5) (0b6f112)

## [0.3.0] - 2026-07-20

### Added

- RFC 0009 D1/D2 sustained-ingest soak harness (#558) (0979d14)
- Per-role ServiceAccounts — least-privilege IAM seam (IRSA) (#556) (780114e)
- Rfc 0031 §7 — freeze M_L4 on the L2 shape (#548) (0a0c0ca)
- RFC 0031 — record per-pair completeness as a results artifact (#540) (fe82f42)
- RFC 0031 L4 — wire into the live dispatch loop (#536) (0706b7b)
- RFC 0031 L4 harness — aggregation pair, matrix parser, param picker (#534) (44c292e)
- Rfc 0002 green — l4 validation error contract (.14) (#535) (2b46313)
- RFC 0002 green — count-by execution with param(n) and bucket(w) (#533) (b089313)
- Rfc 0031 §7 — m_l2 unfrozen and asserting per rfc 0033 (run #21) (#528) (7faec23)
- RFC 0033 v2 — zstd artifact at the v2 key, publish-outcome labels (#522) (02d622e)
- RFC 0032 green (correctness + descriptions) — .3/.4/.5/.6 (#519) (77ae4b4)
- Rfc 0032 green (resource) — query-schema resource + config threading, .1/.2 (#518) (e1ef0e2)
- RFC 0033 green (observability) — lookup-outcome telemetry, .7 (#513) (707950d)
- RFC 0033 green (comparative) — cold-vs-warm acquisition, .6 (#512) (c43d5cb)
- RFC 0033 green (freshness) — cached read path + write-through, .2/.4/.5 (#511) (8fd8e1d)
- RFC 0033 green (publish) — atomic template_map publish, CAS + tear safety (#510) (3aefac6)
- RFC 0033 green (artifact) — template_map format + one-scan dual fold (#509) (a63f04d)
- RFC 0031 — frozen gates asserted; scenarios .2/.4/.7/.11 green (#506) (01303e4)
- RFC 0031 — latency_p50 channel (RFC0031.7 becomes measurable) (#495) (13087bd)
- RFC 0031 — selective-resource window diagnostic pair (#493) (844d413)
- Rfc 0031 — l1 template-lookup pair (second must-win candidate) (#492) (fddd68d)
- RFC 0005 §3.6 — bloom filters on trace_id and span_id (#489) (44296d2)
- RFC 0031 — L3 trace-correlation pair (first must-win class beyond L2) (#487) (aeb52b7)
- RFC 0031 — honest total-bytes accounting (count + materialize + registry) (#482) (afb1fb3)
- RFC 0031 — floor-direction gate for L6/L7 reporting (#481) (cf79b3d)
- RFC 0031 — three-point selectivity curve in the indicative run (#480) (5190021)
- RFC 0031 — storage-side Loki bytes (conservative metric) (#479) (b05fc86)
- RFC 0031 — indicative comparative run + dispatch workflow (#474) (2ce2c6a)
- RFC 0031 — L-gate must-win math + §7 margins as config (#473) (a9c2137)
- Rfc 0031 — bytes-read measurement channel (§3.6) (#472) (d535099)
- RFC 0031 — Loki container integration, RFC0031.1 green (#471) (b26fb7b)
- RFC 0031 — Loki query-response parser (RFC0031.1) (#470) (2e0c918)
- RFC 0031 — registry-bearing comparative store (RFC0031.1) (#469) (05ea638)
- RFC 0031 — Ourios-side query extraction (RFC0031.1) (#468) (99929b2)
- RFC 0031 — result-set equivalence comparator (RFC0031.1 core) (#467) (b6a1c8d)
- Harvest miner §3.1 counters into the results (#446) (#458) (7059e85)
- Rfc 0030 green (served .8) — served end-to-end over TLS (#454) (788d84d)
- Redefine C2 gate as per-service (#444) (#451) (b257c9a)
- Rfc 0030 green (querier) — TLS on the querier + MCP surface (#450) (1bfb7f3)
- Rfc 0030 green (reload) — hot cert reload without restart (#449) (0ad6856)
- Rfc 0030 green (acceptor) — gRPC + HTTP listeners over TLS (#447) (ff71eb1)
- Per-service C2 decomposition + v8 B2 pricing (#444) (#445) (abd9108)

### Build

- Bump Helm chart appVersion in the release recipe (#569) (a4a290d)

### CI

- Pin the container rustup install by hash (#553) (918769b)
- Retire self-hosted coverage badge; wire codecov test analytics (#552) (77771b8)
- Upload lcov to codecov (informational) (#551) (9fafedd)
- Era-adaptive corpus capture — k6 knobs beside locust (#547) (6dd83a2)

### Changed

- RFC 0031 — split the comparative harness + dispatch class filter (#542) (9ec0111)

### Chore

- Update rust:1.97-bookworm docker digest to 77fac8b (#565) (ead1f27)
- Update gcr.io/oss-fuzz-base/base-builder-rust docker digest to a427e73 (#561) (3c05cb6)
- Update gcr.io/distroless/static-debian12 docker digest to 61b7cce (#560) (15140f4)
- Update gcr.io/distroless/cc-debian12 docker digest to 7ee09f3 (#559) (e7c4198)
- Update cargo (minor/patch) (#566) (5242ab2)
- Update github-actions (#562) (7236154)
- Update cargo (minor/patch) (#505) (891efe4)
- Hold rand at 0.8.x — rides the p256/rustcrypto 0.14 lift (#530) (445510a)
- Update gcr.io/oss-fuzz-base/base-builder-rust docker digest to 90232e3 (#503) (64dde51)
- Hold p256 at 0.13.x until jsonwebtoken moves to rustcrypto 0.14 (#525) (14a8f86)
- Hold reqwest at 0.12.x until datafusion 55 (rfc 0021 phase 2) (#524) (fcb9335)
- Update taiki-e/install-action digest to 43aecc8 (#500) (b314b02)
- Update gcr.io/oss-fuzz-base/base-builder-rust docker digest to 6a1d899 (#497) (3e22246)
- Pin dependencies (#496) (27940f9)
- Update oss-fuzz base-builder-rust digest (#463) (6f20eae)
- Refresh production image base layers (rust 1.97, distroless digests) (#462) (df37cec)
- Update jsonschema to 0.47.0 (#461) (575a8f7)
- Update cargo (in-range patch/minor) — bytes, rmcp (#460) (82894d8)
- Update github-actions (codeql-action, taiki-e/install-action) (#459) (ce85b4a)
- Update sigstore/cosign-installer to v4.1.2, pin cosign v2.5.2 (#216) (#457) (ac80275)
- Replace abandoned serde_yaml with serde_yaml_ng (#216) (#456) (098f0cd)

### Documentation

- §9.20 — baseline-class D1 capacity probes (single-tenant ceiling) (#568) (9bc6879)
- §9.19 — first D1/D2 soak record (#564) (f3918cf)
- Workload-fit positioning — when to choose Ourios, and when not (#557) (a313031)
- Add URLs to bestpractices reporting justifications (#554) (86d9f32)
- Rfc 0022 green -> validated on the §9.9 + §9.11 evidence (#545) (f0d5fea)
- §9.17 — L4 frequency-aggregation measurement record (#544) (20b3b9f)
- Refresh glossary hazard count + roadmap.md to 2026-07-15 (#537) (c30986a)
- RFC 0002 amendment — param(n), bucket(width), aggregation execution criteria (#531) (35c201b)
- Rfc 0033 green — corpus arm measured (#21) and asserting (#23), §9.16 (#529) (f0965d5)
- Rework both front doors — README and the book introduction (#527) (d79634b)
- Rfc 0033 §5.6 amendment — corpus ratio gate 1/10 → 1/2 per run #21, §9.15 record (#526) (544c1f0)
- Rfc 0032 green — all six §5 scenarios discharged (#523) (a925d70)
- RFC 0033 §3.2 amendment — compressed artifact encoding (run #20 answer) (#521) (ae5cebd)
- Rfc 0033 green→red — run #20: .6 corpus arm undischarged, §9.14 record (#520) (1fdbd27)
- Rfc 0032 specified — §5 criteria declared complete (#516) (74b8ca3)
- Rfc 0032 drafted — query-schema + cost-model resource for the mcp surface (#515) (7c949d1)
- Rfc 0033 green — all seven §5 scenarios discharged (#514) (ff67d03)
- Rfc 0033 drafted → specified (#507) (f653617)
- Rfc 0031 §3.6/§7 — precision follow-up to the freeze merge (#504) (ceb8817)
- RFC 0031 §7 — partial calibration freeze (M_L1/M_L3 @10 storage, F_L6 @3 latency) (#502) (fc31a8d)
- RFC 0031 §9.13 comparative entry draft (runs #8–#18) — maintainer-gated fold-in (#494) (b6a139b)
- RFC 0005 §3.6 amendment — blooms on trace-context ids, with measured evidence (#491) (30525c8)
- RFC 0033 drafted — cached template-map artifact (#484) (136b9d1)
- RFC 0031 — comparative evaluation vs Loki (specified) (#464) (a71cbe1)
- Accept RFC 0019 — storage-backend selection (#455) (3d889a1)
- Reconcile §9.12 with the resolved #444 decision (#452) (19886b9)
- §9.12 — otel-demo v8 capture gates (C1 PASS, C2 FAIL) + calibration manifest (#443) (a99a496)

### Fixed

- Silence unused_async on authenticate without oidc (#563) (50339e9)
- Accept proto3-JSON unset AnyValue on the OTLP/JSON paths (#550) (07c75c1)
- Rfc 0031 — query ingesters regardless of range age (l3 flicker diagnosed) (#490) (93bb4a3)
- RFC 0031 — salvage per-pair reports + L3 timeout diagnostics (#488) (6e91c0e)
- RFC 0031 — raise Loki's internal gRPC cap (single-line inflation) (#478) (6604b0c)
- RFC 0031 — 1.5 MB flush cap (Loki inflates OTLP internally) (#477) (e6a4352)
- RFC 0031 — byte-capped Loki push batching (run #2 finding) (#476) (045e40e)
- RFC 0031 — generalize the pair picker (v8 has no ERROR logs) (#475) (01069ad)

### Performance

- Late materialization — page-selective reads on the materialize scan (#486) (b608176)
- Rfc 0031 — elide the count scan when materialization is complete (#485) (e44e978)

### Tests

- RFC 0031 — backdated wide-range Loki interop arm (#541) (f9b6afe)
- RFC 0031 L4 — property tests for the margin comparator (#539) (9ca8feb)
- Red — L4 amendment stubs land (RFC0002.12–.16) (#532) (d8512b0)
- Red — all six §5 stubs land, status specified→red (#517) (a58f422)
- Red — all seven §5 stubs land, status specified→red (#508) (b49758e)
- RFC 0031 — pin promoted service.name column + pruning behavior (#483) (818395d)
- Red — §5 stubs land, status specified→red (#466) (2daf0bf)
- Real OTel Collector → Ourios over TLS + OIDC (#453) (8390da1)
- Rfc 0030 green (mTLS) — RFC0030.4 require-and-verify (#448) (eadc78a)

## [corpus/otel-demo-v8] - 2026-07-09

### Added

- Rfc 0030 green (config) — *_tls blocks, preflight, plaintext warning (#442) (8b7c5de)
- Static-musl variants on distroless/static + scratch (#263) (#439) (938e186)

### CI

- Dispatchable chart-publish workflow (#438) (3d42f06)

### Documentation

- Rfc 0030 specified — tls/mtls on the data-plane listeners (#440) (dc64aff)
- Show the topology diagram on artifact hub (#437) (0bf0805)
- Artifact hub badge (#436) (470ef7a)

### Tests

- Red — all nine §5 stubs land, status specified→red (#441) (425b96c)

## [0.2.1] - 2026-07-08

### Fixed

- Re-include the DSL grammar the mcp server embeds at compile time (#434) (06e16f6)

## [0.2.0] - 2026-07-08

### Added

- Honour the macos_full_fsync knob via rustix (#430) (2e12290)
- Rfc 0029 green — dex end-to-end acceptance and status flip (#426) (69400a8)
- Rfc 0029 green (query/mcp binding) — one resolver on every surface (#425) (a2602fc)
- Rfc 0029 green (ingest binding) — async auth layer on both listeners (#424) (bb02d91)
- Rfc 0029 green (verifier) — local OIDC JWT verification (#423) (3c8a715)
- Rfc 0029 green (config) — auth.oidc section, coexistence rules, oidc-only enforced (#422) (095e891)
- Rfc 0027 green resource — the dsl grammar (RFC0027.6) (#415) (a0fca77)
- Rfc 0027 green tools — query_logs, list_templates, template_drift (#414) (a8ba334)
- Rfc 0027 green transport — /mcp behind querier.mcp.enabled (#413) (94743ff)
- Rfc 0026 green d — rejection telemetry + denial audit (#409) (e0cb265)
- Rfc 0026 green c — query-path authn + tenant gate (#408) (529a575)
- Rfc 0026 green b2 — ingest authn + tenant binding (#398) (7cabed1)
- Rfc 0026 green a — the token store (RFC0026.1) (#390) (a0cb122)
- Rfc 0025 green c — permanent-error quarantine; RFC green (#386) (a1257cf)
- Rfc 0025 green b — rendering distinguishes absent from empty (#381) (1971712)
- **BREAKING** Rfc 0025 green a — body_kind ordinal 2 for absent bodies (#380) (eb28c7c)
- Green — P4 query oracle + adversarial umbrella (#369) (b255df0)
- Green — P1/P2/P3 pipeline properties + canonical decode fix (#363) (563f540)
- Rfc 0024 green — --calibrate pass discharges §5.1/.2 (#361) (6b696e4)
- Rfc 0024 green slice — the ourios-testgen generator crate (#360) (c199701)
- Rfc 0023 green pt2 — parse-failure reason telemetry (RFC0023.6) (#355) (19e0886)
- Rfc 0023 green pt1 — bounded template memory (RFC0023.1–.5) (#354) (d171457)
- Rfc 0022 green pt4 — storage.promoted_attributes config plumbing, status → green (#348) (6e3301b)
- Rfc 0022 green pt2 — promoted predicate compile (RFC0022.3/.4/.6) (#346) (d4eb729)
- Rfc 0022 green pt1 — promoted attribute columns in the writer (#345) (30d0daf)
- One RFC 0005 decoder — delete the RFC 0017 duplicate (rfc0021.4) (#340) (69117e9)
- **BREAKING** Upgrade to datafusion 54 / arrow 58 — one arrow across the workspace (#339) (6ee5e2f)
- Strict registry-backed log events + weaver live-check CI gate (#335) (552d350)

### Build

- Line-tables-only debuginfo for the dev profile (#373) (1a4db29)

### CI

- Attach oci annotations to the multi-arch manifest list (#428) (20fea99)
- Publish the helm chart as an oci artifact on ghcr (#364) (#431) (f6de5b4)
- Pin the cargo-dist installer downloads by hash (#366) (#429) (c8dbf94)
- Rfc 0028 slice 5 — nextest runs the workspace suite (#406) (c1c5ec7)
- Verify the cargo-cyclonedx installer by pinned sha256 (#370) (acc7c61)
- Weekly deep run at elevated proptest cases (#371) (9feef6f)
- Migrate workflow actions off the deprecated node20 runtime (#305) (#342) (de52ce8)

### Changed

- **BREAKING** Rfc 0028 slice 3 — miner tunables extract to ourios-config (#405) (adb1cbd)
- Rfc 0026 green b1 — token store moves to ourios-core (#395) (a000daa)

### Chore

- Artifact hub metadata + appVersion for the first chart publish (#432) (4ef45a2)
- Update dependency ubuntu to v24 (#392) (fcd5a70)
- Update rust:1.96-bookworm docker digest to a339861 (#388) (a054129)
- Hold the arrow family at 58.x until DataFusion 55 (#396) (7ce71b4)
- Update rust crate jsonschema to v0.46.10 (#391) (f86aae1)
- Update github-actions (#387) (b7a6ee3)
- Don't digest-pin the chart's default image tag (#389) (0a466ed)
- Update gcr.io/oss-fuzz-base/base-builder-rust docker digest to 0ca3a7a (#385) (6f55a03)

### Documentation

- Getting-started section for the deployment types (#427) (eeedd13)
- Rfc 0029 specified — §5 acceptance criteria (#420) (47fa28f)
- Rfc 0029 — oidc bearer layer (issuer-agnostic, dex-validated), drafted (#419) (877f0df)
- Rfc 0026 + 0027 accepted — maintainer sign-off 2026-07-07 (#418) (6fc8859)
- Rfc 0026 + 0027 validated — served-binary + independent-client run (#417) (87d6eb2)
- Rfc 0027 green — all seven scenarios discharged (#416) (4c62d55)
- Rfc 0027 §5/§6 — mcp query surface specified (#411) (c79b474)
- Rfc 0026 green — all seven scenarios discharged (#410) (df7d864)
- Rfc 0028 green — all five scenarios discharged (#407) (ea798a2)
- Rfc 0028 §5/§6 — build-feedback program specified (#397) (4e0966b)
- Rfc 0028 — build-feedback program (drafted) (#383) (d22c0cc)
- §5/§6 land, status drafted → specified (#376) (8449dcc)
- §5/§6 land, status drafted -> specified (#377) (acd8272)
- Rfc 0026 authn/tenant binding + rfc 0027 mcp query surface (#374) (083ea96)
- Rfc 0025 — absent-body representation (rfc 0005 amendment) (#372) (97258de)
- Top up bestpractices.json — the ten criteria the 93% run surfaced (#368) (90ddae2)
- Maturity artifacts — maintainers, adopters scaffold, bestpractices.json (#367) (b4ceb4a)
- Rfc 0024 — otlp-envelope property testing (rfc 0006 amendment) (#358) (6870d29)
- §9.11 — authoritative 16 GiB B1/B2 + RFC0023.7 pass; rfc 0023 red→green (#356) (c7ea8c6)
- Rfc 0023 — bounded template memory (rfc 0001 amendment) (#352) (77851ed)
- §9.9 — indicative ci-runner B1/B2 rerun post-RFC 0022 (#349) (d8a9ede)
- Rfc 0022 — queryable attribute columns (rfc 0005 amendment) (#343) (2f22c96)
- DataFusion / Arrow upgrade, phased behind upstream (RFC 0021, drafted) (#337) (f769d5d)

### Fixed

- Busiest-template picker skips NO_TEMPLATE (#357) (167ecc5)
- Skip template-snapshot capture in the query-store builds (#351) (6e05cb8)

### Tests

- Red — all seven §5 stubs land, status specified→red (#421) (7cb852e)
- Red — all seven §5 stubs land, status specified→red (#412) (48bc4d8)
- Rfc 0028 slice 2e — 3 test binaries fold into one harness (#404) (08912b7)
- Rfc 0028 slice 2d — 8 test binaries fold into one harness (#403) (2618c3c)
- Rfc 0028 slice 2c — 11 test binaries fold into one harness (#402) (928dbc1)
- Rfc 0028 slice 2b — 17 test binaries fold into one harness (#401) (cc3ce1b)
- Rfc 0028 slice 2a — 19 test binaries fold into one harness (#400) (36f28ff)
- Rfc 0028 slice 1 — 27 test binaries fold into one harness (#399) (24c2c7c)
- Red — all five §5 stubs land, status specified -> red (#379) (180132d)
- Red — all seven §5 stubs land, status specified -> red (#378) (4e676d4)
- Calibration manifest for the otel-demo-v7 release (#375) (c8005ae)
- Red — all seven §5 stubs land, status drafted→red (#359) (8a01c6a)
- Red — all seven §5 stubs land, status drafted→red (#353) (2eb892d)
- Streaming corpus store builds + opt-in log4j severity (#350) (2655bac)
- Rfc 0022 green pt3 — pruning + promoted-set drift (RFC0022.5/.7) (#347) (3f08632)
- Red — all seven §5 stubs land, status specified→red (#344) (df879d3)
- Rfc 0021 phase 1 green — live lockfile gate + discharged markers (#341) (e47b525)
- Rfc 0021 red — §5 stubs + the pre-upgrade parquet fixture (#338) (b543309)

## [corpus/otel-demo-v7] - 2026-07-02

### Added

- Dogfood our own logs over OTLP (tracing → OTel Logs signal) (#334) (f4da8e5)

### CI

- Fix release publishing (GH_REPO) + publish-only recovery path (#336) (c8e2ea2)

### Documentation

- Finish #177's doc sweep — Ourios-canonical, not OTLP-canonical (#333) (e15a0e8)

## [0.1.1] - 2026-07-02

### Added

- Configure via a mounted RFC 0020 config file (--config) (#328) (6bd76d6)
- Rfc0020 green pt4 — credential-literal enforcement + §3.5 hygiene (#327) (f822b5e)
- Rfc0020 green pt3 — --config CLI wiring + file→ServerConfig map (#326) (034b47f)
- Rfc0020 green pt2 — YAML schema + scalar-value substitution walk (#325) (c527361)
- Rfc0020 green pt1 — env-substitution resolver (#322) (d0d6b22)

### CI

- Attach .intoto.jsonl provenance bundles as release assets (Scorecard Signed-Releases) (#332) (ec134e7)
- Attest global artifacts (SBOMs, installer, source) + doc release verification (#329) (cedef37)
- Ingest via telemetrygen (gRPC) + assert body reconstruction in the deploy smoke test (#319) (697b771)
- End-to-end deploy smoke test on an ephemeral kind cluster (#318) (05d42b0)
- Build arm64 on a native runner instead of QEMU (#317) (3b815e4)

### Chore

- Accept quick-xml DoS advisories RUSTSEC-2026-0194/0195 (no upstream path) (#330) (44cc4f7)

### Documentation

- Configuration file — YAML + env substitution (RFC 0020, specified) (#320) (0bf67ff)

### Tests

- Rfc0020 red — config-file §5 stubs + status (#321) (88fbe1f)

## [0.1.0] - 2026-06-29

### Added

- Generate a SCHEMA_URL constant from the registry manifest (#316) (47b8431)
- S3-native Helm chart for the RFC 0019 split topology (#304) (5a5b1ed)
- Explicit OURIOS_S3_* S3 credentials (RFC 0019 §9 / RFC0019.8) (#307) (69a5e18)
- OURIOS_COMPACTION_ENABLED to disable a pod's compaction sweep (#303) (e15d264)
- Migrate the compaction audit sink onto the Store seam (RFC 0019 slice 2d) (#299) (5cd5b21)
- Run the receiver data write path on the resolved Store (RFC 0019 slice 2c) (#298) (63cb4ad)
- Migrate the compactor onto the Store seam (RFC 0019 slice 2b) (#297) (b1a22be)
- Store-backed Writer + Reader ctors for the RFC 0019 compactor (#294) (46a9f57)
- Store sized listing + blocking delete for the RFC 0019 compactor migration (#293) (71e440e)
- Migrate the audit + scan read paths onto Store (rfc0019 2a) (#292) (cad889a)
- Add AuditReader::open_bytes for the RFC 0019 Store read path (#291) (428f825)
- Store listing wrapper for the RFC 0019 querier/compactor migration (#290) (dcf8917)
- Rfc0019 green .1/.6/.7 — StoreConfig seam + backend selection (#289) (dade7a9)
- Querier OTel metrics + flip RFC 0016 green (rfc0016 .6) (#285) (699bfb4)
- Env-gate the querier role + compose with the receiver (rfc0016 green .5/.7) (#284) (c788f9f)
- Query endpoint handler — POST /v1/query (.1-.4) (#283) (70b1f7a)
- LogRow + QueryResult.records (RFC 0017 green) (#277) (5d548b0)
- Query-time body rendering (LogBody three zones) (#275) (93a66bf)
- Derive_template_registry from the audit stream (#274) (aa90d4c)
- Audit leaf creation via TemplateChange::Created (#273) (443066c)
- Rfc0018.5 green — non-finite doubles round-trip; RFC 0018 green (#271) (dcff67e)
- Rfc0018.3 green — transient ingest failures map to retryable codes (#270) (5504e21)
- Rfc0018.6 green — preserve out-of-range severity + error.type (#269) (5065763)
- Rfc0018.1/.2 green — persist scope attributes + schema_url (#268) (8fda0ab)
- Rfc0018.4 green — event_name DSL filter (#267) (f548858)
- Ingest + sink metrics for perf observability (#247) (0d2074f)
- Wire the RFC 0014 data write path live (rfc0013 green .6) (#245) (ad7b102)
- Rfc0014 green pt1 — ParquetRecordSink + flush policy (#243) (5661984)
- Manifest compare-and-swap publish (rfc0013 green .3/.4) (#239) (24db263)
- Migrate the writer to buffer-and-put on the Store seam (rfc0013 green) (#236) (806595a)
- Implement the S3 / S3-compatible Store backend (rfc0013 green) (#235) (3d3454c)
- Route the manifest through the object-store seam (rfc0013 green) (#234) (30a6efc)
- Route reader through the object-store seam (rfc0013 green) (#233) (651aa24)
- Rfc0013 green — buffer-and-put encode/decode + store round-trip (#232) (650d193)
- Rfc0013 green — store local I/O surface (put/get/delete) (#231) (f7a2e13)
- Rfc0013 red — store module skeleton + §5 ignored stubs (#230) (eb0caea)
- Reclaim crash orphans + RFC0009.4 crash-recovery test (#206) (9c418b6)
- Batched-fsync group commit (#191) (38b40ce)
- WAL segment rotation + rotation-triggered snapshot cadence (#188) (8c2c28c)
- Snapshot restore v2 — per-tenant restore + startup recovery driver (#187) (6649d34)
- WAL checkpoint — durable sidecar, retain-floor housekeeping, offset sink (#186) (e9322ed)
- Alias-index write path v1 — events persisted, map derived (#184) (fa646a3)
- Effective-timestamp column + windowing fallback (RFC0005.13) (#179) (6f7d845)

### Build

- Single-source the workspace version + add release recipes (git-cliff + cargo-dist lockstep) (#315) (9a32bfa)

### CI

- Run the RFC 0019 localstack S3 tests in the s3-integration job (#300) (1e6c251)
- Adopt cargo-dist for signed binary releases (#262) (69b1207)
- Add signed multi-arch container image (#260) (ce42e1d)
- Run fuzz.yml on schedule + dispatch only, not per-PR (#257) (4b12667)
- Give Scorecard a PAT to read branch-protection rules (#253) (ccedb59)
- Add CodeQL static analysis (SAST) for Rust (#252) (0f77836)
- Scope workflow write tokens to the job, not top level (#251) (57aba55)
- Add on-demand ingest_write_path + recovery bench workflow (#249) (d3f2cae)
- Free runner disk space before heavy cargo builds (#244) (39c51c2)
- Deploy docs to Pages on push to main (§6.7 gate cleared) (#227) (5d94cb1)
- Restrict github-action automerge to digest-only (#218 follow-up) (#222) (9861806)
- Consolidate renovate config to .github/, automerge low-risk dep updates (#218) (06f46f1)
- Add cargo-deny supply-chain gate (advisories, licenses, bans, sources) (#213) (2165f6c)
- Run coverage on main pushes only, not PRs (dedup the test run) (#212) (8893dd6)
- Sha-pin actions, least-privilege tokens, add renovate (openssf scorecard) (#211) (efe043a)
- Deny rustdoc breakage — workspace lints + a cargo doc job (#175) (073c7ee)

### Chore

- Hold object_store at 0.13.x until DataFusion upgrades (#313) (c6617c1)
- Update actions/checkout action to v7 (#311) (713487c)
- Update gcr.io/oss-fuzz-base/base-builder-rust docker digest to 253eff2 (#308) (a564b90)
- Update github-actions (#309) (c93d18d)
- Osv-scanner ignores for thrift + quinn-proto advisories (#296) (f2c29be)
- Pin dependencies (#278) (fb313c2)
- Update rust docker tag to v1.96 (#281) (4592882)
- Update cargo (minor/patch) (#280) (f8af2e4)
- Update github-actions to 9e1e580 (#279) (6639f9e)
- Update rust crate prost to v0.14.4 (#220) (7f65f2e)
- Update rust crate opentelemetry_sdk to v0.32.1 (#219) (0fee5d1)
- Update rust crate chrono to v0.4.45 (#215) (f2587ea)
- Update ossf/scorecard-action action to v2.4.3 (#214) (0da8b6d)
- Gitignore .env (local secrets file) (#196) (3f3c987)
- Drop stale leaf retained-body-count comment (#195) (c54530d)

### Documentation

- Explicit OURIOS_S3_* credential env keys (RFC 0019 §3.4 + RFC0019.8) (#306) (113cbb1)
- Storage-backend selection RFC 0019 (specified) (#287) (f0c808f)
- OTLP log-spec compliance amendments (#265) (dc366f6)
- Add read-time template registry & query rendering (specified) (#264) (8d8cade)
- Add query-serving-endpoint RFC (specified) (#259) (51d55f6)
- Add fuzzing-harness RFC (specified) (#254) (dbed6fa)
- §9.8 — baseline ingest/recovery + real-corpus A1/C1/C2 + B1/B2 (#250) (f369fb9)
- Advance ingest write path to specified (#241) (a261dc3)
- Ingest write path — record sink & flush policy (drafted) (#240) (d83d518)
- Advance object-storage backend to specified (#229) (ef22095)
- Object-storage backend (S3-compatible) — drafted (#228) (14f4b03)
- Flip compaction to validated (D2/D3/B2-post on baseline, §9.7) (#226) (8b857c5)
- Flip audit-stream/drift queries to green (§5 RFC0010.1-.8 pass) (#221) (88b3432)
- Flip compaction to green (§5 RFC0009.1–.6 pass) (#210) (9fd7521)
- Refresh stale CLAUDE.md status banner (informal meta: waiver) (#205) (bd05edf)
- Align §1 thesis sentence + README with the pillar-#2 reframe (#204) (0d9aa4f)
- Enact RFC 0012 — §2 pillar-#2 is a logical 50–200×, not byte-level (#203) (7f9e57d)
- Draft meta-RFC for CLAUDE.md §2 pillar-#2 wording (#202) (42cad6e)
- Refresh §3 current-state to the shipped stack (#201) (96c4d83)
- Reframe A1 as a diagnostic, not a gating thesis-gate (RFC 0011) (#200) (6a871db)
- Accept RFC 0001, RFC 0008, and RFC 0011 (#199) (b2e4b6e)
- Flip status to validated (#198) (46da33d)
- Record authoritative baseline C1/C2 on HDFS_v1 (§9.6) (#194) (ae217f6)
- RFC 0011 — re-scope A1 (template-mining compression is logical, not byte-level) (#193) (9a57ace)
- Advance RFC 0001 and RFC 0008 to green on the maturity ladder (#192) (8569fab)
- Defer the RFC0008.5 corruption audit event to system-scoped audit (#189) (76e9e03)
- Specify snapshot restore v2 — offset sink, retain floor, recovery driver (#185) (f75d001)
- Alias events in the audit stream + v1 reader-side map derivation (#183) (fa66a6a)
- Reflect the implemented state + live status badges (#181) (42a7aa0)
- Authoritative baseline results; rfc 0007 validated (#182) (8171422)
- Record the ~1GB A1/C1/C2 + first B1/B2 readings; RFC 0007 stays green (#180) (656986a)
- Effective-timestamp fallback for windowing + the stored column (#178) (407c12a)

### Fixed

- Persist miner template audit events from the receiver (#302) (#312) (18eccac)
- Exact f64 canonical round-trip via serde_json float_roundtrip (#176) (e29231b)

### Tests

- RFC 0019 localstack S3 e2e (.2–.5) + flip RFC 0019 green (#301) (75f0139)
- Rfc0019 red — storage-backend selection §5 stubs + status (#288) (f1ff7c0)
- Red — §5 query-endpoint stubs + status (#282) (2fb278b)
- Red — §5 registry/rendering stubs + status (#272) (c231efa)
- Rfc0018 red — §5 OTLP-compliance stubs + status (#266) (39e769a)
- Add ClusterFuzzLite continuous fuzzing + coverage (rfc0015 phase 2) (#258) (a2d1fb7)
- Add smoke-fuzz CI workflow + seed corpora (rfc0015 green) (#256) (250a6fe)
- Add cargo-fuzz targets + wal fuzzing feature (rfc0015 red) (#255) (df629cf)
- Ingest write-path criterion benches (#248) (244eece)
- Rfc0014 green .5 — crash no-loss (real SIGKILL) (#246) (0d4e2c3)
- Rfc0014 red — §5 ingest-write-path stubs + status (#242) (e92c7af)
- Green RFC0013.1 + .7 via a testcontainers + LocalStack CI lane (#238) (b33bff1)
- Green RFC0013.2 + .5 local acceptance scenarios (#237) (3bc1223)
- B2-post-compaction query-latency comparison (RFC0009.7) (#225) (4d52288)
- Band-scale baseline mode for d2/d3 compaction bench (#224) (a4bcbb3)
- D2/d3 compaction throughput + small-file-collapse bench (RFC0009.7) (#223) (c968bd6)
- Rfc0005.6 row-group sizing test, flip rfc 0005 to green (#217) (768f256)
- Mis-partitioned input aborts, not merged (RFC0009.5) (#209) (ee48ef1)
- Union-schema merge across an amendment (RFC0009.6) (#208) (e261c36)
- RFC0009.1 small-file count collapses under compaction (#207) (ecea311)
- Make RFC0008.8 latency test deterministic via virtual clock (#197) (cf3b58b)
- Flip RFC0008.1/.3/.4/.5/.9 acceptance arms (#190) (be77456)

## [corpus/otel-demo-v6] - 2026-06-10

### Added

- Template-tree snapshot format + v1 full-replay recovery (RFC0001 §3.5) (#170) (03a55cb)
- Structured-body short-circuit + canonical render (RFC0001.9) (#167) (04cd107)
- Drift query over the audit stream (RFC 0010, H5.3) (#165) (3e588df)
- Reader render emits body+RetainedVerbatim for lossy rows (H7.3) (#163) (523adaf)
- Expose the ourios.miner.* §6.8 telemetry via the weaver registry (#160) (aa4b903)
- Expand resolves_to via the alias map (RFC0002.9) (#154) (d8a6651)
- Add the operator-driven alias map + audited alias events (RFC0001.12-.16) (#153) (2e4704c)
- Yaml-embeddable queries + structured-surface JSON schema (RFC0002.10/.11) (#149) (f225be9)
- Compile the DSL IR to the execution layer (RFC0002.1/.3/.4/.5/.6) (#146) (1d40c8a)
- Parse the DSL string + structured surface to one IR (RFC0002.2/.7/.8) (#145) (396af2c)
- Serve the OTLP receiver role — RFC0003.16 green (#141) (614adf6)
- Add the OTLP/gRPC LogsService listener (RFC0003.11/.15) (#136) (11a8eea)
- Add the OTLP/HTTP listener (RFC0003.13/.14 + .11 HTTP arms) (#135) (3c0dcda)
- Add the WAL-before-ack ingest pipeline (RFC0003.1/.12) (#134) (19e05d0)
- Tenant derivation + fan-out (RFC0003.3/.4) (#133) (8a890fc)
- Materialize LogRecord into OtlpLogRecord (RFC0003.7–.10) (#132) (5ae5435)
- Add OTLP/JSON decode + RFC0003.6 (encoding-rule conformance) (#131) (10c2fc5)
- Add OTLP wire-decode layer + RFC0003.5 (protobuf equivalence) (#129) (7667e36)
- Implement sync + replay — crash recovery §6.3/§6.6 (#123) (077332b)
- Add the ourios.compaction.backlog observable gauge (RFC 0009 §3.6) (#122) (ad9c18b)
- Time-windowed b2/otel-demo arm measuring partition pruning (#118) (d0f50f5)
- Partition-level time pruning (RFC 0007) (#117) (8a3788d)
- Add the B1 predicate-pushdown bench + zstd|grep reference (#115) (166662b)
- Add severity_text predicate for the B1 level filter (#114) (69befe2)
- Add compaction io + H4 file-size telemetry (RFC 0009 §3.6) (#113) (f6e6ace)
- Add the ourios-server binary running the compaction role (#112) (12fc507)
- Add a durable audit sink over the §3.7 Parquet stream (#111) (a4e52b9)
- Emit a compaction audit event per committed sweep (#110) (f77767c)
- Add AuditPayload enum + route compaction events to the audit stream (#109) (909428c)
- Instrument the compaction sweep with RFC 0009 §3.6 metrics (#106) (e1e7ca9)
- Generate ourios-semconv constants crate via weaver forge (#105) (8f9e16c)
- Scaffold ourios-telemetry crate (OTLP MeterProvider bootstrap) (#104) (9470cca)
- Scaffold crate + background compaction runner (RFC 0009 §3.2) (#101) (ce38e55)
- Add compaction candidate planner (RFC 0009 §3.3) (#100) (2c1b2f9)
- Add sealed-partition compaction module (RFC 0009) (#97) (ea1f98f)
- Resolve partition files through the RFC 0009 manifest (#96) (cb0810a)
- Add B2 query-latency criterion bench (synthetic + otel-demo) (#92) (c94be49)
- Prove B2 — template-exact work tracks result, not corpus (slice 3) (#89) (d0bceb9)
- Extract row-group pruning stats from DataFusion — B1 live (slice 2) (#88) (532a98d)
- Execute minimal tenant/time/template queries via DataFusion (slice 1) (#87) (b287e0c)
- Scaffold ourios-querier crate — RFC 0007 red gate (#86) (767d01a)
- Make Parquet ZSTD level configurable for the A1 codec sweep (#84) (0bfc63c)

### CI

- Expose otel-demo failure feature flags in the corpus capture (#172) (7dbaa07)
- Add query-bench workflow for the B1/B2 query-results artifact (#119) (0e4fefd)
- Add informational cargo-llvm-cov coverage job (#98) (14af485)

### Documentation

- Reconcile §6.4 — canonicalisation happens at ingest (#174) (dc9d809)
- Pin the §6.9 snapshot format + recovery as local-disk, per-tenant (#169) (6337eeb)
- Pin the structured-body canonical encoding as an ourios-local rule (#166) (a6e8561)
- Audit-stream queries + template drift surface (#164) (d733287)
- Define the §6.6 reader-render contract + lossy warning marker (#162) (202f088)
- Advance RFC 0002 + RFC 0007 to green (#155) (af1c3cd)
- Specify the operator-driven alias-index write path (#151) (d9f0d66)
- Specify the query DSL — Branch B, surface β (#143) (acd6f1f)
- Advance status specified → green (RFC0003.16 landed) (#142) (2d2af25)
- Resolve §9 (process model + partial success) + add RFC0003.16 (#139) (31c6455)
- Advance status specified → green (#138) (9bc4e2a)
- Specify §5 G/W/T scenarios + OTel enrichments — drafted → specified (#127) (b695560)
- Amend §3.7/§3.8 for compaction audit events (#107) (6caee22)
- Realign §6.8 telemetry export to OTel SDK + OTLP (#103) (ce28ee5)
- Define compaction telemetry per OTel semantic conventions (#102) (b37d0a0)
- Enable mdbook-mermaid so RFC diagrams render (#99) (2c21307)
- Advance to specified with the manifest approach (#95) (83939c0)
- Draft background compaction RFC (#93) (2781d4c)
- Draft querier — DataFusion execution frontend for the logs DSL (#83) (c7f0a57)
- Record first A1/C1/C2 results — scale + codec sweep (§9.1) (#85) (5304482)

### Fixed

- Raise the capture job ceiling so long captures survive (#173) (31a5181)
- Query the corpus tenant in b2/otel-demo (was always empty) (#116) (6a70866)

### Tests

- Land RFC0001.10 (ts preserved) + §3.7.3 (per-ResourceLogs tenant), relocated (#168) (484f8f3)
- Prove template_id spans versions + ignores aliases (RFC0001.5/.6) (#161) (7dd1e74)
- Flip H5.2 — slot type-set growth bumps version + emits TemplateTypeExpanded (#158) (5b336ba)
- Flip H1.2 — lossy-zone match keeps a fresh leaf + retains body (#157) (c33bb33)
- Lock (severity_number, scope_name) template keying (H1.4/H1.5/RFC0001.11) (#156) (834c8c3)
- Add the RFC 0001 alias write-path red gate (RFC0001.12-.16) (#152) (72a2982)
- Add the RFC 0002 red gate — DSL acceptance stubs (#144) (3405048)
- Add the RFC0003.16 red-gate stub + scenario prose polish (#140) (3aa4b5a)
- Land rfc0003_2 crash-before-ack — RFC 0003 fully green (#137) (77d809f)
- Red-gate the OTLP receiver — rfc0003.1–.15 acceptance stubs (#128) (d49bf0a)
- Land rfc0008_2 crash-recovery via real SIGKILL harness (#126) (fa6b302)
- Compaction atomic-publish / no-torn-read test (RFC0009.3) (#121) (86ab128)
- Proptest the compaction row-conservation invariant (RFC0009.2) (#120) (5ade02a)
- Cover forward-compatible reads across heterogeneous schemas (RFC0007.4) (#91) (3839118)
- Cover no-DataFusion/arrow/SQL-leakage boundary (RFC0007.3) (#90) (1196bb0)

### Bench

- Wire B1/B2 real-corpus arms + bench-time corpus staging (#171) (da4da0e)

## [corpus/otel-demo-v4] - 2026-05-31

### Added

- Freeze demo corpus as a release asset + wire bench capture: otel-demo (PR-N4) (#79) (85f311a)

## [corpus/otel-demo-v1] - 2026-05-31

### Added

- Make load-generator user count tunable to scale corpus (PR-N3.5) (#78) (1e3a4d4)
- Add OTel Demo corpus capture workflow (PR-N3) (#73) (02f33ad)
- Wire telemetrygen OTLP capture into bench.yml (PR-N1) (#70) (4cd216a)
- Add Wal::append + frame format §6.2.2 (PR-M5) (#69) (dd0c0c6)
- Add Wal::open + segment header layout (PR-M4) (#68) (2215aec)
- Ourios-wal crate red-gate stubs for RFC0008.1-.9 (PR-M2) (#66) (0c2c770)
- Restore OTLP envelope 1:1 mapping + kvlist fixture (PR-L2) (#63) (3dabe02)
- Implement RFC 0005 §3.3 canonical-JSON encoding (PR-L1) (#62) (618d8c2)
- Add OTLP/JSON corpus loader — RFC 0003 §6.5 MVP path (PR-K2) (#58) (0118322)
- Close RFC 0006 — reproducibility + mismatch diagnostics, flip to green (PR-J4) (#56) (9c3e66d)
- §9 benchmarks.md results appender (PR-J3) (#55) (a9cc4ec)
- Land C2 template-count convergence (PR-J2) (#54) (2877230)
- Clap CLI + JSON results-file writer (PR-J1) (#53) (b75b81c)
- Land A1 compression-ratio measurement (PR-I2) (#52) (d1f4045)
- Land C1 reconstruction-rate measurement (PR-I1) (#51) (a6e89a4)
- Red-gate test stubs and rfc 0006 status bump (PR-H2) (#50) (f4bb48f)
- Scaffold ourios-bench crate (PR-H1 of RFC 0006) (#49) (6d56236)
- Audit-stream writer/reader (PR-G) (#46) (55d8730)
- Reader with §3.9 contract + RFC0005.1/2/3/4/9/11 (PR-F) (#45) (59e127a)
- Writer + partition derivation + RecordBatch builder (PR-E2) (#44) (4206d59)
- Extend MinedRecord with the OTLP-envelope fields (PR-E1) (#43) (8662a43)
- Scaffold ourios-parquet with RFC 0005 schemas (PR-D) (#42) (dc973c5)
- H7.1 reconstruction property test against corpus (PR-C) (#40) (d100e99)
- §6.5 OVERFLOW marker + per-parameter byte-limit enforcement (closes Phase 1) (#39) (61b2405)
- Per-tenant config overrides + prefix_depth tunable (RFC 0004 impl) (#38) (0e192a0)
- Reconstruct() + tokenizer NUL + params alignment (PR-B-2 of §6.6) (#35) (aa94f9b)
- Mask-emit positions enter leaf as Wildcard from creation (PR-B-1) (#34) (529d607)
- Typed wildcard slots + TemplateTypeExpanded emitter (PR-B-0) (#33) (2d3837f)
- Mined-record schema + emission scaffolding (PR-A of §6.6) (#31) (548195d)
- Three-zone confidence + parse-failure floor (#30) (2359d9c)
- Widen step + audit emission + best-candidate selection (#29) (6fec688)
- Consume OtlpLogRecord with body_kind fork (#28) (d5a7083)
- Introduce OtlpLogRecord with AnyValue body (#27) (af9ab18)
- Route MinerCluster through Drain tree + sim_seq exact-match (#19) (1cd0d45)
- Add Drain prefix tree skeleton (RFC 0001 §6.2 step 3) (#17) (0c16e33)
- Add sim_seq + confidence_ratio (RFC 0001 §3.2, §6.3) (#15) (d1a7077)
- Add MinerCluster — flips §3.7.1, §3.7.2 (#13) (1dc9ec1)
- Add MinerConfig — flips §3.1.1, §3.2.1, §3.2.2 (#11) (e0aa71b)
- Add mask() — RFC 0001 §6.2 step 2 (#10) (af46c91)
- Implement tokenize() — RFC0001.3 (first red → green step) (#8) (c166a60)

### CI

- Add corpus_dir input to bench.yml (PR-K3) (#60) (3cc985b)
- Add on-demand thesis-gate bench workflow (PR-K1) (#57) (738e6ff)
- Add PR title lint, advisory commitlint, and release workflow (00fd7e0)
- Fix workflow parse failure; land workspace stub + toolchain pin (979ebe7)
- Pre-crate Layer 0 + Layer 3 — CI workflow and justfile (349bd0e)

### Changed

- Split MaskTag from ParamType for exhaustiveness (#12) (17953a3)

### Chore

- Add ourios-miner crate with §5 acceptance stubs (specified → red) (#7) (69eed13)
- Add ourios-core skeleton (#3) (1bd0e59)
- Add git-cliff, commitlint, committed, and renovate config (7275482)
- Add GitHub community config (8d439af)

### Documentation

- Specified → red (PR-M3) (#67) (03c7d2b)
- Specified — formal §5 acceptance criteria (PR-M1.1) (#65) (33482bc)
- Draft write-ahead log RFC (drafted, PR-M1) (#64) (afc4af5)
- Add RFC 0006 — bench harness (A1 / C1 / C2) (#48) (7c808c3)
- Refresh §3 — Phase 2 closed, Phase 3 unblocked (#47) (8390295)
- Add RFC 0005 — Parquet storage (schema, writer, audit stream) (#41) (be1bff5)
- Add RFC 0004 — configuration policy (tunables vs invariants) (#37) (2a027cd)
- Capture Perses dashboard integration as deferred capability (#36) (5215a32)
- Extend §5 with OTLP-receiver acceptance criteria (#25) (5a5c389)
- Add §10 open question on first-class OTel query dimensions (#26) (22702ff)
- Draft RFC 0003 — OTLP receiver (#24) (7b26ae7)
- Rewrite §6.2 algorithm for the OTLP body.kind fork (#23) (7c1be70)
- Split OTLP scope — record shape in MVP, wire endpoints post-MVP (#22) (f690ded)
- Amend §6.1 to align record schema with OTLP LogRecord (#21) (3507918)
- OTLP log-format gap analysis (Half 1 investigation) (#20) (8f3ab3e)
- Add §6.2 "Tests are specifications" bullet (#18) (bf3de01)
- Add docs/roadmap.md — current state to MVP path (#16) (0ac445b)
- Clarify template_id allocator scope (PR #13 driver) (#14) (a443b52)
- Patch §§6.4, 6.7, 6.9, 9 with event-storming deltas (#9) (42be82a)
- Add §5 acceptance criteria (drafted → specified) (#6) (eea1ae2)
- Fill in drafted-bar content for the template miner (#5) (dde4864)
- Apply RFC maturity-model amendments (#4) (9161557)
- Add verification process spec (#1) (f054047)
- Add community health files (02842c3)
- Add forward-looking H8 (dedup under drift) and agent-friendly DSL question (8e5dfc9)
- Write hazards.md and glossary.md (resolve broken cross-refs) (ff459af)
- Align CLAUDE.md with present-day repo (meta-RFC informally waived) (b50067d)
- Stop cropping the "confidence" label in fig-3 (84eed86)
- Give lecture SVGs a light canvas so they read on dark themes (1558451)
- Replace ASCII figures with SVG; document diagram conventions (46b4b1a)
- Render math notation via MathJax (d267169)
- Align mdBook config with 0.5.x; bump CI pin to match local (55e0c5d)

### Fixed

- Filter collector + load-generator noise from demo corpus (PR-N3.4) (#77) (7b2234e)
- Bypass frontend-proxy, drive frontend directly (PR-N3.3) (#76) (22ac807)
- Gate demo capture on frontend-proxy readiness + slice steady state (PR-N3.2) (#75) (e3fa3ad)
- Bind-mount a writable capture dir for the demo collector (PR-N3.1) (#74) (b08b177)
- Move collector config out of workflows/ + unthrottle telemetrygen (PR-N1.2) (#72) (d132e25)
- Bump pinned OTel toolchain to v0.153.0 (PR-N1.1) (#71) (4ba907c)
- Handle Body::Structured records in harness + C1 (PR-K4) (#61) (f48c16d)
- Tighten OTLP-loader consistency surface (PR-K2.1) (#59) (106ae5c)


