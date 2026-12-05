# REST API compatibility matrix

This matrix tracks public v3 wire compatibility independently of UI support. The pinned Restreamer UI traces are historical evidence. Castvane’s own UI is the supported UI.

The behavioral reference is the Go `vod` commit [452e9429](https://github.com/KingIronMan2011/restreamer-core/tree/452e9429c1fd7e1a90d75ed12883171ecabd80eb). The route inventory comes from its HTTP registration and handlers. The Phase 1 fixtures were independently authored from source inspection and an isolated Go instance. UI pins are listed in [BOOTSTRAP.md](BOOTSTRAP.md).

## Discovery, authentication and configuration

All JSON successes use `application/json`. Clients send `Authorization: Bearer <JWT>` with the access token unless the row says otherwise. They send `Content-Type: application/json` on JSON writes. Discovery, login and refresh use no query parameters. Castvane honors `apidomain` on delegated management reads that check an API policy. IAM account routes use `domain` for account-level policy checks. Neither query-string session tokens nor Basic authentication authorize management API calls.

| Method and path | Request and authorization | Success | Error and availability |
| --- | --- | --- | --- |
| GET `/ping` | Public, no body | 200, bytes `pong`, `text/plain; charset=UTF-8` | Independent of auth and state |
| GET `/api` | Public or optional bearer | 200 discovery document | 401 invalid or expired bearer, 403 wrong token purpose or disallowed network |
| POST `/api/login` | Local JSON with string `username` and `password`, or an Auth0 access bearer when federation is enabled | 200 object with string `access_token` and `refresh_token` | 403 invalid credentials or malformed request, 429 rate limited with `Retry-After`, 503 if Auth0 keys are unavailable |
| GET `/api/login/refresh` | Refresh bearer, no body | 200 object with string `access_token`, no refresh field | 401 invalid or expired bearer, 403 missing token or access token used as refresh |
| GET `/api/v3/config` | Access bearer or explicitly permitted legacy bypass | 200 configuration envelope | 401 invalid or expired bearer, 403 absent credentials or policy failure |
| PUT `/api/v3/config` | Same auth, writable API, partial JSON configuration with integer `version` 1, 2 or 3 | 200 JSON string `"OK"` | 400 invalid syntax, field type or schema version. 409 validation map. 404 in read-only mode. 413 above the JSON request limit |
| GET `/api/v3/config/reload` | Same auth, writable API | 200 JSON string `"OK"` | 404 in read-only mode, 409 if the listener cannot bind. Applies reloadable state and updates `loaded_at` |
| GET `/api/swagger/index.html`, `/api/swagger/doc.json` | Access bearer or legacy bypass | 200 HTML landing page or OpenAPI 3.1 JSON | Same auth policy as configuration. Rust additionally redirects `/api/swagger` and `/api/swagger/` to the index |

General failures are objects with integer `code`, string `message` and a `details` array of strings (empty when no public detail is available). Examples include `403 Forbidden` with `["access denied"]`, `["invalid username or password"]`, or `["invalid token"]`. Malformed input details are intentionally generic and do not echo the submitted JSON. Configuration conflicts have the separate legacy object-of-string-arrays shape, keyed by dotted configuration field. Process and configuration JSON bodies are capped at 128 KiB and return a 413 envelope above that limit. Rust adds `X-Request-ID`, `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`. Overloaded or timed-out requests have 503 or 408 envelopes.

### Discovery and tokens

The minimal response contains `app` (always `"datarhei-core"`), `auths` (array of strings), and `version.number` (application major formatted as `major.0.0`). `auths` includes `"localjwt"` when local credentials exist and Auth0 tenant descriptors when federation is enabled. The full response adds these fields.

| Field | Type and presence |
| --- | --- |
| `id`, `name` | String. Omitted in minimal discovery |
| `created_at` | RFC 3339 string for service startup. Omitted in minimal discovery |
| `uptime_seconds` | Nonnegative integer since startup. Omitted in minimal discovery |
| `version.number` | Application semver. Independent of v3 |
| `version.repository_commit`, `repository_branch`, `build_date`, `arch`, `compiler` | Build strings, omitted in minimal discovery. Build date is empty and commit is empty when unavailable |
| `resources` | Object, omitted in minimal discovery. Boolean `is_throttling`, numeric `ncpu`, `cpu_used`, `cpu_limit`, `cpu_core`, `memory_used_bytes`, `memory_limit_bytes`, `memory_total_bytes`, `memory_core_bytes`, array `gpu`. Castvane populates CPU and memory data when available. For device inventory and optional counters use `GET /api/v3/resources` |
| `capabilities` | Versioned Castvane extension, present in both forms. See the contract below |

HS256 JWTs carry string `iss` (`datarhei-core`), `sub` (local account username), `usefor` (`access` or `refresh`), and `jti` (UUID). Integer `iat` and `exp` use Unix seconds. Integer `exi` is lifetime in seconds, 600 or 86,400 by default. Both lifetimes are configurable. Rust adds a string `generation` claim for credential revocation. Existing installations must log in again when moving between Go and Rust. The UI caches and reuses the same refresh token until it expires.

### Castvane UI discovery contract

Start with `GET /api`. Check `capabilities.product == "castvane"`, `capabilities.schema_version == 1`, and `capabilities.api_version == 3`. Use `capabilities.api_prefix` for versioned REST calls and `auths` to select a login flow. An older response without this extension has no Castvane discovery contract. The legacy `app` value stays `datarhei-core` and the application version is independent of the discovery schema and REST API versions.

| Capability | Meaning in schema 1 |
| --- | --- |
| `configuration`, `process_engine`, `media`, `graphql` | The node exposes the corresponding API surface. |
| `configuration_write` | The API is configured to accept writes. Caller permissions still apply. |
| `local_login` | A local credential is provisioned. |
| `clustering` | This node is started in cluster mode. |
| `playout` | Live playout controls are available. Currently false. |
| `transports.rtmp`, `transports.rtmps`, `transports.srt`, `transports.http_flv` | The corresponding transport was initialized on the node. These flags describe availability, not health, credentials, or encrypted playback support. |

Use the presence of `id` to distinguish full from minimal discovery. Check `/readyz` and the authenticated diagnostics for current health. Ignore unknown fields within schema 1 so future additive features can appear without breaking older clients. The [OpenAPI discovery schema](../src/api/openapi.rs) describes the same response.

### Configuration schema

GET returns `created_at`, `updated_at`, `loaded_at` RFC 3339 strings, a `config` object, and `overrides` as an array of dotted field names, possibly empty. The PUT body is the inner configuration object. The table groups fields by type and links to the independently authored [default document](../src/config-defaults.json) for every nested field and default.

| Configuration section | Shape and effect |
| --- | --- |
| Node | `version` integer, `id`, `name`, `address`, `created_at` strings, `update_check` boolean. ID and timestamps are generated. Update checks are deferred |
| `log`, `db`, `host` | Log level string, topic string array and line count integer. DB directory string. Host names string array and auto-detection boolean |
| `api` | `read_only` boolean. HTTP/HTTPS allow and block arrays of CIDR strings. Nested auth booleans `enable`, `disable_localhost`, username/password strings, JWT secret string, and Auth0 settings with tenant objects. HTTP and HTTPS policy, local JWT and optional Auth0 exchange are active |
| `tls`, `compress` | TLS listener and certificate settings are active, including local ACME HTTP-01. Legacy response compression settings are retained without an equivalent configurable middleware |
| `storage` | Disk, memory, cache, S3, CORS and MIME mapping settings are active. Provider coverage is recorded in the media status |
| `rtmp`, `srt`, `ffmpeg`, `playout` | FFmpeg and FFprobe selection, RTMP/RTMPS, SRT, process settings and secrets are active. Live playout requires the reference FFmpeg extension and returns 501 for an enabled known input |
| `debug`, `metrics`, `sessions`, `service`, `router`, `resources`, `cluster` | Metrics, viewer sessions and node resource controls are active. Legacy Go profiler, external service, bundled UI serving and Raft settings have no runtime equivalent |

Omitted fields are preserved. JSON null on scalar and nested struct fields leaves the value unchanged. A null array clears the stored value. GET renders cleared arrays as `[]`, with the Auth0 tenant list retaining its nullable representation. Map values are merged and unknown struct members are ignored. The default route map is empty. Null clears a map. Empty credential fields on a GET are redactions. A blank API password on PUT preserves the current hash. TLS, RTMP, SRT, service and S3 credentials are redacted at the HTTP boundary. Environment secrets do not appear in the override list as values.

Schema 1 uses the RTMP listener as the TLS address when TLS is enabled. Migration sets the plain RTMP port to one less than the TLS port. Schema 1 and 2 use a disk cache extension array, migrated to `storage.disk.cache.types.allow`. Schema 3 uses `types.allow` and `types.block`.

## UI initialization by pin

All five clients call `GET /api` and use presence of an instance ID to tell full discovery from login-required discovery. They restore a cached session through `GET /api/login/refresh`, send the refresh token in the bearer header, and use `exi` to schedule renewal. Local login uses the same JSON and token fields on all five. Automated browser observations are recorded below. Owner acceptance remains open.

| UI pin | Core / FFmpeg version checks | Initialization differences |
| --- | --- | --- |
| v1.0.0 `07996860` | Core ^15 or ^16, FFmpeg ^4.1 | Loads config, skills, then process metadata. Older client uses RTMP and HLS configuration |
| v1.8.0 `3d9d663e` | Core ^16.11, FFmpeg ^5.1 | Same discovery, login and core initialization routes |
| v1.14.0 `c1a9c715` | Core ^16.11, FFmpeg ^5.1 or ^6.1 | Same core initialization and additional protocol channel calls |
| Upstream HEAD `7164b38c` | Core ^16.11, FFmpeg ^5.1 or ^6.1 | Same protocol calls and core initialization as v1.14 |
| Owner main `69feb33c` | Core ^16.11, FFmpeg ^5.1/^6.1/^7/^8.1/^9 | Pre-checks Core version inside initialization before loading config, process metadata, then skills. Additional protocol and filesystem views |

The first admin/dashboard calls beyond discovery and auth are configuration, skills and `GET /api/v3/process` with metadata filtering. Further dashboard pages use global `restreamer-ui` metadata, session collectors, files, reports, logs and process state. The media player can call `GET /api/v3/widget/process/{id}` independently of the management page. Castvane reports its own application version. `GET /api/v3/skills` reports the installed FFmpeg and FFprobe capabilities. The production browser check still prevents the verified upstream pins from reaching dashboard configuration.

## Browser observations and route coverage

Run the unchanged pinned fixtures with the [browser harness](UI_REGRESSION.md).

The process, media and operations rows are available with the limits recorded in [Phase 2](PHASE_2_STATUS.md), [Phase 3](PHASE_3_STATUS.md) and [Phase 4](PHASE_4_STATUS.md). Cluster and GraphQL coverage is described in the sections below. Paths in this table are relative to `/api/v3` unless the row specifies another base.

| Phase | Method and path groups | Reference contract and conditions |
| --- | --- | --- |
| 2 | GET `/skills`, `/skills/reload`, `/process`, `/process/{id}`, `/process/{id}/{config,state,report,probe}`, `/report/process` | FFmpeg inventory, process list and per-process state/probe/report data. Process list supports `id`, `reference`, `filter`. Report search uses query filters |
| 2 | POST `/process`, `/process/{probe,validate}`. PUT/DELETE `/process/{id}`. PUT `/process/{id}/{command,report}` | JSON process definitions, command object and report changes. Admin mutations gated by read-only mode |
| 2 | GET `/metadata[/{key}]`, `/process/{id}/metadata[/{key}]`. PUT corresponding keyed paths | JSON metadata scoped to Core or process; unknown key/process can return 404 |
| 3 | GET `/fs`, `/fs/{storage}`, `/fs/{storage}/{path}`. HEAD file path. PUT `/fs` and file path. DELETE folder listing or file | Storage discovery, list and filter by `pattern`/sort, raw file contents, downloads and mutations |
| 3 | GET `/rtmp`, `/rtmp/channels`, `/srt`, `/srt/channels`. PUT protocol `/disconnect` | Channel information and disconnect operations for enabled listeners |
| 3 | GET `/session`, `/session/active`, `/widget/process/{id}`. PUT `/session/token/{username}` | Session summaries including the `collectors` query, revocable media authorization tokens and player-facing data. Managed users can request tokens for themselves with a session write grant in the selected `domain` |
| 3 | GET `/process/{id}/playout/{inputid}/{status,reopen,keyframe/*,errorframe/encode}`. POST/PUT playout `errorframe/*`. PUT playout `stream` | Status, reopen, source switching, and current keyframe image with Castvane FFmpeg 9.1. Error-frame operations return 501. |
| 3 | GET/HEAD media mounts `/{path}`, `/memfs/{path}`, configured S3 mounts. Optional write methods and configured HTTP-FLV mount | Byte ranges, MIME and cache headers. Optional `filename` query affects downloads. HLS playlists and segments, DASH manifests and segments, and `token` query for media session authorization |
| 4 | GET `/iam/me` and `/iam/user[/{name}]`. POST `/iam/user`. PUT `/iam/user/{name}[/policy]`. DELETE `/iam/user/{name}` | Current caller profile and scoped account administration. Cluster deployments resolve these routes against replicated accounts. The optional `domain` query selects the acting IAM domain. Delegated changes require an IAM write grant and are limited to ordinary accounts with policies within the caller’s authority. Configure Auth0 subject bindings through the v3 configuration API |
| 4 | GET `/alias`, `/alias/rule`, `/zone[/{id}]`. POST/PUT aliases and zones. DELETE alias rule or zone | Routing/zone inventory and mutation |
| 4 | GET `/log`, GET/POST `/metrics`, POST `/events`, `/events/log`, `/events/media/{type}`, `/events/process`. Unversioned optional GET `/metrics` | Logs, metrics descriptors and series with `[unix_seconds, value]` samples, Prometheus integration, and bounded event subscriptions |
| 5 | GET `/cluster`, `/cluster/{healthy,snapshot,deployments}`. GET and applicable mutations under `/cluster/{process,node,iam,alias,zone,fs,db,events}`. PUT `/cluster/{transfer/{id},leave,reallocation}` | Conditional cluster control plane and replicated entities. Separate cluster service `/v1/*` is evaluated in Phase 5 |
| 6 | GET `/api/graph`, POST `/api/graph/query` | Playground and GraphQL JSON request with `query`, optional `operationName` and `variables`. GraphQL field-level coverage tracks the underlying features in Phases 2–5 |

`/api/v4` is reserved and contains no endpoints.

## Phase 3 media routes

See the [media API matrix](PHASE_3_STATUS.md#rest-api) for methods, query fields, storage and alias contracts, feature gates, media mounts and known interoperability limits.

The session APIs retain the exact collector keys supplied by the client, including empty and unknown names. Castvane also accepts `collectors=all` for the supported collectors. Native transport inventories and disconnect operations require an enabled listener. Empty inventories return `[]`. Castvane reports available transport counters and has independent session-token signing, with the original v3 request and response fields.

Storage writes on the v3 file route return a path-only `Content-Location`. The Go reference includes the request query string. Castvane omits it so request parameters are never echoed in the response header. The API supports single-part and bounded multipart byte ranges. The pinned Go server returns 501 for multipart ranges.

## Process and configuration request variants

Core keeps its original configuration creation time and updates the revision timestamps on commits or reloads. Read-only mode returns the legacy 404 envelope for configuration writes, reloads, process validation and probes, and process mutations. Discovery, status, and history reads remain available.

A null process command reason is equivalent to omission. Report import accepts null or omitted history as an empty replacement. Null optional log collections are treated as empty. Report filters use inclusive creation and exit bounds when both timestamps are provided. Delegated process moves enforce write permission on the source and destination named zones.

Live progress, new execution reports, and process events retain input and output IDs from the active FFmpeg invocation, including when input or output addresses use placeholders. Probe results include the FFprobe profile name as a string, the codec level as an integer, and the audio sample format, when available. The updated Go schema declares a numeric profile.

Media event inventory messages retain `names` and add a `files` array with `name` and `ts` (Unix milliseconds). Storage entries use each object's modification time. Live RTMP and SRT channel entries use the time of the inventory. HTTP connections close after 30 seconds with a pending write and no progress.

## Metrics

The authenticated `GET /api/v3/metrics` catalog lists available metric families and their label names. `POST /api/v3/metrics` accepts metric names or name globs and optional label filters. Label values use regular expressions, with glob support for patterns such as `*`. An absent or null label map applies no filters. An absent, null, or empty metric list returns an empty current result. The response includes the configured sampling and retention durations and emits `[unix_seconds, value]` pairs with values rounded to three decimal places. REST uses null for an unlabelled series. GraphQL uses an empty object.

Castvane returns recorded samples at the requested spacing. An omitted or zero history interval uses the configured sampling cadence. The Go history API uses a resampling grid and returns an empty series for a zero interval. Castvane's per-device GPU series expose only an index and omit unavailable measurements. The Go per-interface, per-process, and URL-labelled families and GPU limit fields are outside the Castvane metrics catalog. Use scoped process APIs for individual jobs. `CORE_METRICS_ENABLE` gates Castvane's v3 and GraphQL metric queries, independently of the Prometheus switch. The legacy sampling environment variables map to Castvane’s existing `metrics.interval_sec` and `metrics.range_sec` configuration keys.

## Differential regression

Run all four suites against locally built binaries in temporary environments. Supply a Go binary built from the pinned behavioral reference and install FFmpeg and FFprobe.

```sh
bash scripts/test-differential.sh /path/to/pinned/go/core target/release/restreamer-core
```

The standalone suite passed 129 comparisons against the pinned Go build, including 28 discovery, authentication and configuration checks, 32 process checks, 39 media checks and 30 operations checks. The separate read-only run passed 11 comparisons. The suite also verifies the intentional GraphQL JSON transport difference.

Run `python3 scripts/test-cluster.py /path/to/castvane --go-reference /path/to/pinned/go/core` to compare empty KV and lock lists, empty relocation requests and unauthenticated lock access. The fixture also checks the intentional snapshot format difference and exercises nonempty records and relocation on Castvane's isolated four-node cluster.

Run the same differential harness with `CASTVANE_DIFF_MEDIAMTX=/path/to/mediamtx` to compare enabled idle RTMP and SRT listener contracts on loopback. The disabled-listener checks run in the default invocation. Use `CASTVANE_DIFF_READ_ONLY=true` to compare read-only configuration, probe, metadata and process responses.

## Phase 6 documentation and GraphQL

| Method and path | Request and access | Result |
| --- | --- | --- |
| GET `/api/swagger/openapi.json` | Same API access policy as the existing Swagger document | OpenAPI 3.1 JSON with attachment disposition |
| GET `/api/graph` | API access, no parameters | Local HTML index |
| GET `/api/graph/schema.graphql` | API access, no parameters | Independently registered schema in SDL |
| POST `/api/graph/query` | JSON `query` string, optional `variables` and `operationName`. Access JWT with identity policy when configured | JSON GraphQL response. HTTP 400 malformed request, 401/403 authorization, 408 deadline, 413 size, and bounded execution errors |
| GET `/readyz` | Readiness probe, no credentials | HTTP 200 or 503. Cluster readiness checks local membership/leader observation. Control-only members can be ready without FFmpeg. Use authenticated cluster health for a quorum-backed test. |

The pinned Go GraphQL POST rejected authenticated JSON requests with HTTP 400 and `transport not supported`. Castvane implements the GraphQL query transport and schema behavior described in the [GraphQL guide](GRAPHQL.md). For current REST endpoint families and client-visible limitations, use the phase-specific contracts linked above and the [release backlog](PHASE_6_STATUS.md).

## Cluster gaps against the pinned Go route table

All paths in this table are relative to `/api/v3/cluster`. The Go router only registers this family when cluster service is enabled. Mutation and probe routes also depend on read-only configuration. Castvane cluster operations require API authentication. IAM and committed process inventory reads enforce resource policy. Cluster membership, storage administration, event streams and control-plane diagnostics require administrator access.

| Reference method and path | Castvane behavior |
| --- | --- |
| GET `/snapshot` | Castvane returns `application/json` with nullable integer `snapshot_index` and `applied_index`. The pinned Go endpoint returns `application/octet-stream` with `Metadata` and base64 `Data`. Use the private Castvane member backup command for restore data. |
| GET `/db/process`, `/db/process/{id}` | Committed configuration, desired state, and metadata. Single-process lookups support `domain`. Results enforce process read permissions. Live observations and reports are available from the assigned node. |
| GET `/db/user`, `/db/user/{name}`, `/db/policies` | Committed IAM views with `domain`, credential redaction and a `Last-Modified` header. Policies are a flat array with an identity `name` on each rule. |
| GET `/db/node` | Stored node inventory. State values are `online`, `maintenance` or `offline`. Earlier records without timestamps use the zero date. |
| GET `/db/map/process` and `/db/map/reallocate` | Maps keyed by `id@domain` with string node IDs. The relocation map includes assignments with a pending destination. |
| GET `/db/kv?format=legacy` | Returns an object keyed by KV name, with string `value` and RFC3339 `updated_at` per entry. Castvane uses the zero date because Raft KV records retain a revision rather than a wall-clock timestamp. Non-string values use compact JSON strings. Empty result is `{}`. Default `format=native` preserves typed values and their revisions. |
| GET `/db/locks?format=legacy` | Returns an array of active `name` and RFC3339 `valid_until` pairs. Empty result is `[]`. Default `format=native` returns a map including lease owners, tokens and expiration in milliseconds. Both views exclude expired leases. |
| GET `/node/{id}/files` | Returns `last_update` and sorted file paths by storage name from the reachable member. Empty mounts are omitted. Optional unavailable mounts are skipped. |
| GET `/node/{id}/process` | Returns the member's live process list with legacy `filter`, `reference`, `id` and glob filters. Castvane also supports `offset` and `limit`. |
| GET `/node/{id}/resources` | Castvane extension. An administrator can read recent advertised capacity and its timestamp in Unix milliseconds. `capacity.gpu_sessions` is a map keyed by visible GPU identifier that reports configured encode and decode totals. It is empty when there are no advertised session limits. Returns 404 for an unknown member and 503 when telemetry is unavailable or stale. |
| GET `/fs/{storage}` | Aggregates legacy file metadata across reachable members. Supports `glob`, `sort` and `order` and retains duplicate paths from separate members. Castvane caps the response and reports unreachable members through `X-Castvane-Unavailable-Nodes`. |
| PUT `/node/{id}/fs` | Copy or move between storage mounts on the selected node using `operation`, `source`, `target` and optional `bandwidth_limit_kbit`. Returns HTTP 200 with JSON `null`. Requires a writable API and administrator access on the leader with quorum. An unknown node, mount or source file returns 404. The worker has a 10-second operation deadline. |
| POST `/events`, `/events/log`, `/events/process` | The leader streams events from connected members. Events include `node_id` and `core_id`. Log streams support SSE and NDJSON, and process streams use NDJSON. Four concurrent subscriptions are supported, and clients reconnect after a leadership change or the five-minute stream deadline. |
| POST `/node/{id}` | Enrolls a preprovisioned peer on the leader with quorum. An optional RFC3339 `enrollment_expires_at` on the peer configuration closes new enrollment with HTTP 409. |
| GET `/node/{id}/version` | Returns the six legacy build fields from the requested reachable member. Castvane reports its own version and leaves the build date empty. Requires an administrator on the leader with quorum. |
| PUT `/transfer/{id}` | Transfers leadership to the specified numeric voter. Returns the legacy JSON string `"OK"` after the original leader observes that voter in charge. Requires an administrator on the leader with quorum and a writable API. Unknown nodes return 404, learners return 400, and unconfirmed transfers return 503. |
| PUT `/leave` | Submit `{"id":"4"}` to the current leader to remove a drained voter or learner. An empty body targets the receiving leader, and Raft hands leadership off after committing the removal. Returns `"OK"`, 404 for unknown members, 409 for the last voter, an undrained member, or an outstanding assignment or incoming relocation. Requests to followers or a leader without quorum return 503. |
| PUT `/iam/reload` | Returns `"OK"` after reading and validating committed identities and policies. Updates already take effect on the next authenticated request. |
| PUT `/reallocation` | Accepts the native object with process `id`, numeric destination `node` or null, and optional `dry_run`. Also accepts the legacy array of `target_node_id` and `process_ids` groups. Use known numeric Castvane IDs as strings. Each process entry has `id` and optional `domain`. An empty target selects an eligible alternate for an assigned process and returns 409 if none is available. The final request for a repeated process and domain wins. Empty array returns `"OK"`. Invalid input returns 400 and missing processes or mismatched domains return 404 before writes. The legacy form accepts up to 32 entries and uses persistent placement rules. A failed batch may have committed some entries. Inspect assignments before retrying after HTTP 503. |
| PUT `/reallocation/cancel` | Castvane extension. Send `id`, `revision` and `epoch` from the process and its native relocation preview as an administrator on the leader. The preview exposes nullable `current_epoch` and `pending_destination` fields. Returns `"OK"` on success, 400 on malformed input, 404 for a missing process, and 409 for a stale or unsafe cancellation or a member without support. |
| POST `/process`, PUT and GET `/process/{id}` | Castvane accepts an optional `shared_outputs` map keyed by output ID when creating or editing a cluster process. The detail response includes the map when nonempty. The reader URL is an explicit cross-node binding for an input reference. Invalid graphs or URLs return 400, and mixed-version configuration returns 409. [Cross-node references](CLUSTER.md#connect-jobs-across-workers) |
| GET `/process/{id}/playback` | Castvane extension. Returns `node`, `epoch`, and `http_origin` to an administrator after confirming the running owner. Missing process or origin returns 404. An unconfirmed owner returns 503. |

Configured public legacy playback paths are outside `/api/v3/cluster`. GET and HEAD use a 307 redirect to the leased worker's HTTPS path and disable caching. The pinned Go router's static path redirects use 301. Castvane uses a temporary redirect because the leased owner can change. [Legacy playback paths](CLUSTER.md#legacy-public-playback-paths)

See the [cluster status](PHASE_5_STATUS.md) for implemented methods, feature conditions and gaps. The Go internal `/v1/*` endpoint family cannot join the Castvane RPC protocol.
