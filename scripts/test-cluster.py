#!/usr/bin/env python3
"""Run a disposable four-node mTLS cluster with real FFmpeg workloads."""

import argparse
from contextlib import ExitStack, contextmanager
from datetime import datetime
from functools import partial
from http.client import HTTPConnection, HTTPSConnection
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import select
from pathlib import Path
import random
import socket
import ssl
import subprocess
import tempfile
import threading
import time


PASSWORD = "disposable-cluster-password"
GPU_FIXTURE = "castvane-test-gpu-not-present"
TRANSPORT_TOKENS = {"rtmp": "fixture-rtmp+&", "srt": "fixture-srt:,&"}
SRT_PASSPHRASE = "disposable-srt-fixture-passphrase"


def transport_fixture(origins):
    if not os.environ.get("PHASE3_MEDIAMTX_BINARY"):
        print("Set PHASE3_MEDIAMTX_BINARY to exercise cluster RTMP and SRT readers.", flush=True)
        return {}
    fixtures = {}
    with ExitStack() as sockets:
        for node in (3, 4):
            address = origins[node].split("://")[1].split(":")[0]
            fixtures[node] = {}
            for protocol, kind in (("rtmp", socket.SOCK_STREAM), ("srt", socket.SOCK_DGRAM)):
                reservation = sockets.enter_context(socket.socket(socket.AF_INET, kind))
                reservation.bind((address, 0))
                fixtures[node][protocol] = f"{address}:{reservation.getsockname()[1]}"
    return fixtures


def eventually(check, description, seconds=30):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            if value := check():
                return value
        except OSError:
            pass
        time.sleep(0.1)
    raise AssertionError(description)


def ports(count):
    try:
        ephemeral_first, ephemeral_last = map(
            int, Path("/proc/sys/net/ipv4/ip_local_port_range").read_text().split(),
        )
    except OSError:
        ephemeral_first, ephemeral_last = 32768, 65535

    # Nodes and relays make outbound connections before every server is bound,
    # and nodes later restart on the same ports. Keep fixed listeners outside
    # the kernel's automatic source-port range.
    candidates = [
        port for port in range(16384, 65536)
        if not ephemeral_first <= port <= ephemeral_last
    ]
    random.SystemRandom().shuffle(candidates)
    with ExitStack() as stack:
        selected = []
        for port in candidates:
            listener = socket.socket()
            try:
                listener.bind(("127.0.0.1", port))
            except OSError:
                listener.close()
                continue
            stack.enter_context(listener)
            selected.append(port)
            if len(selected) == count:
                return selected
    raise RuntimeError("could not reserve enough fixed cluster fixture ports")


def openssl(*args):
    subprocess.run(["openssl", *args], check=True, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL, timeout=10)


def certificates(root, ids, ca_name="Cluster fixture"):
    ca = root / "ca.pem"
    ca_key = root / "ca.key"
    openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
            "-noenc", "-subj", f"/CN={ca_name}", "-days", "1", "-keyout", ca_key, "-out", ca)
    extensions = root / "extension"
    extensions.write_text("subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth,clientAuth\n")
    for node in ids:
        name = root / str(node)
        openssl("req", "-new", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
                "-noenc", "-subj", f"/CN=cluster-{node}", "-keyout", name.with_suffix(".key"),
                "-out", name.with_suffix(".csr"))
        openssl("x509", "-req", "-in", name.with_suffix(".csr"), "-CA", ca, "-CAkey", ca_key,
                "-CAcreateserial", "-days", "1", "-extfile", extensions, "-out", name.with_suffix(".pem"))


class Link:
    """A loopback-only TCP relay that can sever existing and future traffic."""

    def __init__(self, target):
        self.target = target
        self.up = threading.Event()
        self.up.set()
        self.closed = threading.Event()
        self.delay = 0.0
        self.cut_next = threading.Event()
        self.cut_observed = threading.Event()
        self.cut_lock = threading.Lock()
        self.listener = socket.socket()
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(16)
        self.listener.settimeout(0.2)
        self.port = self.listener.getsockname()[1]
        self.thread = threading.Thread(target=self.accept, daemon=True)
        self.thread.start()

    def accept(self):
        while not self.closed.is_set():
            try:
                client, _ = self.listener.accept()
            except socket.timeout:
                continue
            except OSError:
                return
            if not self.up.is_set():
                client.close()
                continue
            threading.Thread(target=self.relay, args=(client,), daemon=True).start()

    def relay(self, client):
        try:
            with client, socket.create_connection(("127.0.0.1", self.target), timeout=1) as server:
                sides = {client: server, server: client}
                while self.up.is_set() and not self.closed.is_set():
                    readable, _, _ = select.select(list(sides), [], [], 0.1)
                    for origin in readable:
                        data = origin.recv(65536)
                        if not data or not self.up.is_set():
                            return
                        with self.cut_lock:
                            if self.cut_next.is_set():
                                self.cut_next.clear()
                                self.cut_observed.set()
                                return
                        if (self.delay and self.closed.wait(self.delay)) or not self.up.is_set():
                            return
                        sides[origin].sendall(data)
        except OSError:
            return

    def close(self):
        self.closed.set()
        self.listener.close()
        self.thread.join(timeout=1)


class Node:
    def __init__(self, binary, root, node, api, options, transports, environment=None):
        self.id, self.api, self.binary = node, api, binary
        self.directory = root / f"node-{node}"
        self.directory.mkdir()
        self.options = self.directory / "cluster.json"
        self.options.write_text(json.dumps(options))
        self.process = None
        self.token = None
        self.transports = transports
        self.environment = environment or {}

    def start(self):
        environment = {
            "PATH": os.environ["PATH"],
            "CORE_BIND_ADDR": f"127.0.0.1:{self.api}",
            "CORE_DATABASE_PATH": str(self.directory / "core.sqlite"),
            "CORE_STORAGE_DISK_DIR": str(self.directory / "media"),
            "CORE_API_AUTH_PASSWORD": PASSWORD,
            "CORE_CLUSTER_ENABLE": "true",
            "CORE_CLUSTER_CONFIG": str(self.options),
            "CORE_HOST_AUTO": "false",
            "RUST_LOG": "warn,openraft=error",
        }
        if self.id == 1:
            environment["CORE_FFMPEG_BINARY"] = "/nonexistent/castvane-fixture-ffmpeg"
        if self.id == 4:
            environment["CORE_PLAYOUT_ENABLE"] = "true"
            for name in ("FFMPEG", "FFPROBE"):
                if override := os.environ.get(f"CASTVANE_TEST_{name}"):
                    environment[f"CORE_{name}_BINARY"] = override
        if self.transports:
            environment["CORE_PROCESS_SECRET_FIXTURE_SRT_PASSPHRASE"] = SRT_PASSPHRASE
            for protocol, token in TRANSPORT_TOKENS.items():
                environment[f"CORE_PROCESS_SECRET_FIXTURE_{protocol.upper()}"] = token
            if self.id in self.transports:
                environment["CORE_MEDIA_TRANSPORT_BINARY"] = os.environ["PHASE3_MEDIAMTX_BINARY"]
                environment["CORE_SRT_PASSPHRASE"] = SRT_PASSPHRASE
                for protocol, address in self.transports[self.id].items():
                    service = f"CORE_{protocol.upper()}"
                    environment[f"{service}_ENABLE"] = "true"
                    environment[f"{service}_ADDRESS"] = address
                    environment[f"{service}_TOKEN"] = TRANSPORT_TOKENS[protocol]
        with (self.directory / "output.log").open("ab") as log:
            self.process = subprocess.Popen([self.binary], cwd=self.directory,
                                            env={**environment, **self.environment},
                                            stdout=log, stderr=log)
        def online():
            if self.process.poll() is not None:
                raise RuntimeError(f"node {self.id} failed to start")
            return self.request("GET", "/ping", auth=False)[0] == 200
        eventually(online, f"node {self.id} HTTP listener did not start")
        code, tokens = self.request("POST", "/api/login", {"username": "admin", "password": PASSWORD}, auth=False)
        assert code == 200
        self.token = tokens["access_token"]

    def stop(self, *, crash=False):
        if self.process is not None and self.process.poll() is None:
            if crash:
                self.process.kill()
            else:
                self.process.terminate()
            try:
                self.process.wait(timeout=12)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
                raise

    def request(self, method, path, payload=None, *, auth=True, timeout=6, include_headers=False):
        connection = HTTPConnection("127.0.0.1", self.api, timeout=timeout)
        headers = {}
        if auth and self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        if isinstance(payload, bytes):
            headers["Content-Type"] = "text/plain"
        elif payload is not None:
            headers["Content-Type"] = "application/json"
            payload = json.dumps(payload)
        try:
            connection.request(method, path, body=payload, headers=headers)
            result = connection.getresponse()
            data = result.read(262144)
            if data and result.headers.get_content_type() == "application/json":
                data = json.loads(data)
            return (result.status, data, result.headers) if include_headers else (result.status, data)
        finally:
            connection.close()

    def call(self, method, path, payload=None, *, expected=200):
        status, value = self.request(method, f"/api/v3/cluster{path}", payload)
        if status != expected:
            raise AssertionError(f"node {self.id} {method} {path} returned {status} instead of {expected}: {value}")
        return value

    def leader(self):
        return self.process.poll() is None and self.call("GET", "/healthy") is True


def media_running(node, owner=None, identifier="video"):
    status, value = node.request("GET", f"/api/v3/cluster/process/{identifier}/state")
    return (status == 200 and value["exec"] == "running"
            and value["progress"]["frame"] > 0
            and (owner is None or value["assignment"]["node"] == owner) and value)


