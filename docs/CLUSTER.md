# Castvane cluster installation and administration

Standalone mode remains the default. For clustering, set CORE_CLUSTER_ENABLE=true and CORE_CLUSTER_CONFIG to a node JSON file. Configure API authentication and disable the localhost bypass. Use three or five voters across different failure domains. Install FFmpeg and FFprobe on media workers.

Create a dedicated offline cluster CA and one TLS keypair per node. Include both server and client authentication usages and the advertised node DNS name in its SAN. Install the CA and peers' public leaf certificates on each node. Keep the private key mode 0600 outside all media roots. Restrict the internal listener to the control network. Configure public API HTTPS separately.

## Three-node example

The following file configures the first voter. Copy the peer list to all three nodes. Change each local ID and keypair paths, and use an empty bootstrap array on the other two. Install the referenced certificates and replace the advertised names with actual DNS names.

    {
      "cluster": "video",
      "id": 1,
      "bind": "0.0.0.0:8020",
      "certificate": "/etc/castvane/cluster/node-1.pem",
      "private_key": "/etc/castvane/cluster/node-1.key",
      "ca": "/etc/castvane/cluster/ca.pem",
      "lease_ms": 15000,
      "bootstrap": [1, 2, 3],
      "peers": {
        "1": {"address": "https://node-1.example.test:8020", "certificate": "/etc/castvane/cluster/node-1.pem", "node": {"name": "node-1", "role": "combined"}},
        "2": {"address": "https://node-2.example.test:8020", "certificate": "/etc/castvane/cluster/node-2.pem", "node": {"name": "node-2", "role": "combined"}},
        "3": {"address": "https://node-3.example.test:8020", "certificate": "/etc/castvane/cluster/node-3.pem", "node": {"name": "node-3", "role": "control"}}
      }
    }

Use combined nodes for voting and media, control nodes for voting without media, and worker nodes for media without a vote. For dedicated control-plane deployment, set all three voter roles to control and provision separate workers. A worker is a non-voting learner. Include it in the trust files and enroll it through POST /api/v3/cluster/node/{id} on the leader. PUT /api/v3/cluster/membership accepts a complete set of provisioned voting IDs. The bootstrap list applies only to an empty durable Raft store.

Set an optional `enrollment_expires_at` on a provisioned peer to close its enrollment window at an RFC3339 timestamp, for example `"2027-01-15T12:00:00Z"`. New enrollment and voter promotion of a peer that has yet to join return HTTP 409 after the deadline. Existing membership and bootstrap membership follow their own lifecycle. Distribute the same peer configuration to the control nodes and synchronize their clocks. Upgrade the nodes before adding the optional field to their configuration. Listener, peer origins and lease changes require restart.

To reproduce the local four-node deployment with generated TLS material and real FFmpeg, run the following from the repository.

    cargo build --locked --release
    python3 scripts/test-cluster.py target/release/restreamer-core

## Operations

