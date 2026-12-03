#!/usr/bin/env python3
"""Compare the shared v3 operations contract on disposable local cores."""

import argparse
import json
import os
import urllib.error
import urllib.parse
import urllib.request
import uuid


def compare_shape(base, fixture, username, password):
    token = None

    def call(method, path, expected=200, payload=None):
        headers = {}
        if token:
            headers["Authorization"] = f"Bearer {token}"
        if payload is not None:
            data = json.dumps(payload).encode()
            headers["Content-Type"] = "application/json"
        else:
            data = None
        req = urllib.request.Request(base + path, headers=headers, method=method, data=data)
        try:
            result = urllib.request.urlopen(req, timeout=10)
        except urllib.error.HTTPError as error:
            result = error
        with result:
            if result.status != expected:
                raise RuntimeError(f"{method} {path} returned {result.status}, expected {expected}")
            return json.load(result)

    token = call("POST", "/api/login", payload={"username": username, "password": password})["access_token"]
    results = {}
    iam = "/api/v3/iam/user"
    identity = {"name": fixture, "alias": "Contract identity", "auth": {"api": {"userpass": uuid.uuid4().hex}}}
    call("POST", iam, payload=identity)
    try:
        result = call("GET", f"{iam}/{fixture}")
        results["identity"] = {key: result[key] for key in ("name", "alias", "superuser")}
        results["identity listed"] = fixture in [account["name"] for account in call("GET", iam)]
        policies = [{"domain": "$none", "resource": fixture, "types": ["process"], "actions": ["read"]}]
        rules = call("PUT", f"{iam}/{fixture}/policy", payload=policies)
        results["policies"] = [{key: rule[key] for key in policies[0]} for rule in rules]
    finally:
        results["identity deleted"] = call("DELETE", f"{iam}/{fixture}") == "OK"

    administrator = token
    delegate, child = fixture + "-delegate", fixture + "-child"
    delegated_password = uuid.uuid4().hex
    domain = "fixture-domain"
    scoped_iam = f"{iam}?domain={domain}"
    scoped_child = f"{iam}/{child}?domain={domain}"
    child_created = False
    call("POST", iam, payload={
        "name": delegate, "auth": {"api": {"userpass": delegated_password}},
        "policies": [
            {"domain": "$none", "types": ["api"], "resource": "/api/**", "actions": ["any"]},
            {"domain": domain, "types": ["iam"], "resource": child, "actions": ["read", "write"]},
            {"domain": domain, "types": ["process"], "resource": "visible", "actions": ["read"]},
        ],
    })
    try:
        token = call("POST", "/api/login", payload={
            "username": delegate, "password": delegated_password,
        })["access_token"]
        child_rules = [{"domain": domain, "types": ["process"], "resource": "visible", "actions": ["read"]}]
        created = call("POST", scoped_iam, payload={
            "name": child, "alias": "Delegated child", "auth": {"api": {"userpass": uuid.uuid4().hex}},
            "policies": child_rules,
        })
        child_created = True
        results["delegated creation"] = (created["name"], created["alias"], created["superuser"])
        results["delegated domain denied"] = call("GET", f"{iam}/{child}", 403)["code"]
        listed = call("GET", scoped_iam)
        results["delegated scoped listing"] = child in [row["name"] for row in listed]
        updated = call("PUT", scoped_child, payload={"alias": "Updated by delegate"})
        results["delegated update"] = (updated["name"], updated["alias"])
        cleared = call("PUT", f"{iam}/{child}/policy?domain={domain}", payload=[])
        results["delegated policy replacement"] = cleared == []
        results["delegated removal"] = call("DELETE", scoped_child) == "OK"
        child_created = False
    finally:
        token = administrator
        if child_created:
            call("DELETE", f"{iam}/{child}")
        call("DELETE", f"{iam}/{delegate}")

    zone = "/api/v3/zone"
    limits = {"cpu_usage": 25, "memory_mbytes": 32}
    result = call("POST", zone, payload={"id": fixture, "limits": limits})
    results["zone created"] = {key: result["limits"][key] for key in limits}
    try:
        current = call("GET", f"{zone}/{fixture}")
        results["zone state"] = (current["id"], current["processes"], sorted(current["usage"].keys()))
        call("PUT", f"{zone}/{fixture}", payload={"limits": {"memory_mbytes": 48}})
        results["zone updated"] = call("GET", f"{zone}/{fixture}")["limits"]["memory_mbytes"]
        results["zone conflict"] = call("POST", zone, expected=409, payload={"id": fixture})["code"]
    finally:
        results["zone deleted"] = call("DELETE", f"{zone}/{fixture}") == "OK"
    results["unknown zone error"] = sorted(call("GET", f"{zone}/{fixture}", expected=404))
    results["log raw array"] = isinstance(call("GET", "/api/v3/log?format=raw"), list)
    for path, pattern in (
        ("log", {"event": "core", "message": "["}),
        ("process", {"type": "["}),
    ):
        route = f"/api/v3/events/{path}"
        results[f"invalid {path} regex"] = sorted(
            call("POST", route, 400, {"filters": [pattern]})
        )

    def heartbeat(path, accept):
        req = urllib.request.Request(
            base + path, method="POST", data=b"{}",
            headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json",
                     "Accept": accept},
        )
        with urllib.request.urlopen(req, timeout=8) as response:
            first = response.readline(4096).decode().strip()
            return response.headers.get_content_type(), json.loads(first) if first.startswith("{") else first

    results["log SSE heartbeat"] = heartbeat("/api/v3/events/log", "text/event-stream")
    results["log JSON heartbeat"] = heartbeat("/api/v3/events/log", "application/x-json-stream")
    results["process JSON heartbeat"] = heartbeat("/api/v3/events/process", "application/x-json-stream")
    catalog = {row["name"]: row for row in call("GET", "/api/v3/metrics")}
    results["process state metric descriptor"] = catalog["restream_state"]["labels"]
    results["GPU metric descriptors"] = {name: catalog[name]["labels"] for name in (
        "gpu_usage", "gpu_encoder", "gpu_decoder", "gpu_mem_total", "gpu_mem_free",
    )}
    current = call("POST", "/api/v3/metrics", payload={
        "timerange_sec": 0, "metrics": [{"name": "uptime_uptime"}],
    })
    points = current["metrics"][0]["values"]
    results["current metric tuple"] = (
        len(points), len(points[0]), isinstance(points[0][0], int),
        isinstance(points[0][1], (int, float)),
    )
    results["configured metric resolution"] = (current["timerange_sec"], current["interval_sec"])
    results["null metrics array"] = call("POST", "/api/v3/metrics", payload={
        "timerange_sec": None, "interval_sec": None, "metrics": None,
    })["metrics"]
    results["null metric labels"] = call("POST", "/api/v3/metrics", payload={
        "metrics": [{"name": "uptime_uptime", "labels": None}],
    })["metrics"][0]["labels"]
    results["metric label regular expression"] = sorted(row["labels"]["state"] for row in
        call("POST", "/api/v3/metrics", payload={
            "metrics": [{"name": "restream_state", "labels": {"state": "^(running|failed)$"}}],
        })["metrics"])
    results["missing metric label"] = call("POST", "/api/v3/metrics", payload={
        "metrics": [{"name": "restream_state", "labels": {"index": ".*"}}],
    })["metrics"]
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference")
    parser.add_argument("implementation")
    args = parser.parse_args()
    urls = [value.rstrip("/") for value in (args.reference, args.implementation)]
    for value in urls:
        url = urllib.parse.urlsplit(value)
        if url.scheme != "http" or url.hostname not in ("127.0.0.1", "::1") or url.path or url.username or url.query or url.fragment:
            parser.error("Use disposable loopback instances")
    fixture = "phase4-" + uuid.uuid4().hex
    results = [compare_shape(url, fixture, os.environ["PHASE1_TEST_USERNAME"], os.environ["PHASE1_TEST_PASSWORD"]) for url in urls]
    differences = [name for name, value in results[0].items() if results[1].get(name) != value]
    for name in differences:
        print(f"{name}: Go={results[0][name]!r}, Castvane={results[1][name]!r}")
    if differences:
        raise SystemExit(1)
    print(f"{len(results[0])} operations contract comparisons passed")


if __name__ == "__main__":
    main()