def verify_relocation_cancellation(leader, worker):
    def fresh_lease(after=0):
        state = media_running(leader, worker.id)
        if state:
            assignment = state["assignment"]
            if assignment["expires_ms"] > max(after, int(time.time() * 1000) + 5500):
                return assignment
        return None

    lease = eventually(fresh_lease, "no fresh lease available for cancellation")
    state_path = "/api/v3/process/video/state"
    code, initial = worker.request("GET", state_path)
    assert code == 200 and initial["pid"] > 0
    leader.call("PUT", "/reallocation", {"id": "video", "node": 2})
    preview = leader.call("PUT", "/reallocation", {"id": "video", "dry_run": True})
    assert preview["pending_destination"] == 2 and preview["current_epoch"] == lease["epoch"]
    cancel = {"id": "video", "revision": preview["revision"], "epoch": preview["current_epoch"]}
    assert leader.request("PUT", "/api/v3/cluster/reallocation/cancel", cancel, auth=False)[0] in (401, 403)
    leader.call("PUT", "/reallocation/cancel", {**cancel, "revision": cancel["revision"] - 1}, expected=409)
    assert leader.call("PUT", "/reallocation/cancel", cancel) == "OK"
    leader.call("PUT", "/reallocation/cancel", cancel, expected=409)
    state = eventually(lambda: fresh_lease(lease["expires_ms"]),
                       "source lease was not renewed after cancellation")
    assert state["epoch"] == lease["epoch"]
    assert worker.request("GET", state_path)[1]["pid"] == initial["pid"]
    assert leader.call("GET", "/process/video")["placement"]["node"] is None
    print("Relocation cancellation preserved the source epoch and FFmpeg PID.", flush=True)


def gpu_job(identifier):
    return {
        "id": identifier,
        "autostart": True,
        "input": [{"id": "input", "address": "testsrc2", "options": ["-f", "lavfi"]}],
        "output": [{"id": "output", "address": "-", "options": ["-f", "null"]}],
        "placement": {"capacity": {"gpu_sessions": {GPU_FIXTURE: {"encode": 1, "decode": 1}}}},
    }


def verify_gpu_reservations(leader):
    resources = "/api/v3/cluster/node/4/resources"
    assert leader.request("GET", resources, auth=False)[0] in (401, 403)

    def report():
        status, value = leader.request("GET", resources)
        return value if status == 200 else None

    observed = eventually(report, "worker did not report resource capacity")
    assert observed["observed_ms"] > 0 and GPU_FIXTURE not in observed["capacity"]["gpu_sessions"]
    leader.call("GET", "/node/9999/resources", expected=404)
    invalid = gpu_job("invalid-gpu")
    invalid["placement"]["capacity"]["gpu_sessions"][GPU_FIXTURE]["encode"] = 1025
    leader.call("POST", "/process", invalid, expected=400)
    config = gpu_job("reserved-gpu")
    leader.call("POST", "/process", config)
    job = leader.call("GET", "/process/reserved-gpu")
    assert job["placement"]["capacity"]["gpu_sessions"] == config["placement"]["capacity"]["gpu_sessions"]
    assert job["assignment"] is None
    preview = leader.call("PUT", "/reallocation", {"id": "reserved-gpu", "node": 4, "dry_run": True})
    assert preview["eligible_nodes"] == []
    leader.call("DELETE", "/process/reserved-gpu")
    print("GPU session limits reject invalid counts and require a visible device.", flush=True)


class FixtureMediaHandler(SimpleHTTPRequestHandler):
    def log_message(self, _format, *_args):
        pass

    def handle(self):
        try:
            super().handle()
        except (BrokenPipeError, ConnectionResetError):
            # A fenced FFmpeg process may close its connection mid-response.
            pass


@contextmanager
def fixture_playback(root):
    # Select a routable interface without sending traffic to an external service.
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
        probe.connect(("192.0.2.1", 9))
        address = probe.getsockname()[0]
    certificate = root / "fixture-playback.pem"
    key = root / "fixture-playback.key"
    openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
            "-noenc", "-subj", "/CN=Playback fixture", "-days", "1", "-addext",
            f"subjectAltName=IP:{address}", "-keyout", key, "-out", certificate)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.load_cert_chain(certificate, key)
    with ExitStack() as servers:
        origins = {}
        for node in (3, 4):
            directory = root / f"node-{node}" / "media"
            server = servers.enter_context(ThreadingHTTPServer(
                (address, 0), partial(FixtureMediaHandler, directory=directory)))
            server.socket = context.wrap_socket(server.socket, server_side=True)
            worker = threading.Thread(target=server.serve_forever, daemon=True)
            worker.start()
            servers.callback(worker.join, 3)
            servers.callback(server.shutdown)
            origins[node] = f"https://{address}:{server.server_port}"
        yield origins, certificate


def verify_process_references(leader, consumer, ingress, root, origins, certificate):
    url = origins[4] + "/cluster-source.m3u8"
    try:
        source = {
            "id": "shared-source", "autostart": True, "placement": {"node": 4},
            "input": [{"id": "video", "address": "testsrc2=size=128x72:rate=25",
                       "options": ["-re", "-f", "lavfi"]}],
            "output": [{"id": "hls", "address": "{fs:disk}/cluster-source.m3u8",
                        "options": ["-threads", "1", "-c:v", "mpeg2video", "-g", "25",
                                    "-f", "hls", "-hls_time", "1", "-hls_start_number_source",
                                    "epoch", "-hls_flags", "temp_file+delete_segments"]}],
            "shared_outputs": {"hls": url},
        }
        sink = {
            "id": "shared-sink", "autostart": True, "placement": {"node": consumer.id},
            "reconnect": True, "reconnect_delay_seconds": 1, "reconnect_max_retries": 30,
            "input": [{"id": "linked", "address": "#shared-source:output=hls:source=https",
                       "options": ["-ca_file", str(certificate), "-tls_verify", "1"]}],
            "output": [{"id": "decoded", "address": "-", "options": ["-threads", "1", "-f", "null"]}],
        }
        leader.call("POST", "/process", sink, expected=400)
        leader.call("POST", "/process", {**source, "shared_outputs": {"hls": "http://127.0.0.1/feed"}},
                    expected=400)
        legacy_url = "/hls/live.stream.m3u8"
        eventually(lambda: ingress.request("GET", legacy_url, auth=False)[0] == 404,
                   "legacy playback did not return 404 for an unknown process")
        leader.call("POST", "/alias", {"pattern": "^/legacy-live.m3u8$", "target": legacy_url})
        leader.call("POST", "/process", source)
        assert leader.call("GET", "/process/shared-source")["shared_outputs"] == {"hls": url}
        leader.call("POST", "/process", sink)
        leader.call("PUT", "/process/shared-source", {
            "input": [{"id": "video", "address": "#shared-sink:output=decoded"}],
        }, expected=400)
        assert leader.call("GET", "/process/shared-sink/config")["input"][0]["address"] == sink["input"][0]["address"]
        state_path = "/api/v3/process/shared-sink/state"
        before = eventually(lambda: media_running(leader, consumer.id, "shared-sink"),
                            "cross-node consumer did not decode the producer HLS")
        status, state = consumer.request("GET", state_path)
        assert status == 200 and state["pid"] > 0
        previous_pid = state["pid"]
        def redirected(node):
            status, body, headers = ingress.request(
                "HEAD", legacy_url + "?filename=stream.m3u8&token=must-not-be-forwarded",
                auth=False, include_headers=True)
            return (status == 307 and not body
                    and headers["Location"] == origins[node] + "/cluster-source.m3u8?filename=stream.m3u8"
                    and headers["Cache-Control"] == "no-store"
                    and headers["Referrer-Policy"] == "no-referrer")
        eventually(lambda: redirected(4), "legacy HEAD did not redirect to the initial worker")
        status, _, headers = ingress.request("GET", legacy_url, auth=False, include_headers=True)
        assert status == 307 and headers["Location"] == url
        eventually(lambda: ingress.request("GET", "/legacy-live.m3u8", auth=False)[0] == 307,
                   "legacy alias did not resolve to the configured playback route")
        connection = HTTPSConnection(context=ssl.create_default_context(cafile=str(certificate)),
                                     host=origins[4].split("://")[1])
        try:
            connection.request("GET", "/cluster-source.m3u8")
            response = connection.getresponse()
            assert response.status == 200 and response.read().startswith(b"#EXTM3U")
        finally:
            connection.close()

        leader.call("PUT", "/process/shared-source", {"shared_outputs": {}})
        assert "shared_outputs" not in leader.call("GET", "/process/shared-source")

        def fenced():
            status, state = consumer.request("GET", state_path)
            return status == 404 or (status == 200 and state["pid"] != previous_pid)

        eventually(fenced, "consumer did not replace its explicit reader")
        def running_with_discovered_reader():
            status, state = consumer.request("GET", state_path)
            if status == 200 and state["pid"] > 0 and state["pid"] != previous_pid:
                return state["pid"] if media_running(leader, consumer.id, "shared-sink") else None
            return None

        previous_pid = eventually(running_with_discovered_reader,
                                  "consumer did not decode using the first discovered reader")
        leader.call("PUT", "/reallocation", {"id": "shared-source", "node": 3})
        eventually(fenced, "consumer kept running under the previous producer lease")
        eventually(lambda: media_running(leader, 3, "shared-source"), "producer relocation did not complete")
        after = eventually(lambda: media_running(leader, consumer.id, "shared-sink"),
                           "consumer did not reconnect after producer relocation")
        assert after["assignment"]["epoch"] == before["assignment"]["epoch"]
        status, state = consumer.request("GET", state_path)
        assert status == 200 and state["pid"] > 0 and state["pid"] != previous_pid
        status, config = consumer.request("GET", "/api/v3/process/shared-sink/config")
        assert status == 200 and config["input"][0]["address"] == origins[3] + "/cluster-source.m3u8"
        assert (root / "node-3/media/cluster-source.m3u8").is_file()
        eventually(lambda: redirected(3), "legacy playback did not follow producer relocation")
        leader.call("PUT", "/process/shared-source/command", {"command": "stop"})
        eventually(lambda: ingress.request("GET", legacy_url, auth=False)[0] == 503,
                   "legacy playback still redirects after producer stop")
        eventually(lambda: consumer.request("GET", state_path)[0] == 404,
                   "consumer did not stop when the producer stopped")
        leader.call("PUT", "/process/shared-sink/command", {"command": "stop"})
        for name in ("shared-source", "shared-sink"):
            eventually(lambda: leader.call("GET", f"/process/{name}")["assignment"] is None,
                       f"{name} lease was not cleared")
            leader.call("DELETE", f"/process/{name}")
        leader.call("DELETE", "/alias/rule?pattern=%5E%2Flegacy-live.m3u8%24")
        print("Cross-node HLS followed the discovered HTTPS reader after relocation and stopped when fenced.", flush=True)
    except AssertionError:
        for name in ("shared-source", "shared-sink"):
            for resource in ("state", "report"):
                status, payload = leader.request("GET", f"/api/v3/cluster/process/{name}/{resource}")
                print(f"{name} {resource} ({status}): {str(payload)[-4000:]}", flush=True)
        raise


