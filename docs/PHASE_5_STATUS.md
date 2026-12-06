# Phase 5 — Distributed clustering

The opt-in implementation provides working consensus, persistence and remote deployments. Mandatory Phase 5 parity and operational requirements remain open. The behavioral reference is [Go vod at 452e9429](https://github.com/KingIronMan2011/restreamer-core/tree/452e9429c1fd7e1a90d75ed12883171ecabd80eb).

## Reference and architecture

The Go cluster has public v3 management handlers, internal cluster clients and forwarding, a Raft-backed store, and leader-side synchronization, placement and relocation. Its scheduler uses node resources and affinity, while authoritative data includes process definitions, IAM, zones, aliases and distributed coordination. Castvane uses an independent internal protocol.

OpenRaft 0.10 provides elections, quorum commits, learners, voting changes, compaction, snapshots and restart recovery. SQLx persists votes and logs using SQLite full synchronization. Committed data and membership apply together. Snapshot installation validates the applied index and membership and uses an atomic SQLite transaction. High-volume observations stay outside consensus.

The separate internal listener requires mutual TLS 1.3 with per-node certificates. It binds inbound votes, append messages and snapshot chunks to the configured leaf identity. Outbound clients verify the cluster CA and configured DNS names. Internal paths use the /internal/cluster/v1 prefix and a configured cluster scope. Requests have deadlines, connection limits and bounded bodies. The node-local TLS reload route supports overlapping roots and leaf pins, rolling identity activation and retirement without restarting Core. [Rotation procedure](CLUSTER.md#rotate-internal-tls-certificates)

Combined nodes vote and run jobs. Control-only voters schedule without executing jobs. A worker-only node executes jobs as a non-voting learner. Learners replicate the complete authoritative state, including IAM hashes, and must be trusted with that data. Standalone process state is separate from the ephemeral worker engine.

## State, placement and fencing

Process definitions, desired state, assignments, epochs, reservations, managed identities and policies, zones, aliases, KV values and expiring locks are committed through Raft. Resource observations expire independently of the log. Mandatory node, label, zone, CPU, memory, storage and protocol constraints precede preference ranking. Hardware encoder compatibility combines operator configuration, device visibility and the installed FFmpeg inventory. GPU memory reservations match reported device identifiers. Concurrent placement requests are checked against existing reservations in the applied state machine. Lease renewals update assignment state without changing the process definition revision.

Pipeline affinity and failure-domain groups are scoped to a process domain. The scheduler, assignment state machine and workers enforce the rules, including reservations for pending relocation destinations. The leader checks that every current member supports the rules before accepting grouped placement configuration. [Placement groups](CLUSTER.md#placement-groups)

Administrators can cancel a pending manual or automatic relocation using its process revision and lease epoch. The source retains its reservation and may renew the same lease. Every member must support the cancellation command before the leader submits it. [Relocation cancellation](CLUSTER.md#cancel-a-pending-relocation)

Workers can advertise per-device encode and decode session limits. The scheduler accounts for explicitly declared GPU sessions alongside existing resource reservations. A worker without the requested visible device and configured slots is ineligible. Driver enforcement and physical GPU acceptance are separate. [GPU session configuration](CLUSTER.md#reserve-hardware-codec-sessions)

Cross-node references support explicit HTTP, HTTPS, RTMP and RTMPS reader URLs per producer output. Core also discovers readers for static disk, memory, RTMP, RTMPS and SRT outputs from the assigned worker's configured reader origins. A consumer's worker uses the dependency chain's earliest lease deadline and replaces its execution when producer ownership changes. The four-node fixture exercises HTTPS HLS, authenticated RTMP, and authenticated and encrypted SRT readers across relocation and producer stop. [Cross-node references](CLUSTER.md#connect-jobs-across-workers)

Process zones constrain worker assignment automatically unless an explicit placement zone overrides them. Configured public legacy playback paths resolve against the active worker's running lease and return temporary HTTPS redirects, including on an up-to-date follower. [Zone routing](CLUSTER.md#automatic-zone-routing) · [Legacy playback paths](CLUSTER.md#legacy-public-playback-paths)

The rolling-upgrade fixture carries an existing zoned process across older and upgraded voters. The upgraded cluster enforces the process zone after feature activation. [Rolling upgrades](CLUSTER.md#automatic-zone-routing)

The worker starts a configured process only while it holds a matching committed assignment and a valid lease. The process supervisor rechecks the deadline while the process is running. The leader waits through the prior lease and a safety interval before assigning a different owner. Remote progress is accepted only for a matching epoch. Unreachable nodes lose lease renewals. Optional CPU, memory and GPU pressure rebalancing retires leases and records a single destination and cooldown in Raft. Draining blocks new placements and old leases expire. Relocation restarts a process at its destination. These guarantees assume synchronized clocks and a responsive supervisor. External publishers and destinations may require their own fencing.

Cluster-managed account and policy checks use quorum-backed fencing even on followers. Tokens remain node-local. Both standard and cluster IAM routes use replicated accounts. Delegated mutations check the acting identity’s committed revision, and administrators can revoke sessions across members. Aliases project as an ordered cluster overlay and zones project into worker process databases. Remote filesystem operations connect to the assigned node over mutually authenticated TLS. Node-local media remains on its original node.

## API coverage

Cluster paths are under /api/v3/cluster. Administrator authorization and the existing v3 error envelope apply. Authority-sensitive handlers require the leader. OpenAPI lists the implemented paths.

| Group | Implemented |
| --- | --- |
| Topology | GET root, health, snapshot indices, deployments, node list, node detail, live node build metadata, node resource capacity, node process list and node state |
| Membership | POST preprovisioned node enrollment with optional deadline, PUT replacement voter set, targeted leadership transfer, node drain and disable, and removal of drained voters and learners. A departing leader hands leadership off after committing its removal. Voter-set replacement also checks drain state and outstanding assignments. |
| Process | GET, POST, PUT and DELETE definitions; configuration, sampled state, reports, probe, playback origin and metadata; command, relocation, cancellation, and read-only placement preview |
| Filesystem | Member file inventory, aggregate storage listing, node mount listing, ranged GET, HEAD, PUT up to 1 MiB, DELETE, and per-node copy and move |
| IAM | List, create, update and delete managed identities; list and replace policies |
| Zones and aliases | Zone CRUD and ordered alias/rule operations |
| Coordination | Committed KV with conditional revisions, lease locking, renewal and owner-checked unlock |

For configuration, backup, node roles and supervision assumptions see [cluster installation](CLUSTER.md).

## Verification and acceptance

The disposable four-node fixture uses three voters, a learner, isolated TLS identities and generated FFmpeg input. It verifies elections, targeted leadership transfer, learner enrollment after log compaction, rejection without a client certificate, KV compare-and-set, lock fencing, distributed IAM authorization and revocation, alias propagation, remote filesystem operations, FFmpeg deployment, relocation previews without writes, relocation, abrupt worker loss, quorum loss, restored voter state, and a bidirectional TCP partition isolating the leader. The fixture also drains and removes its leader, verifies a committed write on the successor, and checks that the final voter cannot leave. Unit tests exercise overcommitment, old ownership epochs and the drain guard for pending relocations. Native CI runs the fixture on AMD64 and ARM64.

The expanded Linux AMD64 rehearsal passed with FFmpeg 7.1.5 and MediaMTX 1.21.4. A conditional write committed through delayed voter links and one severed connection. Two voters restored from their own SQLite backups and recovered committed data after quorum loss. An incorrect checksum, an occupied restore path and a database belonging to a different node were rejected. A conditional retry resolved the outcome of an interrupted write after quorum returned. [Reproduction and recovery commands](CLUSTER.md#rehearse-recovery)

The cancellation scenario verifies that the source renews its lease with the same epoch and FFmpeg PID. It also checks denial for unauthenticated requests, stale revisions and replayed cancellations. Unit tests cover an automatic move and the cancellation deadline.

The local rolling-upgrade rehearsal from `64a4aff` retained durable writes and pre-upgrade snapshots. The same run exercised overlapping mTLS roots and pins, credential rollback, rejection of a retired peer certificate, and a local transport reload during loss of quorum. The pressure-policy fixtures cover memory and GPU thresholds, missing telemetry, and tighter cgroup memory limits. Physical GPU placement acceptance remains open.

The standalone and three-node ACME fixtures passed with Pebble. The cluster served HTTP-01 through a reverse proxy forwarding to a follower. A successor reused the encrypted account and renewed after the original leader stopped. The returned member loaded the renewal, and a restart without quorum served its last committed certificate. Unit tests cover rejection of stale issuance writes and ciphertext from a different profile or purpose. [Clustered HTTPS configuration](CLUSTER.md#coordinate-public-https-certificates)

One Linux AMD64 debug run measured 72 durable writes plus CAS and locks in 0.78 seconds, learner enrollment in 19 ms, remote deployment in 2.20 seconds, relocation in 11.82 seconds and recovery after worker loss in 11.18 seconds. The fixture uses eight-second leases and loopback networking. These are measurements for a small isolated cluster. A subsequent partition fixture accepted a write from the majority after 4.02 seconds and rejected a write from the isolated leader.

RustSec reported no vulnerabilities and the existing unmaintained chrono and humantime advisories. OpenRaft 0.10.1 and its compatibility adapter are MIT OR Apache-2.0. A rolling upgrade from the prior 0.9.26-based Castvane build passed in the four-node fixture without resetting SQLite or changing the internal v1 RPC contract.

First-party UI acceptance remains open for the Castvane UI. With a disposable cluster containing control and media workers, check the node list, job assignment, observed progress, relocation, policy administration, and aliases. Record the UI and Core revisions and remove credentials from collected traces.

## Open Phase 5 work

- Legacy binary snapshot download and remaining response-shape differences. Use the supported member backup commands for private restoration data. The Go /v1/* wire protocol and mixed Go/Rust Raft membership are outside scope.
- Hardened backup and disaster recovery, upgrade compatibility, additional packet loss and latency tests, larger topology and hardware validation, and checked Docker Compose deployment examples.

Phase 6 retains release distribution, GraphQL, final production acceptance, and tested Go import and rollback.
