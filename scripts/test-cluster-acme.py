#!/usr/bin/env python3
"""Verify three-node public ACME behind a proxy using a disposable Pebble issuer."""

import json
import runpy
import secrets
import socket
import sqlite3
import ssl
import sys
import threading
from http.client import HTTPResponse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

fixture = runpy.run_path(str(Path(__file__).with_name("test-cluster.py")))
Node = fixture["Node"]
certificates = fixture["certificates"]
eventually = fixture["eventually"]
ports = fixture["ports"]
HOST = "cluster-acme.castvane.test"


def public_certificate(port, trust):
    with socket.create_connection(("127.0.0.1", port), timeout=1) as tcp:
        with trust.wrap_socket(tcp, server_hostname=HOST) as tls:
            certificate = tls.getpeercert(binary_form=True)
            tls.sendall(f"GET /ping HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n".encode())
            reply = HTTPResponse(tls)
            reply.begin()
            assert reply.status == 200 and reply.read(16) == b"pong"
            return certificate


def committed_certificate(node):
    database = (node.directory / "core.sqlite").as_uri()
    with sqlite3.connect(database + "?mode=ro", uri=True) as db:
        data, = db.execute("SELECT data FROM cluster_raft_state WHERE key='machine'").fetchone()
    assert b"BEGIN PRIVATE KEY" not in data and b"BEGIN CERTIFICATE" not in data
    return json.loads(data)["data"]["public_tls"]


def exercise(binary, temp, proxy_port, directory_port):
    root = temp / "acme-cluster"
    root.mkdir()
    ids = (1, 2, 3)
    certificates(root, ids)
    key = root / "public-tls.key"
    key.touch(mode=0o600)
    key.write_text(secrets.token_hex(32) + "\n")
    allocated = ports(9)
    api_ports, raft_ports, tls_ports = allocated[:3], allocated[3:6], allocated[6:]
    peers = {str(node): {
        "address": f"https://127.0.0.1:{port}",
        "certificate": str(root / f"{node}.pem"),
        "node": {"role": "control"},
    } for node, port in zip(ids, raft_ports)}
    nodes = {
        node: Node(binary, root, node, api, {
            "cluster": "public-tls-fixture", "id": node, "bind": f"127.0.0.1:{raft}",
            "peers": peers, "bootstrap": list(ids) if node == 1 else [],
            "certificate": str(root / f"{node}.pem"), "private_key": str(root / f"{node}.key"),
            "ca": str(root / "ca.pem"), "public_tls_key": str(key),
        }, {}, {
            "CORE_HOST_NAME": HOST,
            "CORE_TLS_ENABLE": "true", "CORE_TLS_AUTO": "true", "CORE_TLS_ACME_AGREE": "true",
            "CORE_TLS_EMAIL": "admin@castvane.test", "CORE_TLS_ADDRESS": f"127.0.0.1:{tls}",
            "CORE_TLS_ACME_DIRECTORY": f"https://127.0.0.1:{directory_port}/dir",
            "CORE_TLS_ACME_CA_FILE": str(temp / "ca.pem"), "CORE_TLS_ACME_RENEW_BEFORE_SECONDS": "300",
            "RUST_LOG": "info,openraft=error",
        })
        for node, api, raft, tls in zip(ids, api_ports, raft_ports, tls_ports)
    }
    trust = ssl.create_default_context(cafile=str(temp / "issuer.pem"))
    forwarded = []

    def online():
        return [node for node in nodes.values()
                if node.token and node.process is not None and node.process.poll() is None]

    def leader():
        return next((node for node in online() if node.leader()), None)

    class Proxy(BaseHTTPRequestHandler):
        def log_message(self, _format, *_args):
            pass

        def do_GET(self):
            if not self.path.startswith("/.well-known/acme-challenge/"):
                self.send_error(404)
                return
            owner = leader()
            follower = next((node for node in online() if node is not owner), None) if owner else None
            if follower is None:
                self.send_error(503)
                return
            status, body, headers = follower.request("GET", self.path, auth=False, include_headers=True)
            self.send_response(status)
            if headers.get("Cache-Control"):
                self.send_header("Cache-Control", headers["Cache-Control"])
            self.end_headers()
            if status == 200:
                forwarded.append((owner.id, follower.id, self.path, headers.get("Cache-Control")))
                self.wfile.write(body)

    with ThreadingHTTPServer(("127.0.0.1", proxy_port), Proxy) as proxy:
        thread = threading.Thread(target=proxy.serve_forever, daemon=True)
        thread.start()
        try:
            for node in nodes.values():
                node.start()
            original = eventually(leader, "ACME cluster did not elect a leader")

            def shared_certificate(members):
                chains = {public_certificate(tls_ports[node - 1], trust) for node in members}
                return next(iter(chains)) if len(chains) == 1 else None

            initial = eventually(lambda: shared_certificate(ids),
                                 "nodes did not install the same first certificate", seconds=90)
            assert forwarded and all(owner != reader and cache == "no-store"
                                     for owner, reader, _, cache in forwarded)
            _, follower_id, used_challenge, _ = forwarded[0]
            status, _, headers = nodes[follower_id].request(
                "GET", used_challenge, auth=False, include_headers=True)
            assert status == 404 and headers["Cache-Control"] == "no-store"
            initial_account = committed_certificate(original)["account"]
            successor = next(node for node in nodes.values() if node is not original)
            original.call("PUT", f"/transfer/{successor.id}")
            eventually(successor.leader, "ACME leadership did not transfer")
            original.stop(crash=True)

            def renewed_certificate():
                cert = shared_certificate([node for node in ids if node != original.id])
                return cert if cert and cert != initial else None

            renewed = eventually(renewed_certificate, "successor did not renew without the old leader",
                                 seconds=125)
            current_state = committed_certificate(successor)
            assert current_state["account"] == initial_account
            assert current_state["certificate"]["encrypted"]
            assert current_state["challenges"] == {} and current_state["lease"] is None
            assert any(owner == successor.id and reader != owner for owner, reader, _, _ in forwarded)
            original.start()
            eventually(lambda: shared_certificate(ids) == renewed,
                       "rejoining member did not load the renewed certificate")
            for node in nodes.values():
                if node is not original:
                    node.stop()
            original.stop()
            original.start()
            eventually(lambda: shared_certificate([original.id]) == renewed,
                       "member did not load the persisted certificate without quorum")
            print("Cluster ACME verified follower proxy routing, encrypted state, account reuse, "
                  "renewal after leadership loss, rejoin, and restart without quorum.", flush=True)
        except BaseException:
            for node in nodes.values():
                log = node.directory / "output.log"
                if log.is_file():
                    print(f"Node {node.id} log tail:\n{log.read_text(errors='replace')[-3500:]}", flush=True)
            raise
        finally:
            proxy.shutdown()
            thread.join(3)
            for node in nodes.values():
                node.stop()


if __name__ == "__main__":
    binary, temp, proxy_port, directory = sys.argv[1:]
    exercise(Path(binary).resolve(strict=True), Path(temp).resolve(), int(proxy_port), int(directory))