def verify_transport_readers(leader, consumer):
    for protocol, muxer, codec in (("rtmp", "flv", "libx264"), ("srt", "mpegts", "mpeg2video")):
        source_id = f"{protocol}-source"
        sink_id = f"{protocol}-sink"
        leader.call("POST", "/process", {
            "id": source_id, "autostart": True, "placement": {"node": 4},
            "input": [{"id": "test", "address": "testsrc2=size=128x72:rate=25",
                       "options": ["-re", "-f", "lavfi"]}],
            "output": [{"id": "feed", "address": f"{{{protocol},name=cluster-{protocol}}}",
                        "options": ["-threads", "1", "-c:v", codec, "-g", "25", "-f", muxer]}],
        })
        reference = f"#{source_id}:output=feed:source={protocol}"
        leader.call("POST", "/process", {
            "id": sink_id, "autostart": True, "placement": {"node": consumer.id},
            "reconnect": True, "reconnect_delay_seconds": 1, "reconnect_max_retries": 30,
            "input": [{"id": "feed", "address": reference}],
            "output": [{"id": "decoded", "address": "-", "options": ["-threads", "1", "-f", "null"]}],
        })
        try:
            def running():
                return media_running(leader, consumer.id, sink_id)
            eventually(running, f"consumer did not decode authenticated {protocol.upper()} on node 4")
            path = f"/api/v3/process/{sink_id}/state"
            previous_pid = consumer.request("GET", path)[1]["pid"]
            leader.call("PUT", "/reallocation", {"id": source_id, "node": 3})
            eventually(lambda: media_running(leader, 3, source_id), f"{protocol.upper()} producer did not relocate")
            def replaced():
                status, state = consumer.request("GET", path)
                return status == 200 and state["pid"] != previous_pid and running()
            eventually(replaced, f"consumer did not follow authenticated {protocol.upper()} to node 3")
            assert leader.call("GET", f"/process/{sink_id}/config")["input"][0]["address"] == reference
            for identifier in (source_id, sink_id):
                status, report = leader.request("GET", f"/api/v3/cluster/process/{identifier}/report")
                assert status == 200 and all(secret not in json.dumps(report)
                                             for secret in (TRANSPORT_TOKENS[protocol], SRT_PASSPHRASE))
            leader.call("PUT", f"/process/{source_id}/command", {"command": "stop"})
            eventually(lambda: consumer.request("GET", path)[0] == 404,
                       f"consumer kept running after the {protocol.upper()} producer stopped")
            leader.call("PUT", f"/process/{sink_id}/command", {"command": "stop"})
            for identifier in (sink_id, source_id):
                eventually(lambda: leader.call("GET", f"/process/{identifier}")["assignment"] is None,
                           f"{identifier} lease was not cleared")
                leader.call("DELETE", f"/process/{identifier}")
        except AssertionError:
            for identifier in (source_id, sink_id):
                _, report = leader.request("GET", f"/api/v3/cluster/process/{identifier}/report")
                print(f"{identifier} report: {str(report)[-2000:]}", flush=True)
            raise
        print(f"Authenticated {protocol.upper()} readers decoded across workers and followed relocation.", flush=True)


def verify_zone_routing(leader, fixture):
    leader.call("POST", "/zone", {"id": "zone-west", "limits": {}})
    leader.call("POST", "/zone", {"id": "zone-east", "limits": {}})
    job = "zone-fixture"
    leader.call("POST", "/process", {**fixture, "id": job, "zone": "zone-west", "placement": {}})
    eventually(lambda: media_running(leader, 4, job), "process zone did not select the west worker")
    preview = leader.call("PUT", "/reallocation", {"id": job, "node": 3, "dry_run": True})
    assert preview["eligible_nodes"] == []
    leader.call("PUT", "/reallocation", {"id": job, "node": 3}, expected=409)
    leader.call("PUT", "/reallocation", [
        {"target_node_id": "3", "process_ids": [{"id": job}]},
    ], expected=409)
    leader.call("PUT", f"/process/{job}", {"zone": "zone-east"})
    eventually(lambda: media_running(leader, 3, job), "zone edit did not move the process to the east worker")
    leader.call("PUT", f"/process/{job}", {"placement": {"zone": "zone-west"}})
    eventually(lambda: media_running(leader, 4, job), "explicit placement zone did not take precedence")
    leader.call("PUT", f"/process/{job}/command", {"command": "stop"})
    eventually(lambda: leader.call("GET", f"/process/{job}")["assignment"] is None,
               "zone test lease was not cleared")
    leader.call("DELETE", f"/process/{job}")
    print("Process zones constrained assignments and relocation; placement.zone took precedence.", flush=True)


def verify_impaired_write(leader, links):
    voters = {1, 2, 3}
    delayed = [link for (source, destination), link in links.items()
               if source != destination and source in voters and destination in voters]
    target = next(node for node in sorted(voters) if node != leader.id)
    interrupted = links[leader.id, target]
    for link in delayed:
        link.delay = 0.035
    try:
        interrupted.cut_next.set()
        path = "/db/kv/interrupted-write"
        committed = leader.call("PUT", path, {"value": "committed", "expected": 0})
        assert interrupted.cut_observed.wait(3), "fault fixture did not interrupt a voter connection"
        assert leader.call("GET", path)["revision"] == committed["revision"]
        leader.call("PUT", path, {"value": "duplicate", "expected": 0}, expected=409)
        assert leader.call("GET", path)["value"] == "committed"
    finally:
        interrupted.cut_next.clear()
        for link in delayed:
            link.delay = 0
    print("A quorum committed exactly one CAS through delayed voter links and a severed connection.", flush=True)


def restore_stopped_member(binary, node):
    assert node.process.poll() is not None
    database = node.directory / "core.sqlite"
    archive = node.directory / "member-backup.sqlite"
    retired = node.directory / "retired-data"
    retired.mkdir()
    environment = {**os.environ, "CORE_DATABASE_PATH": str(database)}
    checksum = subprocess.check_output([binary, "backup", archive], env=environment, text=True).strip()
    command = [binary, "restore", archive, "--sha256"]
    rejected = subprocess.run([*command, checksum], env=environment,
                              capture_output=True, timeout=10)
    assert rejected.returncode != 0 and database.is_file(), "restore accepted an existing member database"
    for suffix in ("", "-wal", "-shm", "-journal"):
        file = node.directory / (database.name + suffix)
        if file.exists():
            file.rename(retired / file.name)
    rejected = subprocess.run([*command, ("0" if checksum[0] != "0" else "1") + checksum[1:]],
                              env=environment, capture_output=True, timeout=10)
    assert rejected.returncode != 0 and b"SHA-256" in rejected.stderr and not database.exists()
    subprocess.run([*command, checksum], env=environment, check=True, timeout=10)
    return archive, checksum


def verify_wrong_member_restore(binary, archived, node):
    archive, checksum = archived
    environment = {
        **os.environ,
        "CORE_DATABASE_PATH": str(node.directory / "wrong-identity.sqlite"),
        "CORE_BIND_ADDR": "127.0.0.1:0",
        "CORE_STORAGE_DISK_DIR": str(node.directory / "media"),
        "CORE_API_AUTH_PASSWORD": PASSWORD,
        "CORE_CLUSTER_ENABLE": "true",
        "CORE_CLUSTER_CONFIG": str(node.options),
        "CORE_HOST_AUTO": "false",
    }
    subprocess.run([binary, "restore", archive, "--sha256", checksum], env=environment,
                   check=True, timeout=10)
    rejected = subprocess.run([binary], env=environment, capture_output=True, timeout=10)
    assert rejected.returncode != 0 and b"database belongs to another cluster node" in rejected.stderr