1. Use GET /api/v3/cluster to find the leader. Use an administrator token issued by the receiving node. Authoritative reads and writes require a leader with quorum.
2. Create jobs through POST /api/v3/cluster/process with a unique ID and FFmpeg configuration. Set autostart or issue a start command. The creation response reports the committed definition. Check the state route for actual worker progress.
3. Set a required numeric worker with placement.node, an optional preference with placement.preferred, or constraints through placement.zone, placement.labels, placement.protocols, placement.storage and placement.encoders. The reservation model uses millicores and bytes. FFmpeg CPU and memory limits also contribute to the reservation.
4. Request a specific destination through PUT /api/v3/cluster/reallocation with a body such as {"id":"stream","node":2}. A null node clears the required destination. To drain a member, set draining to true on its state route. Stop a process and wait for its reservation to clear before deleting its definition.
5. Administer the files on the assigned node through the node filesystem routes. Uploads through those routes are capped at 1 MiB. Play media on the assigned worker or use a shared object-storage mount. Set a peer `playback_origin` to expose its HTTPS origin through the process playback discovery route. The route confirms the running worker and epoch before returning that origin. See [legacy public playback paths](#legacy-public-playback-paths) to keep an existing player URL when a process moves. Disk and memory files remain local to the node that wrote them.

Advertise verified hardware encoders through the node.hardware_encoders setting. Workers check visible GPU inventory and FFmpeg's compiled encoder list before advertising them. Specify GPU memory by discovered device identifier under placement.capacity.gpu_memory. Validate the actual device and encoder with the intended FFmpeg command on each hardware target.

### Reserve hardware codec sessions

Set `gpu_sessions` in the cluster JSON file of each worker that provides hardware encoding or decoding. Use identifiers from the worker's GPU inventory. The following worker can reserve two encodes and four decodes on the named device.

```json
{"gpu_sessions":{"GPU-example":{"encode":2,"decode":4}}}
```

In the cluster process configuration, declare how many sessions the FFmpeg arguments use on each device. Include input decoders and each output encoder where applicable.

```json
{"placement":{"capacity":{"gpu_sessions":{"GPU-example":{"encode":1,"decode":1}}}}}
```

Each map supports up to 16 device identifiers. Counts are integers from 0 to 1024. At least one count per device must be positive. An omitted `encode` or `decode` count is zero. Configure the FFmpeg command to select the same device as the reservation. When a job requests a specific GPU identifier, eligible workers must report that identifier. Choose a placement compatible with the identifiers available on the failover workers.

Cluster placement accounts for declared encoder and decoder sessions separately. The source lease holds its reservations until the scheduler clears or replaces it after fencing. A worker only advertises limits for devices currently visible in its GPU inventory. Use `GET /api/v3/cluster/node/{id}/resources` as an administrator to inspect recent advertised capacity. The response includes the sample time and total capacity by device. A missing sample returns 503.

Set limits from verified hardware and driver capacity. Jobs without a session declaration retain legacy scheduling behavior. The reservation does not configure FFmpeg device selection, enforce driver quotas, or account for external workloads. Drain the worker and wait for its assignments to clear before restarting it with new limits. Stop a job and let its lease clear before changing its GPU reservation.

Upgrade every cluster member before submitting the first reservation. Once a reservation command has entered the Raft log, new members must support GPU session reservations. A downgrade requires restoring a backup taken before the first reservation command into an isolated cluster.

### Connect jobs across workers

Use the existing input reference syntax `#source:output=playlist`. For a cross-node reference, Core can discover a reader URL for a supported static storage output, or you can set it explicitly through the producer's `shared_outputs` map. Each key is the ID of an existing producer output. Each value is the corresponding reader URL reachable from the consumer nodes.

```json
{"id":"source","shared_outputs":{"playlist":"https://media.example.test/live/index.m3u8"}}
```

```json
{"id":"consumer","input":[{"id":"video","address":"#source:output=playlist:source=https"}]}
```

Maintain the producer's existing output configuration. The reader URL can point to an HTTP media service that serves the generated files or to an RTMP server that accepts the producer's publication and serves readers. Cross-node reader URLs support HTTP, HTTPS, RTMP, and RTMPS. Use an explicit `:domain=NAME` selector for a producer whose domain is nonempty. The optional `:source=PROTOCOL` selector must match the reader URL scheme for a cross-node link. Same-node references continue through the worker's local process engine.

Reader URLs accept up to 2048 bytes. Configure up to 32 outputs per producer. Use a routable host and keep credentials, query strings, and fragments out of the reader URL. Consumer inputs still pass through the worker's FFmpeg input policy. The process detail route shows `shared_outputs` when configured. The committed consumer configuration retains its `#` reference.

A consumer waits when a producer has no eligible lease or when Core cannot resolve a cross-node reader. A consumer's deadline is limited by the earliest producer lease in its dependency chain. When a producer relocates or stops, the worker fences the previous consumer execution. A fresh producer epoch can start a new consumer execution on the existing consumer placement. Configure reconnect options for media startup and transient availability. The scheduler checks ownership independently of whether a reader URL currently serves playable media.

For automatic discovery, set `playback_origin` to an HTTPS origin that serves each worker's public media paths. Use a static path such as `{fs:disk}/stream/index.m3u8` or `{memfs}/stream/index.m3u8` for the producer output. Disk paths include the producer domain when set. Memory paths are under `/memfs`. On relocation, the consumer resolves the path against the new producer's origin. Discovered reads require TLS certificate verification, and the consumer still goes through its FFmpeg input policy and the worker's media access policy. Configure the trust chain on the consumer and avoid conflicting aliases or mount paths at the configured origin.

An explicit `shared_outputs` entry takes precedence. Use it for dynamic filenames, tee outputs, remote mounts and transport endpoints that have a separate reader URL. Provide reachable media delivery for every eligible producer worker. Use a shared reader URL that continues to serve the correct output after relocation.

For worker-local RTMP and SRT, configure reader origins under each eligible producer's peer entry in the local cluster settings. For RTMP, include the worker's application prefix if it has one. SRT requires an explicit UDP port. The origin must be reachable from consumer workers and contain no credentials.

```json
{
  "rtmp_reader": {"origin": "rtmps://worker4.example.test:1936/live", "token_secret": "WORKER4_RTMP"},
  "srt_reader": {"origin": "srt://worker4.example.test:8890", "token_secret": "WORKER4_SRT", "passphrase_secret": "WORKER4_SRT_PASSPHRASE"}
}
```

Use static output addresses such as `{rtmp,name=news}`, `{rtmp}/news`, `{srt,name=news}`, or `{srt}/news`. A bare `{srt}` uses the output ID. Core includes the producer domain in each channel. RTMPS verifies the worker's certificate. SRT connects in caller mode with a read Stream ID. Configure the relevant raw values as `CORE_PROCESS_SECRET_WORKER4_RTMP`, `CORE_PROCESS_SECRET_WORKER4_SRT`, and `CORE_PROCESS_SECRET_WORKER4_SRT_PASSPHRASE` on consumer workers. Omit references for credentials the publisher endpoint does not require. Core encodes the transport tokens and passes the SRT passphrase as a separate FFmpeg input argument. Use the same values the target worker expects. Only secret names are stored in the local cluster settings. Credentials stay out of Raft and FFmpeg reports. Worker settings and environment changes take effect after restart. Each worker's FFmpeg input access policy must allow its reader URLs.

Upgrade every cluster member before creating or editing reference configurations. Configuration requests reject missing processes or outputs, mismatched domains and dependency cycles. New members must support the feature after a reference configuration command has entered the Raft log. A downgrade requires restoring an earlier backup into an isolated cluster.

### Automatic zone routing

Create a zone through the cluster zone API and list it under `peers.<id>.node.zones` for eligible workers when provisioning them. A process with that `zone` uses those workers automatically. An explicit `placement.zone` takes precedence. An empty zone or the implicit `$default` zone is unrestricted. A job waits when no eligible worker can take it. Changing a process zone fences any incompatible lease before it can run elsewhere.

The leader activates automatic zone routing when a process needs it and every admitted member supports it. During a rolling upgrade, existing placement behavior continues until the leader commits activation. Inspect current placements for jobs that already have a legacy zone. After activation, new members must support zone routing. To downgrade, restore a backup from before activation into an isolated cluster.

### Legacy public playback paths

Set `playback_routes` in the local cluster settings on public ingress nodes. Each exact path maps to one process and one static disk or memory output. Legacy aliases can also resolve to a configured path.

```json
{
  "playback_routes": {
    "/hls/live.stream.m3u8": {"process": "news", "output": "playlist"}
  }
}
```

GET and HEAD return a temporary `307` with `Cache-Control: no-store` to the current running worker's HTTPS URL. The path follows ownership after relocation and resolves from followers with a quorum-backed read fence. Core returns `503` while the process has no confirmed running owner and `404` for a missing process, origin, or supported output. If a local worker already owns the output at the requested path, it serves the file directly. Configure worker origins to serve their own physical media paths, including any relative HLS or DASH segments. Keep the route public and opt in only for public outputs. The destination worker applies its own media access policy. Core forwards the optional `filename` parameter and leaves credentials and viewer session identifiers out of `Location`. Changes require a restart.

### Placement groups

- Set `placement.affinity` to a shared name to run pipeline stages on the same node. The first active lease anchors the group. A stage that cannot run on that node waits for a compatible placement.
- Set `placement.failure_domain_group` to a shared name for redundant jobs. Assign a `failure_domain` label under `peers.<id>.node.labels` such as `rack-a` or `rack-b`. Each active job in the group uses a different label value. Unlabelled nodes are ineligible.

Group names are scoped to the process domain and accept up to 128 bytes without whitespace. Both constraints can apply to one job. For example, use affinity within each pipeline and place one stage from each redundant pipeline in a shared failure-domain group. Read the resulting rules in the `placement` field of `GET /api/v3/cluster/process/{id}`. Assignment grants, renewals, dry runs and automatic rebalancing enforce the same constraints. A previous lease continues to reserve its node or failure domain until its fencing interval ends. A pending relocation reserves its destination while that request is in flight. A hard pin that conflicts with the group's recorded reservations returns 409. Stop a job and wait for its assignment to clear before changing its group.

For an enrolled node, drain it and wait until its current and incoming assignments clear. Send `PUT /api/v3/cluster/node/{id}/state` with `{"failure_domain":"rack-b"}` to update the committed label, or use `null` to remove it. Return the node to service after inspecting the resulting labels.

Upgrade every voter and worker before configuring groups. An upgraded leader returns 409 when a current member cannot confirm support. Preserve the supported version on all members while groups are configured. For planned maintenance on an affinity group, stop its stages and wait for their assignments to clear before pinning and starting them on another node.

Automatic pressure rebalancing is disabled by default. To enable it, set `rebalance` to `{"above_percent":90,"below_percent":60,"cooldown_ms":60000}` in the cluster node file. This enables CPU pressure. Add a `memory` or `gpu` object with its own `above_percent` and `below_percent` to enable further signals. Memory uses the effective cgroup limit when it is tighter than host memory. GPU pressure uses the highest available utilization or memory-use percentage and applies to jobs that request GPU memory or encoders. A destination must report values at or below all applicable low watermarks. Upgrade all members and validate telemetry before adding the optional fields. Use the same settings on voters.

The scheduler chooses one eligible destination for a process without a required node. It records the decision in Raft, stops renewing the old lease, and waits for the ownership handoff. Raft persists the cooldown across leader changes.

Use `PUT /api/v3/cluster/transfer/{id}` on the current leader to hand leadership to a numeric voter ID. The request requires an administrator and quorum. It returns the JSON string `"OK"` after the original node observes the requested leader. A learner cannot become leader. After a timeout, check `GET /api/v3/cluster` before retrying. Before handing leadership over in a mixed-version rollout, upgrade the target to a build that supports the transfer RPC. Use `GET /api/v3/cluster/node/{id}/version` on the leader to read a reachable member's actual build metadata once that member has been upgraded.

Read the selected member's file inventory at `/api/v3/cluster/node/{id}/files` and its live job list at `/api/v3/cluster/node/{id}/process`. Use `filter=state` for process progress without full configurations and reports. `GET /api/v3/cluster/fs/{storage}` lists matching files across reachable members. It preserves duplicates and includes an `X-Castvane-Unavailable-Nodes` count. Narrow large listings with a glob. Use the node-specific storage routes to select the member for a download or write.

Send playout requests to the leader under `/api/v3/cluster/process/{id}/playout/{input}`. Use the same `domain`, status, keyframe, reopen, and source-switch parameters as the standalone API. The leader checks the caller's process permission and the worker checks the assignment epoch before accessing the running input. Status and keyframes require read permission. Reopen and source switching require write permission and a writable API. Delegated source switching also requires an FFmpeg input allowlist on the node that runs the process. Enable playout and install a compatible FFmpeg build on the worker.

To exercise real playout forwarding in the four-node fixture, run the following with the patched Castvane FFmpeg and FFprobe executables. The fixture generates local MPEG-TS sources, switches and reopens the input, downloads a JPEG, and checks that the worker's FFmpeg PID stays the same.

```sh
CASTVANE_TEST_FFMPEG=/path/to/ffmpeg CASTVANE_TEST_FFPROBE=/path/to/ffprobe \
  python3 scripts/test-cluster.py target/release/restreamer-core
```

To remove a member, set `draining: true` on its node state route and wait until assignments clear. Wait for pending relocations to that member to clear as well. Send `PUT /api/v3/cluster/leave` with `{"id":"4"}` to the current leader. An empty body removes the receiving leader after it has drained. A follower returns 503. If leadership changes, discover the new leader and use a token issued by that node. Raft hands leadership to another voter after committing the change. Verify quorum and the member list on the successor before shutting down the departing node. The last voter cannot be removed. Voter-set replacement through `/membership` uses the same drain and assignment checks for every voter being removed. The drained state survives re-enrollment so an administrator can validate the returning node before approving new assignments. Membership removal leaves static peer certificates and provisioning intact. Remove the retired peer from the provisioned trust configuration as part of decommissioning.

### Rotate internal TLS certificates

Use the writable administration API of each receiving node. `PUT /api/v3/cluster/tls/reload` requires a local administrator token, accepts no body and works without quorum. Core validates the complete replacement before swapping trust, identity and peer pins. A rejected replacement returns 409 and keeps the active transport. Existing internal connections close on a successful reload and reconnect with the new credentials. Check the leader's `/api/v3/cluster/healthy` result and a committed operation between nodes.

1. Issue new keypairs with both TLS usages and each advertised hostname or IP in its SAN. Keep private keys in protected local files. Upgrade all nodes before using the new configuration field.
2. On each node, atomically replace its cluster JSON file with one referencing a CA bundle containing both roots. Add `next_certificate` to each peer entry with the new public leaf path. Keep the current node certificate and key. Reload every member before activating any new identity.
3. Change the top-level `certificate` and `private_key` to each node's new pair and reload one member at a time. During this stage both pins and roots remain trusted. Roll back by restoring the previous top-level pair and reloading that node.
4. Once all nodes use their new identities, move each `next_certificate` into `certificate`, remove the `next_certificate` fields and reload each member. Remove the old CA from the bundle after confirming connectivity. To roll back after retirement, first restore both roots and both sets of pins on every node.

The route reloads internal TLS only. Public HTTPS and ACME have separate configuration and listeners.

### Coordinate public HTTPS certificates

Clustered ACME supports one public certificate profile per cluster with up to ten DNS names. Upgrade every admitted member before enabling it. Share the same hostname list, ACME directory and encryption key among the nodes that will serve the certificate or answer challenges. Nodes using separate manual certificates can still participate in quorum.

Generate a 256-bit key once. Install a protected copy on each participating node outside its media roots and include its path in that node's cluster JSON.

```bash
umask 077
openssl rand -hex 32 > /etc/castvane/cluster/public-tls.key
```

```json
{"public_tls_key": "/etc/castvane/cluster/public-tls.key"}
```

```bash
export CORE_HOST_NAME=media.example.test
export CORE_TLS_ENABLE=true CORE_TLS_AUTO=true CORE_TLS_ADDRESS=:8443
export CORE_TLS_ACME_AGREE=true CORE_TLS_EMAIL=operator@example.test
export CORE_TLS_STAGING=true
```

Use staging in a disposable cluster. Select the production ACME directory before enabling this profile on a production cluster. Port 80 must reach a configured member's Core HTTP listener for `/.well-known/acme-challenge/`. A reverse proxy can forward that prefix to a follower. Preserve the request path and disable caching, redirects, and authentication for that prefix. Ensure the proxy can reach the challenge route before HTTPS becomes ready. Route the rest of the public traffic normally.

The leader acquires a committed issuance lease. Followers answer challenges using a quorum-backed read, and members install the same committed certificate. Raft stores the account credentials and certificate bundle as authenticated AES-256-GCM ciphertext. Private keys remain out of administrative API responses. Keep the encryption key separately from the SQLite backups so a restored cluster can decrypt its certificate and account.

A successor keeps serving a still-valid certificate and acquires a new issuance lease after the previous lease ends. Renewal failures leave the last committed certificate available until it expires. A valid certificate is required for HTTPS readiness. Keep cluster clocks synchronized. Clustered ACME renews within the configured window, capped at half the issued certificate lifetime. It applies to the Core HTTPS listener. RTMPS certificates use the existing PEM configuration.

The public profile binds the ACME directory, names and encryption key. Once committed, changes to that profile are unsupported in place. Use an externally managed certificate for a profile change or provision a new cluster profile. For externally managed certificates, leave automatic TLS disabled and configure Core with manual PEM files or terminate HTTPS at the reverse proxy. Those deployments do not need a cluster encryption key.

Once an issuance command enters the Raft log, new members must support clustered ACME. To roll back across that format change, restore matching backups from before activation into an isolated cluster. Run `bash scripts/test-acme.sh target/release/restreamer-core` for direct HTTP-01 and the three-node reverse-proxy and renewal rehearsal with Pebble.

Use `PUT /api/v3/cluster/node/{id}/fs` to copy or move between mounts on that member. For example, send `{"operation":"copy","source":"disk:/video.ts","target":"mem:/video.ts"}` to the leader. The worker streams the data between its storage backends and applies the optional `bandwidth_limit_kbit` and the 10-second RPC deadline. A move writes the target, then checks the source version before deleting it. Core serializes that check and deletion with its disk and memory writes. External disk writers and S3 operations can still race source deletion. A conflict or timeout can leave both paths present. Inspect both paths before retrying.

### Preview process relocation

Send `PUT /api/v3/cluster/reallocation` to the current leader with the process ID, a numeric node ID (or `null` to consider automatic placement), and `dry_run: true`.

For the legacy request shape, submit `[{"target_node_id":"2","process_ids":[{"id":"stream","domain":""}]}]`. The leader validates every process before submission. Each accepted change has its own conditional Raft entry. If the batch returns HTTP 503, use the native dry run to read `configured_node` and `current_node` before retrying. An empty `target_node_id` chooses an eligible alternate when the process already has an assignment.

```json
{"id":"video","node":2,"dry_run":true}
```

The preview returns `current_node`, `current_epoch`, `requested_node`, `configured_node`, `pending_destination`, `desired`, the process `revision`, and a sorted list of `eligible_nodes`. It checks reachable members using current placement requirements, fresh telemetry and committed capacity reservations. An empty list means the preview found no eligible target. A preview makes no placement change and reserves no capacity. The target must still qualify when the scheduler acts. To request relocation, submit the same ID and node with `dry_run` omitted or false.

### Cancel a pending relocation

When the preview shows a pending destination, send `PUT /api/v3/cluster/reallocation/cancel` to the leader as a cluster administrator. Use the preview's process revision and current lease epoch.

```json
{"id":"video","revision":42,"epoch":1}
```

Cancellation clears the pending manual destination or scheduler target while retaining the source assignment, its epoch and reserved resources. The current worker can continue its existing FFmpeg execution if it renews the lease before its cutoff. The request returns JSON `"OK"` on success and HTTP 409 if the revision or epoch is stale, the source is no longer eligible, the move is complete, or the lease has three seconds or less remaining.

Every current cluster member must be reachable and support this operation. Complete the rolling upgrade before attempting cancellation. Even rejected cancellation commands can appear in the Raft log. A downgrade requires restoring a backup taken before the first cancellation attempt into an isolated cluster.

## Availability and recovery

Writes require Raft quorum. After a write timeout, read the committed revision before retrying. KV supports expected revisions. Process updates reject conflicting revisions.

Keep node clocks synchronized within one second. The worker stops before its assignment expires. The scheduler adds a three-second safety interval before changing the owner. Jobs can continue for the remainder of a valid lease during a temporary control-plane outage. Failover and relocation interrupt the stream. Media destinations have their own buffering and fencing behavior. Lease enforcement depends on timely worker scheduling and the supervisor's ability to stop the child process. Use delegated cgroups to contain descendants.

### Rehearse recovery

Run the four-node fixture with a locked release build. To rehearse a rolling upgrade, pass the previous Castvane binary with `--upgrade-from`. Choose a binary on a supported upgrade path with the same cluster protocol.

```bash
cargo build --locked --release
python3 scripts/test-cluster.py target/release/restreamer-core
python3 scripts/test-cluster.py target/release/restreamer-core --upgrade-from /path/to/previous/restreamer-core
```

The fixture uses isolated listeners, generated media and per-member TLS certificates. It adds 35 ms per forwarded TCP read on voter links, severs one voter connection, and checks that a conditional write commits once. It also isolates the leader, verifies that its attempted mutation stayed outside the majority's committed state, and checks retry behavior after quorum returns. The test restores two stopped voters from separate backups and elects one of the restored voters to verify committed state. Production-network and multi-server acceptance use the [manual release checklist](RELEASE_ACCEPTANCE.md).

### Recover a stopped member

Keep the original cluster ID, numeric node ID, trust bundle, key, certificate and peer configuration with each member's backup. Use SQLite online backup or back up after clean shutdown. Backups contain password hashes and may contain stream credentials and private KV entries. Keep the directory private and store the hash with the backup inventory.

```bash
export CORE_DATABASE_PATH=/var/lib/castvane/core.sqlite
umask 077
restreamer-core backup /private/backup/member-2.sqlite > /private/backup/member-2.sha256
```

For planned work, keep a quorum of the other voters online. Stop the member before restoring it, preserve its original database and all SQLite sidecars in a separate directory, and use an empty destination. Recover each member from its own backup.

```bash
restreamer-core restore /private/backup/member-2.sqlite --sha256 "$(cat /private/backup/member-2.sha256)"
restreamer-core database-check
```

Restart with the matching cluster configuration. From the leader, check `GET /api/v3/cluster/healthy`, `GET /api/v3/cluster/node`, and the committed revisions of known jobs or KV entries. Verify the recovered worker's process state before changing assignments. If a timeout left a write uncertain, read the current revision and use a conditional retry. An unsuccessful request can become committed after quorum returns.

Restore refuses to overwrite a database or publish data with an incorrect checksum. Startup rejects a database that belongs to a different cluster or node. Use a newly provisioned learner for a replacement with no valid peer backup. Preserve all surviving databases and keys if quorum is permanently lost. Automated quorum reconstruction remains open. For a downgrade across a new Raft command or distributed schema, restore matching pre-upgrade backups into an isolated cluster. Starting old binaries against live upgraded state is outside the rollback procedure.

Cluster-managed identities replicate their hashes and policies. Receivers on followers and learners consult a quorum-backed read fence and deny an identity request while their applied index is behind. Tokens, signing keys and bootstrap administrators are node-local. The separate cluster CA and node keys authenticate internal RPC.


### Upgrading cluster IAM

Managed IAM changes use a conditional Raft command to reject writes authorized against stale policy. Complete the rolling upgrade of every member to a build containing that command before creating, renaming, editing, revoking or removing replicated users. Node-local bootstrap sign-in remains available during the rollout. Route cluster IAM mutations and cluster event subscriptions to the current leader. Reads use a quorum-backed fence and can be served by followers that have applied the required revision.