def verify_placement_groups(leader, fixture, link_to_worker):
    leader.call("POST", "/process", {
        **fixture, "id": "invalid-group", "placement": {"affinity": "contains whitespace"},
    }, expected=400)
    link_to_worker.up.clear()
    try:
        eventually(lambda: leader.request("GET", "/api/v3/cluster/node/4/version")[0] == 503,
                   "the leader could still reach the isolated worker")
        problem = leader.call("POST", "/process", {
            **fixture, "id": "unconfirmed-group", "placement": {"affinity": "p"},
        }, expected=409)
        assert "support placement groups" in " ".join(problem["details"])
    finally:
        link_to_worker.up.set()
    leader.call("PUT", "/node/4/state", {"failure_domain": "rack-c"}, expected=409)
    leader.call("PUT", "/node/4/state", {"state": "maintenance"})
    leader.call("PUT", "/node/4/state", {"failure_domain": "rack-c"})
    assert leader.call("GET", "/node/4/state")["labels"]["failure_domain"] == "rack-c"
    leader.call("PUT", "/node/4/state", {"state": "online"})
    jobs = [
        ("affinity-anchor", {"affinity": "fixture-pipeline", "failure_domain_group": "fixture-redundancy", "node": 2}, 2),
        ("affinity-peer", {"affinity": "fixture-pipeline", "preferred": 3}, 2),
        ("spread-peer", {"failure_domain_group": "fixture-redundancy", "preferred": 3}, 4),
    ]
    for key, placement, expected in jobs:
        leader.call("POST", "/process", {**fixture, "id": key, "placement": placement})

        def assigned():
            state = leader.call("GET", f"/process/{key}/state")
            return state["exec"] == "running" and state["assignment"]["node"] == expected

        eventually(assigned, f"{key} did not run on the node selected by its placement group")
        observed = leader.call("GET", f"/process/{key}")["placement"]
        assert placement.items() <= observed.items()
    for key in ("affinity-peer", "spread-peer"):
        preview = leader.call("PUT", "/reallocation", {"id": key, "node": 3, "dry_run": True})
        assert preview["eligible_nodes"] == []
        leader.call("PUT", "/reallocation", {"id": key, "node": 3}, expected=409)
        assert leader.call("GET", f"/process/{key}/state")["exec"] == "running"
    leader.call("PUT", "/process/affinity-peer", {"placement": {"affinity": "changed"}}, expected=409)
    for key, _, _ in jobs:
        leader.call("PUT", f"/process/{key}/command", {"command": "stop"})
    for key, _, _ in jobs:
        eventually(lambda: leader.call("GET", f"/process/{key}")["assignment"] is None,
                   f"{key} retained its lease after stopping")
        leader.call("DELETE", f"/process/{key}")
    print("Pipeline affinity and failure-domain separation passed on real workers.", flush=True)


def verify_transport_rotation(nodes, elected, links, root):
    rotated = root / "rotated-transport"
    rotated.mkdir()
    originals = {node.id: json.loads(node.options.read_text()) for node in nodes.values()}
    provisioned = {id for settings in originals.values() for id in settings["peers"]}
    certificates(rotated, sorted(provisioned), ca_name="Rotated cluster fixture")
    overlap = rotated / "overlap.pem"
    overlap.write_bytes((root / "ca.pem").read_bytes() + (rotated / "ca.pem").read_bytes())
    pids = {node.id: node.process.pid for node in nodes.values()}

    def reload(node, options, expected=200):
        staged = node.options.with_suffix(".next")
        staged.write_text(json.dumps(options))
        staged.replace(node.options)
        node.call("PUT", "/tls/reload", expected=expected)

    def barrier(key):
        leader = eventually(elected, f"cluster lost its leader during {key}")
        leader.call("PUT", f"/db/kv/rotation-{key}", {"value": key})
        return leader

    target = elected()
    assert target.request("PUT", "/api/v3/cluster/tls/reload", auth=False)[0] in (401, 403)
    target.call("PUT", "/leave", {"id": "999"}, expected=404)
    follower = next(node for node in nodes.values() if node.id != target.id)
    follower.call("PUT", "/leave", {"id": "4"}, expected=503)
    assert any(node["id"] == "4" for node in target.call("GET", "/node"))

    bad = {**originals[target.id], "private_key": str(root / f"{follower.id}.key")}
    reload(target, bad, expected=409)
    barrier("invalid")
    pending = {}
    for node in nodes.values():
        settings = json.loads(json.dumps(originals[node.id]))
        settings["ca"] = str(overlap)
        for id, peer in settings["peers"].items():
            peer["next_certificate"] = str(rotated / f"{id}.pem")
        pending[node.id] = settings
        reload(node, settings)
        barrier(f"overlap-{node.id}")

    def check_peer(root_for_peer, accepted):
        target = eventually(elected, "leader unavailable for TLS check")
        peer = next(node for node in nodes.values() if node.id != target.id)
        context = ssl.create_default_context(cafile=str(overlap))
        context.load_cert_chain(root_for_peer / f"{peer.id}.pem", root_for_peer / f"{peer.id}.key")
        conn = HTTPSConnection("127.0.0.1", links[peer.id, target.id].port, timeout=4, context=context)
        try:
            conn.request("POST", "/internal/cluster/v1/read-fence",
                         headers={"x-castvane-cluster": "fixture"})
            with conn.getresponse() as response:
                status = response.status
                response.read()
        except OSError:
            if accepted:
                raise
        else:
            assert status == 200 and accepted
        finally:
            conn.close()

    check_peer(root, True)
    check_peer(rotated, True)
    for node in nodes.values():
        settings = pending[node.id]
        settings.update(certificate=str(rotated / f"{node.id}.pem"), private_key=str(rotated / f"{node.id}.key"))
        reload(node, settings)
        barrier(f"identity-{node.id}")
    node = follower
    settings = pending[node.id]
    reload(node, {**settings, "certificate": originals[node.id]["certificate"],
                  "private_key": originals[node.id]["private_key"]})
    barrier("rollback")
    reload(node, settings)
    for node in nodes.values():
        settings = pending[node.id]
        for peer in settings["peers"].values():
            peer["certificate"] = peer.pop("next_certificate")
        reload(node, settings)
        barrier(f"prune-{node.id}")
    check_peer(root, False)
    check_peer(rotated, True)
    for node in nodes.values():
        settings = pending[node.id]
        settings["ca"] = str(rotated / "ca.pem")
        reload(node, settings)
        barrier(f"ca-{node.id}")
    assert pids == {node.id: node.process.pid for node in nodes.values()}
    print("Live mTLS identity and CA rotation, rollback, and old-pin retirement passed.", flush=True)


def verify_worker_playout(leader, worker):
    source = os.environ.get("CASTVANE_TEST_FFMPEG")
    probe = os.environ.get("CASTVANE_TEST_FFPROBE")
    if not source or not probe:
        return
    files = []
    for pattern in ("testsrc2=s=96x64:r=10", "color=blue:s=96x64:r=10"):
        path = worker.directory / f"playout-{len(files)}.ts"
        result = subprocess.run(
            [source, "-nostdin", "-v", "error", "-f", "lavfi", "-i", pattern,
             "-t", "20", "-threads", "1", "-c:v", "mpeg2video", "-bf", "0", "-g", "5", str(path)],
            capture_output=True, timeout=15,
        )
        if result.returncode:
            raise RuntimeError(result.stderr.decode(errors="replace"))
        files.append(path)
    leader.call("POST", "/process", {
        "id": "playout-fixture", "autostart": True, "placement": {"node": worker.id},
        "input": [{"id": "feed", "address": f"playout:{files[0]}", "options": ["-re"]}],
        "output": [{"id": "out", "address": "-", "options": ["-c", "copy", "-f", "null"]}],
    })
    base = "/api/v3/cluster/process/playout-fixture/playout/feed"

    def running():
        code, result = leader.request("GET", f"{base}/status")
        return code == 200 and result["input"]["state"] == "running" and result["input"]["packet"] > 0

    eventually(running, "worker playout never started")
    local_state = "/api/v3/process/playout-fixture/state"
    code, initial = worker.request("GET", local_state)
    assert code == 200 and initial["pid"] > 0
    code, response = leader.request("PUT", f"{base}/stream", str(files[1]).encode(), timeout=14)
    assert (code, response) == (204, b"")
    assert leader.request("GET", f"{base}/status")[1]["url"] == str(files[1])
    assert leader.request("GET", f"{base}/reopen", timeout=14) == (200, b"OK")
    code, jpeg = leader.request("GET", f"{base}/keyframe/preview.jpg", timeout=14)
    assert code == 200 and jpeg.startswith(b"\xff\xd8")
    assert worker.request("GET", local_state)[1]["pid"] == initial["pid"]
    leader.call("PUT", "/process/playout-fixture/command", {"command": "stop"})
    eventually(
        lambda: leader.call("GET", "/process/playout-fixture")["assignment"] is None,
        "worker retained the stopped playout assignment",
    )
    leader.call("DELETE", "/process/playout-fixture")
    print("Worker playout status, hot switching, reopen, and keyframe forwarding passed.", flush=True)


def compare_go_cluster(reference, directory, leader):
    directory.mkdir()
    api, raft = ports(2)
    environment = {
        "PATH": os.environ["PATH"],
        "HOME": str(directory),
        "CORE_ADDRESS": f"127.0.0.1:{api}",
        "CORE_CLUSTER_ADDRESS": f"127.0.0.1:{raft}",
        "CORE_CLUSTER_ENABLE": "true",
        "CORE_CLUSTER_STARTUP_TIMEOUT_SEC": "8",
        "CORE_HOST_AUTO": "false",
        "CORE_UPDATE_CHECK": "false",
        "CORE_API_AUTH_ENABLE": "true",
        "CORE_API_AUTH_DISABLE_LOCALHOST": "false",
        "CORE_API_AUTH_USERNAME": "admin",
        "CORE_API_AUTH_PASSWORD": PASSWORD,
        "CORE_STORAGE_DISK_DIR": str(directory / "media"),
    }

    def request(method, path, payload=None, token=None):
        headers = {"Authorization": f"Bearer {token}"} if token else {}
        if payload is not None:
            headers["Content-Type"] = "application/json"
        conn = HTTPConnection("127.0.0.1", api, timeout=4)
        try:
            conn.request(method, path, None if payload is None else json.dumps(payload), headers)
            reply = conn.getresponse()
            return reply.status, reply.headers.get_content_type(), json.loads(reply.read(262144))
        finally:
            conn.close()

    with (directory / "output.log").open("wb") as log:
        process = subprocess.Popen([reference], cwd=directory, env=environment, stdout=log, stderr=log)
        try:
            _, _, login = eventually(
                lambda: request("POST", "/api/login", {"username": "admin", "password": PASSWORD}),
                "reference API did not start",
            )
            token = login["access_token"]
            prefix = "/api/v3/cluster"
            eventually(lambda: request("GET", prefix + "/healthy", token=token) == (200, "application/json", True),
                       "reference cluster did not elect a leader")
            for method, path, payload in (
                ("GET", "/db/kv?format=legacy", None),
                ("GET", "/db/locks?format=legacy", None),
                ("PUT", "/reallocation", []),
            ):
                status, kind, value = request(method, prefix + path, payload, token)
                assert (status, kind) == (200, "application/json")
                assert leader.request(method, prefix + path, payload) == (status, value)
            code, _, _ = request("GET", prefix + "/db/locks?format=legacy")
            assert code in (401, 403)
            assert leader.request("GET", prefix + "/db/locks?format=legacy", auth=False)[0] == code
            status, kind, snapshot = request("GET", prefix + "/snapshot", token=token)
            assert (status, kind) == (200, "application/octet-stream") and set(snapshot) == {"Data", "Metadata"}
            assert set(leader.call("GET", "/snapshot")) == {"snapshot_index", "applied_index"}
            print("Matched four isolated Go cluster contracts and confirmed the snapshot format difference.", flush=True)
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def exercise(binary, root, origins, certificate, upgrade_from=None, go_reference=None):
    ids = (1, 2, 3, 4)
    certificates(root, (*ids, 5))
    assigned_ports = ports(9)
    api_ports, raft_ports, expired_port = assigned_ports[:4], assigned_ports[4:8], assigned_ports[8]
    links = {(source, destination): Link(port)
             for source in ids for destination, port in zip(ids, raft_ports)}
    transports = transport_fixture(origins)

    def configure_readers(options):
        options["playback_routes"] = {"/hls/live.stream.m3u8": {"process": "shared-source", "output": "hls"}}
        for node, listeners in transports.items():
            peer = options["peers"][str(node)]
            for protocol, listener in listeners.items():
                peer[f"{protocol}_reader"] = {
                    "origin": f"{protocol}://{listener}",
                    "token_secret": f"FIXTURE_{protocol.upper()}",
                }
                if protocol == "srt":
                    peer["srt_reader"]["passphrase_secret"] = "FIXTURE_SRT_PASSPHRASE"
        return options

    def peer_list(source):
        peers = {
            str(node): {"address": f"https://127.0.0.1:{links[source, node].port}",
                   "certificate": str(root / f"{node}.pem"),
                   "playback_origin": origins.get(node, f"https://worker-{node}.example.test"),
                   "node": {"name": f"node-{node}", "role": {1: "control", 4: "worker"}.get(node, "combined"),
                            "zones": {3: ["zone-east"], 4: ["zone-west"]}.get(node, []),
                            "labels": {"failure_domain": "rack-b" if node == 4 else "rack-a"}}}
            for node in ids
        }
        peers["5"] = {"address": f"https://127.0.0.1:{expired_port}", "certificate": str(root / "5.pem")}
        if upgrade_from is None:
            set_enrollment_windows(peers)
        return peers

    def set_enrollment_windows(peers):
        peers["4"]["enrollment_expires_at"] = "2099-01-01T00:00:00Z"
        peers["5"]["enrollment_expires_at"] = "2000-01-01T00:00:00Z"

    cohort = {
        node: Node(upgrade_from or binary, root, node, api, (configure_readers if upgrade_from is None else dict)({
            "cluster": "fixture", "id": node, "bind": f"127.0.0.1:{raft}", "lease_ms": 8000,
            "peers": peer_list(node), "bootstrap": [1, 2, 3] if node == 1 else [],
            "certificate": str(root / f"{node}.pem"), "private_key": str(root / f"{node}.key"),
            "ca": str(root / "ca.pem"),
            **({"gpu_sessions": {GPU_FIXTURE: {"encode": 1}}}
               if node == 4 and upgrade_from is None else {}),
        }), transports)
        for node, api, raft in zip(ids, api_ports, raft_ports)
    }

    def leader():
        return next((node for node in cohort.values() if node.leader()), None)

    try:
        for node in cohort.values():
            node.start()
        leader_node = eventually(leader, "Raft did not elect a quorum-backed leader")
        assert leader_node.request("GET", "/api/v3/cluster", auth=False)[0] in (401, 403)
        if go_reference is not None:
            compare_go_cluster(go_reference, root / "go-reference", leader_node)
        if upgrade_from is not None:
            old_resource_status, _ = leader_node.request("GET", "/api/v3/cluster/node/2/resources")
            assert old_resource_status in (200, 404, 503)
            schema_status, old_schema = leader_node.request("GET", "/api/swagger/doc.json")
            assert schema_status == 200
            old_process = old_schema["paths"]["/api/v3/cluster/process"]["post"]
            old_properties = old_process.get("requestBody", {}).get("content", {}).get(
                "application/json", {}).get("schema", {}).get("properties", {})
            old_supports_references = "shared_outputs" in old_properties
            leader_node.call("POST", "/zone", {"id": "zone-west"})
            leader_node.call("POST", "/process", {
                "id": "legacy-zone", "zone": "zone-west",
                "input": [{"id": "test", "address": "testsrc2", "options": ["-f", "lavfi"]}],
                "output": [{"id": "out", "address": "-", "options": ["-f", "null"]}],
            })
            zone_preview = {"id": "legacy-zone", "node": 2, "dry_run": True}
            leader_node.call("PUT", "/db/kv/pre-upgrade", {"value": "retained"})
            for index in range(68):
                leader_node.call("PUT", f"/db/kv/pre-upgrade-{index}", {"value": index})
            eventually(lambda: leader_node.call("GET", "/snapshot")["snapshot_index"],
                       "older build did not persist a snapshot")
            upgraded = set()
            for voter in (2, 3, 1, 4):
                member = cohort[voter]
                member.stop()
                member.binary = binary
                options = json.loads(member.options.read_text())
                set_enrollment_windows(options["peers"])
                configure_readers(options)
                if voter == 4:
                    options["gpu_sessions"] = {GPU_FIXTURE: {"encode": 1}}
                member.options.write_text(json.dumps(options))
                member.start()
                upgraded.add(voter)
                leader_node = eventually(leader, "no quorum after rolling upgrade")
                if voter == 2:
                    if leader_node.id != voter:
                        status, _ = leader_node.request("PUT", f"/api/v3/cluster/transfer/{voter}")
                        if status == 200:
                            leader_node = eventually(lambda: member if member.leader() else None,
                                                     "upgraded voter did not take leadership")
                        else:
                            assert status == 404, "leadership handoff during the upgrade failed"
                    if leader_node.id == voter:
                        status, problem = leader_node.request("PUT", "/api/v3/cluster/reallocation/cancel", {
                            "id": "missing-upgrade-job", "revision": 1, "epoch": 1,
                        })
                        assert status in (404, 409), (status, problem)
                        if status == 409:
                            assert "support relocation cancellation" in " ".join(problem["details"])
                        status, problem = leader_node.request("POST", "/api/v3/cluster/process",
                                                              gpu_job("mixed-version-gpu"))
                        assert status == (409 if old_resource_status == 404 else 200), (status, problem)
                        if status == 409:
                            assert "support GPU session reservations" in " ".join(problem["details"])
                            print("Mixed-version cluster rejected a GPU session reservation.", flush=True)
                        else:
                            leader_node.call("DELETE", "/process/mixed-version-gpu")
                        fixture = gpu_job("mixed-version-reference")
                        fixture.pop("placement")
                        fixture["autostart"] = False
                        fixture["shared_outputs"] = {"output": "https://media.example.test/fixture"}
                        status, problem = leader_node.request("POST", "/api/v3/cluster/process", fixture)
                        assert status == (200 if old_supports_references else 409), (status, problem)
                        if status == 409:
                            assert "support cluster process references" in " ".join(problem["details"])
                            print("Mixed-version cluster rejected a shared process output.", flush=True)
                        else:
                            leader_node.call("DELETE", "/process/mixed-version-reference")
                assert leader_node.call("GET", "/db/kv/pre-upgrade")["value"] == "retained"
                assert leader_node.call("GET", "/db/kv/pre-upgrade-67")["value"] == 67
                leader_node.call("PUT", f"/db/kv/upgrade-step-{voter}", {"value": voter})
                if voter in (2, 3) and leader_node.id in upgraded:
                    eventually(lambda: leader_node.call("PUT", "/reallocation", zone_preview)["eligible_nodes"] == [2],
                               "zone routing activated before the older voter was upgraded")
            for voter in (2, 3, 1, 4):
                assert leader_node.call("GET", f"/db/kv/upgrade-step-{voter}")["value"] == voter
            eventually(lambda: leader_node.request("PUT", "/api/v3/cluster/reallocation",
                                                   {"id": "legacy-zone", "node": 2})[0] == 409,
                       "existing process zone did not constrain placement after the rolling upgrade")
            leader_node.call("DELETE", "/process/legacy-zone")
            leader_node.call("DELETE", "/zone/zone-west")
            print("Rolling upgrade retained pre-upgrade snapshots and writes during the rollout.", flush=True)

        def control_readiness():
            code, body = cohort[1].request("GET", "/readyz", auth=False)
            return code == 200 and body["cluster_joined"] is True and body["ffmpeg_required"] is False and body["ffmpeg"] is False
        eventually(control_readiness, "control-only voter incorrectly requires FFmpeg")

        context = ssl.create_default_context(cafile=str(root / "ca.pem"))
        try:
            with socket.create_connection(("127.0.0.1", raft_ports[0]), timeout=3) as raw:
                with context.wrap_socket(raw, server_hostname="127.0.0.1") as peer:
                    peer.sendall(b"POST /internal/cluster/v1/telemetry HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n")
                    assert b"200 OK" not in peer.recv(1024)
        except (OSError, ssl.SSLError):
            pass

        context.load_cert_chain(root / "1.pem", root / "1.key")
        with socket.create_connection(("127.0.0.1", raft_ports[0]), timeout=3) as raw:
            with context.wrap_socket(raw, server_hostname="127.0.0.1") as peer:
                peer.sendall(b"POST /internal/cluster/v1/telemetry HTTP/1.1\r\nHost: localhost\r\n"
                             b"X-Castvane-Cluster: different-cluster\r\nContent-Length: 0\r\n\r\n")
                assert b"403 Forbidden" in peer.recv(1024)

        started = time.monotonic()
        if upgrade_from is None:
            assert leader_node.call("GET", "/db/kv?format=legacy") == {}
        assert leader_node.call("GET", "/db/locks?format=legacy") == []
        assert leader_node.call("PUT", "/reallocation", []) == "OK"
        first = leader_node.call("PUT", "/db/kv/fixture", {"value": "initial", "expected": 0})
        leader_node.call("PUT", "/db/kv/fixture", {"value": "stale", "expected": 0}, expected=409)
        assert leader_node.call("GET", "/db/kv/fixture")["revision"] == first["revision"]
        leader_node.call("PUT", "/db/kv/legacy-object", {"value": {"nested": True}})
        assert leader_node.call("GET", "/db/kv?format=native")["fixture"]["revision"] == first["revision"]
        legacy = leader_node.call("GET", "/db/kv?format=legacy")
        assert legacy["fixture"] == {"value": "initial", "updated_at": "0001-01-01T00:00:00Z"}
        assert json.loads(legacy["legacy-object"]["value"]) == {"nested": True}
        assert leader_node.call("GET", "/db/kv?format=bogus", expected=400)["code"] == 400
        assert leader_node.call("DELETE", "/db/kv/fixture?expected=bogus", expected=400)["code"] == 400
        lock = leader_node.call("PUT", "/db/locks/job", {"owner": 1, "ttl_ms": 10000})
        native_lock = leader_node.call("GET", "/db/locks")["job"]
        assert native_lock == {"owner": 1, **lock}
        legacy_lock, = leader_node.call("GET", "/db/locks?format=legacy")
        assert legacy_lock.keys() == {"name", "valid_until"} and legacy_lock["name"] == "job"
        expiry = datetime.fromisoformat(legacy_lock["valid_until"])
        assert round(expiry.timestamp() * 1000) == lock["expires_ms"]
        assert leader_node.call("DELETE", "/db/locks/job?owner=invalid", expected=400)["code"] == 400
        leader_node.call("PUT", "/db/locks/job", {"owner": 2, "ttl_ms": 10000}, expected=409)
        leader_node.call("DELETE", f"/db/locks/job?owner=1&token={lock['token']}")
        assert leader_node.call("GET", "/db/locks?format=legacy") == []
        leader_node.call("PUT", "/db/locks/short", {"owner": 1, "ttl_ms": 1})
        eventually(lambda: leader_node.call("GET", "/db/locks?format=legacy") == [],
                   "legacy lock view included an expired lease")
        for idx in range(72):
            leader_node.call("PUT", f"/db/kv/checkpoint-{idx}", {"value": idx, "expected": 0})
        print(f"72 durable writes plus CAS and lock checks {time.monotonic() - started:.3f}s", flush=True)
        verify_impaired_write(leader_node, links)
        eventually(lambda: leader_node.call("GET", "/snapshot")["snapshot_index"], "snapshot did not compact log")

        rule = {"domain": "$none", "types": ["api"], "resource": "/api/v3/config", "actions": ["read"]}
        created = leader_node.call("POST", "/iam/user", {
            "name": "fixture-user", "auth": {"api": {"userpass": PASSWORD}}, "policies": [rule],
        })
        assert created["auth"]["api"]["userpass"] == ""
        assert leader_node.request("GET", "/api/v3/iam/user/fixture-user")[1] == created
        assert leader_node.call("GET", "/db/user/fixture-user") == created
        assert any(row["name"] == "fixture-user" for row in leader_node.call("GET", "/db/user"))
        assert leader_node.call("GET", "/iam/policies") == [{"name": "fixture-user", **rule}]
        assert leader_node.call("GET", "/db/policies") == [{"name": "fixture-user", **rule}]
        assert leader_node.call("PUT", "/iam/reload") == "OK"
        eventually(lambda: {row["id"] for row in leader_node.call("GET", "/db/node")} == {"1", "2", "3"},
                   "committed node inventory did not converge")
        assert leader_node.call("GET", "/db/process") == []
        assert leader_node.call("GET", "/db/map/process") == {}
        assert leader_node.call("GET", "/db/map/reallocate") == {}
        scope = "?domain=fixture"
        delegate_rule = {"domain": "fixture", "types": ["iam"], "resource": "scoped-*",
                         "actions": ["read", "write"]}
        leader_node.call("POST", "/iam/user", {
            "name": "fixture-delegate", "auth": {"api": {"userpass": PASSWORD}},
            "policies": [delegate_rule],
        })
        status, tokens = leader_node.request("POST", "/api/login",
                                             {"username": "fixture-delegate", "password": PASSWORD},
                                             auth=False)
        assert status == 200
        root = leader_node.token
        leader_node.token = tokens["access_token"]
        try:
            assert leader_node.request("POST", f"/api/v3/iam/user{scope}", {
                "name": "scoped-child", "auth": {"api": {"userpass": PASSWORD}},
            })[0] == 200
            assert [row["name"] for row in leader_node.call("GET", f"/iam/user{scope}")] == ["scoped-child"]
            leader_node.call("GET", "/db/user/scoped-child", expected=403)
            leader_node.call("PUT", f"/iam/user/scoped-child/policy{scope}", [rule], expected=403)
            leader_node.call("PUT", f"/iam/user/scoped-child{scope}", {"superuser": True}, expected=403)
            assert leader_node.call("PUT", f"/iam/user/scoped-child{scope}",
                                    {"name": "scoped-renamed"})["name"] == "scoped-renamed"
            leader_node.call("GET", f"/iam/user/scoped-child{scope}", expected=404)
            assert leader_node.call("DELETE", f"/iam/user/scoped-renamed{scope}") == "OK"
            leader_node.call("PUT", "/iam/user/fixture-user/revoke", expected=403)
        finally:
            leader_node.token = root
            leader_node.call("DELETE", "/iam/user/fixture-delegate")

        leader_node.call("POST", "/zone", {"id": "test-zone", "limits": {"memory_mbytes": 64}})
        leader_node.call("POST", "/alias", {"pattern": "^/test-alias$", "target": "/fixture.txt"})

        started = time.monotonic()
        leader_node.call("POST", "/node/5", expected=409)
        leader_node.call("PUT", "/membership", [1, 2, 3, 5], expected=409)
        leader_node.call("GET", "/node/5", expected=404)
        leader_node.call("POST", "/node/4")
        assert any(node["id"] == "4" and not node["voter"] for node in leader_node.call("GET", "/node"))
        print(f"learner enrollment {time.monotonic() - started:.3f}s", flush=True)
        local_version = cohort[4].request("GET", "/api")[1]["version"]
        assert leader_node.call("GET", "/node/4/version") == local_version
        leader_node.call("GET", "/node/999/version", expected=404)
        leader_node.call("PUT", "/transfer/4", expected=400)
        leader_node.call("PUT", "/transfer/999", expected=404)
        leader_node.call("PUT", f"/transfer/{leader_node.id}")
        target = next(voter for voter in (1, 2, 3) if voter != leader_node.id)
        assert leader_node.request("PUT", f"/api/v3/cluster/transfer/{target}", auth=False)[0] in (401, 403)
        assert leader_node.call("PUT", f"/transfer/{target}") == "OK"
        leader_node = eventually(lambda: cohort[target] if cohort[target].leader() else None,
                                 "the requested voter did not become leader")
        assert leader_node.id == target
        assert leader_node.call("GET", "/db/kv/checkpoint-71")["value"] == 71
        print(f"Targeted leadership transfer to voter {target} preserved committed state.", flush=True)

        # The newly enrolled worker must receive and install a snapshot or catch up before auth succeeds.
        worker = cohort[4]
        def managed_login():
            status, data = worker.request("POST", "/api/login", {"username": "fixture-user", "password": PASSWORD}, auth=False)
            return data if status == 200 else None
        managed = eventually(managed_login, "replicated identity was unavailable on learner")
        root_token = worker.token
        worker.token = managed["access_token"]
        assert worker.request("GET", "/api/v3/config")[0] == 200
        leader_node.call("PUT", "/iam/user/fixture-user/revoke")
        eventually(lambda: worker.request("GET", "/api/v3/config")[0] in (401, 403),
                   "explicit revocation did not reach learner")
        worker.token = managed["refresh_token"]
        assert worker.request("GET", "/api/login/refresh")[0] == 401
        worker.token = eventually(managed_login, "revoked account could not sign in again")["access_token"]
        leader_node.call("PUT", "/iam/user/fixture-user", {"active": False})
        eventually(lambda: worker.request("GET", "/api/v3/config")[0] in (401, 403), "revocation did not reach learner")
        worker.token = root_token
        verify_transport_rotation(cohort, leader, links, worker.directory.parent)
        leader_node = eventually(leader, "leader unavailable after certificate rotation")
        (worker.directory / "media" / "fixture.txt").write_text("fixture")
        eventually(lambda: worker.request("GET", "/test-alias", auth=False) == (200, b"fixture"),
                   "alias did not reach worker")

        assert {"name": "/fixture.txt", "size_bytes": 7}.items() <= leader_node.call(
            "GET", "/node/4/fs/disk?glob=fixture.txt")[0].items()
        inventory = leader_node.call("GET", "/node/4/files")
        assert inventory["last_update"] > 0 and inventory["files"]["disk"] == ["/fixture.txt"]
        leader_node.call("GET", "/node/999/files", expected=404)
        other = cohort[next(voter for voter in (1, 2, 3) if voter != leader_node.id)]
        (other.directory / "media" / "fixture-secondary.txt").write_text("2")
        listing = leader_node.call("GET", "/fs/disk?glob=fixture*.txt&sort=size&order=asc")
        assert [(item["name"], item["size_bytes"]) for item in listing] == [
            ("/fixture-secondary.txt", 1), ("/fixture.txt", 7),
        ]
        assert leader_node.call("GET", "/fs/unknown") == []
        assert leader_node.call("HEAD", "/node/4/fs/disk/fixture.txt") == b""
        assert leader_node.call("GET", "/node/4/fs/disk/fixture.txt") == b"fixture"
        assert leader_node.call("PUT", "/node/4/fs/disk/remote.json", {"value": 42}, expected=201) == b""
        assert leader_node.call("GET", "/node/4/fs/disk/remote.json") == {"value": 42}
        leader_node.call("DELETE", "/node/4/fs/disk/remote.json")

        operation = {"operation": "copy", "source": "disk:/fixture.txt", "target": "mem:/copied.txt"}
        assert leader_node.request("PUT", "/api/v3/cluster/node/4/fs", operation, auth=False)[0] in (401, 403)
        leader_node.call("PUT", "/node/999/fs", operation, expected=404)
        leader_node.call("PUT", "/node/4/fs", {**operation, "operation": "append"}, expected=400)
        leader_node.call("PUT", "/node/4/fs", {**operation, "target": "mem:/../invalid"}, expected=400)
        leader_node.call("PUT", "/node/4/fs", {**operation, "operation": "move", "target": "missing:/copy"}, expected=404)
        leader_node.call("PUT", "/node/4/fs", {**operation, "target": "mem:/" + "x" * 16384}, expected=413)
        # Exercise response-body cleanup across repeated remote operations.
        for _ in range(12):
            assert leader_node.call("PUT", "/node/4/fs", operation) is None
        assert leader_node.call("GET", "/node/4/fs/mem/copied.txt") == b"fixture"
        assert leader_node.call("GET", "/node/4/fs/disk/fixture.txt") == b"fixture"
        assert leader_node.call("PUT", "/node/4/fs", {
            "operation": "move", "source": "mem:/copied.txt", "target": "disk:/moved.txt",
        }) is None
        leader_node.call("GET", "/node/4/fs/mem/copied.txt", expected=404)
        assert leader_node.call("GET", "/node/4/fs/disk/moved.txt") == b"fixture"
        assert not (leader_node.directory / "media" / "moved.txt").exists()
        leader_node.call("PUT", "/node/4/fs", {**operation, "source": "disk:/missing.txt"}, expected=404)
        assert worker.call("PUT", "/node/4/fs", operation, expected=503)["code"] == 503
        large = bytes(2 * 1024 * 1024)
        (worker.directory / "media" / "large.bin").write_bytes(large)
        assert leader_node.call("PUT", "/node/4/fs", {
            "operation": "copy", "source": "disk:/large.bin", "target": "disk:/large-copy.bin",
        }) is None
        assert (worker.directory / "media" / "large-copy.bin").read_bytes() == large
        status, problem = leader_node.request("PUT", "/api/v3/cluster/node/4/fs", {
            "operation": "move", "source": "disk:/large.bin", "target": "disk:/timed-out.bin",
            "bandwidth_limit_kbit": 8,
        }, timeout=15)
        assert status == 408 and problem["code"] == 408
        assert (worker.directory / "media" / "large.bin").read_bytes() == large
        assert not (worker.directory / "media" / "timed-out.bin").exists()

        video_config = {
            "id": "video", "autostart": True, "placement": {"preferred": 4},
            "input": [{"id": "input", "address": "testsrc2=size=64x64:rate=10", "options": ["-re", "-f", "lavfi"]}],
            "output": [{"id": "output", "address": "-", "options": ["-threads", "1", "-f", "null"]}],
        }
        verify_placement_groups(leader_node, video_config, links[leader_node.id, 4])
        verify_gpu_reservations(leader_node)
        ingress = cohort[1 if leader_node.id != 1 else 2]
        verify_process_references(leader_node, cohort[2], ingress, worker.directory.parent, origins, certificate)
        verify_zone_routing(leader_node, video_config)
        if transports:
            verify_transport_readers(leader_node, cohort[2])
        started = time.monotonic()
        leader_node.call("POST", "/process", video_config)
        original = eventually(lambda: media_running(leader_node, 4), "learner never ran FFmpeg")
        jobs = leader_node.call("GET", "/node/4/process?id=video&filter=state")
        assert len(jobs) == 1 and jobs[0]["id"] == "video"
        assert jobs[0]["state"]["exec"] == "running" and "config" not in jobs[0]
        stored = leader_node.call("GET", "/db/process/video")
        assert stored["id"] == "video" and stored["state"]["order"] == "start" and stored["created_at"] > 0
        assert leader_node.call("GET", "/db/map/process") == {"video@": "4"}
        playout = "/process/video/playout/input"
        assert leader_node.request("GET", f"/api/v3/cluster{playout}/status", auth=False)[0] in (401, 403)
        worker_has_playout = worker.request("GET", "/api")[1]["capabilities"]["playout"]
        # An enabled worker with stock FFmpeg returns 501. A patched worker
        # reaches input lookup and returns 404 for this non-playout fixture.
        status = 404 if worker_has_playout else 501
        leader_node.call("GET", f"{playout}/status", expected=status)
        leader_node.call("GET", f"{playout}/status?domain=unrelated", expected=404)
        leader_node.call("POST", "/iam/user", {
            "name": "playout-reader", "auth": {"api": {"userpass": PASSWORD}},
            "policies": [{"domain": "", "types": ["process"], "resource": "video", "actions": ["read"]}],
        })
        login_status, tokens = leader_node.request("POST", "/api/login",
            {"username": "playout-reader", "password": PASSWORD}, auth=False)
        assert login_status == 200
        administrator = leader_node.token
        try:
            leader_node.token = tokens["access_token"]
            leader_node.call("GET", f"{playout}/status", expected=status)
            leader_node.call("GET", f"{playout}/reopen", expected=403)
        finally:
            leader_node.token = administrator
        verify_worker_playout(leader_node, worker)
        assert leader_node.request("POST", "/api/v3/cluster/events/process", auth=False)[0] in (401, 403)
        assert worker.request("POST", "/api/v3/cluster/events/process")[0] == 503
        def reopen_event_stream():
            conn = HTTPConnection("127.0.0.1", leader_node.api, timeout=9)
            try:
                conn.request("POST", "/api/v3/cluster/events/process",
                             headers={"Authorization": f"Bearer {leader_node.token}"})
                with conn.getresponse() as response:
                    return response.status == 200 and json.loads(response.readline()) == {"type": "keepalive"}
            finally:
                conn.close()
        for _ in range(6):
            eventually(reopen_event_stream, "disconnected event client retained its stream slot", seconds=5)
        def filtered_event_stream():
            events = HTTPConnection("127.0.0.1", leader_node.api, timeout=9)
            events.request("POST", "/api/v3/cluster/events/process",
                           body=json.dumps({"filters": [{"pid": "^video$", "type": "^progress$"}]}),
                           headers={"Authorization": f"Bearer {leader_node.token}",
                                    "Content-Type": "application/json"})
            response = events.getresponse()
            if response.status != 200:
                status, error = response.status, response.read(2048)
                events.close()
                if status == 503 and b"event stream capacity reached" in error:
                    return None
                raise AssertionError(f"filtered event stream returned {status}: {error}")
            return events, response
        events, response = eventually(filtered_event_stream, "filtered event stream did not get a slot", seconds=5)
        try:
            assert response.headers.get_content_type() == "application/x-json-stream"
            assert json.loads(response.readline()) == {"type": "keepalive"}
            for _ in range(6):
                event = json.loads(response.readline(16384))
                if event.get("node_id") == "4":
                    assert event["pid"] == "video" and event["type"] == "progress" and event["core_id"]
                    assert event["progress"]["input"][0]["id"] == "input"
                    assert event["progress"]["output"][0]["id"] == "output"
                    break
            else:
                raise AssertionError("leader did not forward learner process progress")
        finally:
            events.close()

        assert leader_node.call("GET", "/node/4/process?reference=unmatched") == []
        assert leader_node.call("GET", "/process/video/playback")["http_origin"] == origins[4]
        report = leader_node.call("GET", "/process/video/report")
        assert isinstance(report["history"], list)
        probe = leader_node.call("GET", "/process/video/probe")
        assert probe["streams"][0]["type"] == "video"
        print(f"remote deployment {time.monotonic() - started:.3f}s", flush=True)
        verify_relocation_cancellation(leader_node, worker)
        started = time.monotonic()
        preview = leader_node.call("PUT", "/reallocation", {"id": "video", "node": 2, "dry_run": True})
        assert preview["id"] == "video" and preview["desired"] is True
        assert preview["current_node"] == 4 and preview["requested_node"] == 2 and preview["eligible_nodes"] == [2]
        assert leader_node.call("GET", "/process/video")["assignment"]["epoch"] == original["assignment"]["epoch"]
        automatically = leader_node.call("PUT", "/reallocation", {"id": "video", "node": None, "dry_run": True})
        assert automatically["revision"] == preview["revision"] and automatically["requested_node"] is None
        assert 4 in automatically["eligible_nodes"] and 2 in automatically["eligible_nodes"]
        assert 1 not in automatically["eligible_nodes"]
        assert leader_node.call("PUT", "/reallocation", {
            "id": "video", "node": 1, "dry_run": True,
        })["eligible_nodes"] == []
        leader_node.call("PUT", "/reallocation", {"id": "video", "node": 9999, "dry_run": True}, expected=400)
        leader_node.call("PUT", "/reallocation", {"id": "absent", "node": 2, "dry_run": True}, expected=404)
        leader_node.call("POST", "/process", {**video_config, "id": "standby", "autostart": False})
        legacy_request = [{"target_node_id": "2", "process_ids": [{"id": "video"}, {"id": "standby"}]}]
        assert leader_node.request("PUT", "/api/v3/cluster/reallocation", legacy_request, auth=False)[0] in (401, 403)
        invalid = [{"target_node_id": "2", "process_ids": [{"id": "video"}, {"id": "zz-missing"}]}]
        assert leader_node.call("PUT", "/reallocation", invalid, expected=404)["code"] == 404
        assert leader_node.call("PUT", "/reallocation", {
            "id": "video", "node": 2, "dry_run": True,
        })["revision"] == preview["revision"]
        wrong_domain = [{"target_node_id": "2", "process_ids": [{"id": "video", "domain": "other"}]}]
        leader_node.call("PUT", "/reallocation", wrong_domain, expected=404)
        oversized = [{"target_node_id": "2", "process_ids": [{"id": "video"}] * 33}]
        assert leader_node.call("PUT", "/reallocation", oversized, expected=400)["code"] == 400
        assert leader_node.call("PUT", "/reallocation", legacy_request) == "OK"
        relocated = leader_node.call("PUT", "/reallocation", {"id": "video", "dry_run": True})
        assert relocated["revision"] > preview["revision"] and relocated["configured_node"] == 2
        assert leader_node.call("PUT", "/reallocation", {
            "id": "standby", "dry_run": True,
        })["configured_node"] == 2
        assert leader_node.call("PUT", "/reallocation", legacy_request) == "OK"
        assert leader_node.call("PUT", "/reallocation", {
            "id": "video", "dry_run": True,
        })["revision"] == relocated["revision"]
        leader_node.call("DELETE", "/process/standby")
        moved = eventually(lambda: media_running(leader_node, 2), "explicit relocation did not converge")
        assert moved["assignment"]["epoch"] > original["assignment"]["epoch"]
        print(f"relocation {time.monotonic() - started:.3f}s", flush=True)
        isolated = leader_node
        partition = [link for (source, destination), link in links.items()
                     if isolated.id in (source, destination) and source != destination]
        start_partition = time.monotonic()
        for link in partition:
            link.up.clear()
        leader_node = eventually(lambda: next((peer for peer in cohort.values()
                                               if peer.id != isolated.id and peer.leader()), None),
                                 "majority did not elect a successor during network partition")
        leader_node.call("PUT", "/db/kv/majority", {"value": "still authoritative"})
        # Submit after the successor commits. A 503 just as the links are cut
        # is ambiguous: an in-flight append may already have reached a voter.
        isolated.call("PUT", "/db/kv/isolated", {"value": True}, expected=503)
        leader_node.call("GET", "/db/kv/isolated", expected=404)
        for link in partition:
            link.up.set()
        print(f"partition and majority write {time.monotonic() - start_partition:.3f}s", flush=True)
        leader_node.call("PUT", "/reallocation", {"id": "video", "node": None})

        started = time.monotonic()
        cohort[2].stop(crash=True)
        replacement_leader = eventually(leader, "quorum did not survive voter termination")
        moved = eventually(lambda: media_running(replacement_leader, 4), "worker failover did not converge")
        print(f"worker failover {time.monotonic() - started:.3f}s", flush=True)

        remaining_voter = next(node for node in (1, 3) if node != replacement_leader.id)
        cohort[remaining_voter].stop(crash=True)
        replacement_leader.call("PUT", "/db/kv/blocked", {"value": True, "expected": 0}, expected=503)
        assert replacement_leader.call("PUT", "/tls/reload") == "OK"
        replay = cohort[remaining_voter]
        archive = restore_stopped_member(binary, replay)
        verify_wrong_member_restore(binary, archive, cohort[2])
        restore_stopped_member(binary, cohort[2])
        replay.start()
        recovered = eventually(leader, "restarted voter did not restore quorum")
        assert recovered.call("GET", "/db/kv/checkpoint-71")["value"] == 71
        assert recovered.call("GET", "/db/kv/majority")["value"] == "still authoritative"
        retry_status, _ = recovered.request("PUT", "/api/v3/cluster/db/kv/blocked",
                                            {"value": True, "expected": 0})
        assert retry_status in (200, 409)
        assert recovered.call("GET", "/db/kv/blocked")["value"] is True
        cohort[2].start()
        recovered.call("PUT", "/transfer/2")
        restored_leader = eventually(lambda: cohort[2] if cohort[2].leader() else None,
                                     "second restored voter could not become leader")
        assert restored_leader.call("GET", "/db/kv/interrupted-write")["value"] == "committed"
        restored_leader.call("GET", "/db/kv/isolated", expected=404)
        restored_leader.call("PUT", f"/transfer/{recovered.id}")
        eventually(recovered.leader, "could not return leadership after validating the second restored voter")
        eventually(lambda: media_running(recovered, 4), "worker did not resume after quorum recovery")
        recovered.call("PUT", "/leave", {"id": "4"}, expected=409)
        recovered.call("PUT", "/node/4/state", {"state": "maintenance"})
        assert recovered.call("GET", "/node/4/state")["state"] == "maintenance"
        recovered.call("PUT", "/leave", {"id": "4"}, expected=409)
        recovered.call("PUT", "/process/video/command", {"command": "stop"})
        eventually(lambda: recovered.call("GET", "/process/video/state")["assignment"] is None,
                   "process assignment was not released")
        recovered.call("DELETE", "/process/video")
        print("Quorum loss, restoration of two voter databases, and lease cleanup passed.", flush=True)

        recovered.call("PUT", "/leave", {"id": "999"}, expected=404)
        recovered.call("PUT", "/leave", {"id": "1" * 1024}, expected=413)
        recovered.call("PUT", "/leave", expected=409)
        assert recovered.call("PUT", "/leave", {"id": "4"}) == "OK"
        recovered.call("GET", "/node/4/state", expected=404)
        recovered.call("PUT", "/node/4/state", {"draining": False, "disabled": False}, expected=404)
        recovered.call("POST", "/node/4")
        assert recovered.call("GET", "/node/4/state")["draining"] is True
        recovered.call("PUT", "/node/2/state", {"draining": True, "disabled": False})
        assert recovered.call("PUT", "/leave", {"id": "2"}) == "OK"
        assert all(node["id"] != "2" for node in recovered.call("GET", "/node"))
        assert recovered.call("GET", "/db/kv/checkpoint-71")["value"] == 71
        print("Drained learner and voter removal passed with quorum and no new assignments.", flush=True)

        successor = cohort[remaining_voter] if recovered.id != remaining_voter else replacement_leader
        recovered.call("PUT", "/membership", [successor.id], expected=409)
        recovered.call("PUT", f"/node/{recovered.id}/state", {"state": "maintenance"})
        status, _ = recovered.request("PUT", "/api/v3/cluster/leave", auth=False)
        assert status in (401, 403)
        assert recovered.call("PUT", "/leave") == "OK"
        eventually(successor.leader, "drained leader removal did not transfer leadership")
        assert recovered.request("GET", "/readyz", auth=False)[0] == 503
        assert all(node["id"] != str(recovered.id) for node in successor.call("GET", "/node"))
        assert successor.call("GET", "/db/kv/checkpoint-71")["value"] == 71
        successor.call("PUT", "/db/kv/after-leader-leave", {"value": True})
        successor.call("PUT", f"/node/{successor.id}/state", {"state": "maintenance"})
        successor.call("PUT", "/leave", expected=409)
        print("Leader self-removal transferred leadership and preserved the final voter.", flush=True)
    except BaseException:
        for node in cohort.values():
            log = node.directory / "output.log"
            if log.is_file():
                print(f"Node {node.id} log tail:\n{log.read_text(errors='replace')[-4000:]}")
        raise
    finally:
        for node in cohort.values():
            node.stop()
        for link in links.values():
            link.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--upgrade-from", type=Path, help="start from the given prior version and upgrade voters sequentially")
    modes.add_argument("--go-reference", type=Path, help="compare selected v3 contracts with a disposable pinned Go cluster")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="castvane-cluster-") as work:
        with fixture_playback(Path(work)) as (origins, certificate):
            exercise(args.binary.resolve(strict=True), Path(work), origins, certificate,
                     args.upgrade_from.resolve(strict=True) if args.upgrade_from else None,
                     args.go_reference.resolve(strict=True) if args.go_reference else None)
