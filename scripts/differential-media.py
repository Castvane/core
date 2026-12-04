#!/usr/bin/env python3
"""Compare storage and alias contracts on disposable, authenticated loopback cores."""

import argparse
from email.utils import parsedate_to_datetime
import json
import os
import urllib.error
import urllib.parse
import urllib.request
import uuid


def snapshot(origin, username, password, name, enabled_transports=False):
    token = None

    def call(method, path, expected=200, data=None, binary=False, extra=None):
        headers = dict(extra or {})
        if token:
            headers["Authorization"] = f"Bearer {token}"
        if data is not None:
            headers["Content-Type"] = "application/octet-stream" if binary else "application/json"
        if data is not None and not binary:
            data = json.dumps(data).encode()
        req = urllib.request.Request(origin + path, data=data, headers=headers, method=method)
        try:
            result = urllib.request.urlopen(req, timeout=10)
        except urllib.error.HTTPError as err:
            result = err
        with result:
            if result.status != expected:
                raise RuntimeError(f"{method} {path}: {result.status}, expected {expected}")
            return result.headers, result.read()

    def as_json(*args):
        return json.loads(call(*args)[1])

    token = as_json("POST", "/api/login", 200, {
        "username": username, "password": password
    })["access_token"]
    root = "/api/v3"
    target = f"/{name}.ts"
    fspath = f"{root}/fs/disk{target}"
    alias = f"/{name}-alias.ts"
    rule = {"pattern": f"^{alias}$", "target": target}
    lookup = f"{root}/alias/rule?" + urllib.parse.urlencode({"pattern": rule["pattern"]})
    summary = {}
    summary["default session summary"] = as_json("GET", f"{root}/session")
    summary["default active sessions"] = as_json("GET", f"{root}/session/active")
    collectors = urllib.parse.urlencode({"collectors": "unknown,, other,unknown"})
    summary["unknown collectors summary"] = as_json("GET", f"{root}/session?{collectors}")
    summary["unknown collectors active"] = as_json("GET", f"{root}/session/active?{collectors}")
    for service in ("rtmp", "srt"):
        for method, suffix in (("GET", ""), ("GET", "/channels"), ("PUT", "/disconnect")):
            path = f"{root}/{service}{suffix}"
            label = f"{method} {service}{suffix}"
            if enabled_transports:
                summary[f"idle {label}"] = as_json(method, path)
            else:
                summary[f"disabled {label}"] = sorted(as_json(method, path, 404))
        if enabled_transports and service == "rtmp":
            summary["idle RTMP named disconnect"] = as_json(
                "PUT", f"{root}/rtmp/disconnect?path=%2Flive%2Fmissing",
            )
    summary["unknown session identity"] = sorted(
        as_json("PUT", f"{root}/session/token/{name}", 404, [{"ttl_sec": 30}]),
    )
    identity = f"{root}/iam/user"
    as_json("POST", identity, 200, {
        "name": name, "auth": {"api": {"userpass": uuid.uuid4().hex},
                                "services": {"session": [uuid.uuid4().hex]}},
    })
    try:
        issued, = as_json("PUT", f"{root}/session/token/{name}", 200, [
            {"match": "/clip*", "remote": None, "ttl_sec": 120},
        ])
    finally:
        as_json("DELETE", f"{identity}/{name}")
    summary["session token response fields"] = (sorted(issued), bool(issued.get("token")))
    summary["session token nullable remote"] = issued["remote"]
    summary["filesystem keys"] = sorted({key for item in as_json("GET", f"{root}/fs")
                                            for key in item.keys()})
    upload, _ = call("PUT", fspath, 201, b"0123456789", True)
    summary["upload location"] = upload.get("Content-Location")
    try:
        listing = as_json("GET", f"{root}/fs/disk?glob={target}")
        summary["listing"] = [{k: v for k, v in item.items() if k != "last_modified"}
                              for item in listing]
        headers, _ = call("HEAD", fspath)
        summary["file length"] = headers.get("Content-Length")
        summary["accept ranges"] = headers.get("Accept-Ranges")
        ranged_head, body = call("HEAD", fspath, 206, extra={"Range": "bytes=2-5"})
        summary["ranged HEAD"] = (
            ranged_head.get("Content-Length"), ranged_head.get("Content-Range"), body,
        )
        modified = int(parsedate_to_datetime(headers["Last-Modified"]).timestamp())
        summary["same-second listing"] = [
            item["name"] for item in as_json(
                "GET", f"{root}/fs/disk?glob={target}&lastmod_start={modified}&lastmod_end={modified}",
            )
        ]
        summary["unbounded size maximum"] = [
            item["name"] for item in as_json("GET", f"{root}/fs/disk?glob={target}&size_max=0")
        ]
        summary["signed size filters"] = [
            item["name"] for item in as_json("GET", f"{root}/fs/disk?glob={target}&size_min=-1&size_max=-1")
        ]
        summary["signed timestamp cutoff"] = as_json(
            "GET", f"{root}/fs/disk?glob={target}&lastmod_end=-1",
        )
        summary["malformed size filter"] = sorted(as_json(
            "GET", f"{root}/fs/disk?glob={target}&size_max=bad", 400,
        ))
        download = urllib.parse.urlencode({"filename": "cut α.ts"})
        summary["download filename"] = call("GET", f"{fspath}?{download}")[0].get("Content-Disposition")
        headers, body = call("GET", fspath, 206, extra={"Range": "bytes=2-5"})
        summary["range"] = (body, headers.get("Content-Range"))
        replacement, _ = call("PUT", fspath, 204, b"replacement", True)
        summary["replacement location"] = replacement.get("Content-Location")
        summary["replacement"] = call("GET", fspath)[1]
        summary["alias create"] = as_json("POST", f"{root}/alias", 200, rule)
        try:
            summary["alias get"] = as_json("GET", lookup)
        finally:
            summary["alias remove"] = as_json("DELETE", lookup)
    finally:
        summary["remove"] = call("DELETE", fspath)[1]
    summary["missing error"] = sorted(as_json("GET", fspath, 404).keys())
    directory = f"/{name}/"
    fixed = directory + "one.ts"
    nested = directory + "nested/two.ts"
    for path, data in ((fixed, b"fixture"), (nested, b"larger fixture")):
        call("PUT", f"{root}/fs/disk{path}", 201, data, True)
    storage = f"{root}/fs/disk"
    all_files = urllib.parse.urlencode({"glob": directory + "**"})
    summary["newest-first selection"] = [row["name"] for row in as_json(
        "GET", f"{storage}?{all_files}&order=desc",
    )]
    summary["largest-first selection"] = [row["name"] for row in as_json(
        "GET", f"{storage}?{all_files}&sort=size&order=desc",
    )]
    glob = urllib.parse.urlencode({"glob": directory + "*.ts"})
    summary["single-directory glob"] = [row["name"] for row in as_json("GET", f"{storage}?{glob}")]
    summary["single-directory bulk deletion"] = as_json("DELETE", f"{storage}?{glob}&size_max=0")
    recursive = urllib.parse.urlencode({"glob": directory + "**/*.ts", "sort": "name"})
    summary["recursive glob"] = [row["name"] for row in as_json("GET", f"{storage}?{recursive}")]
    summary["recursive bulk deletion"] = as_json("DELETE", f"{storage}?{recursive}")
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("go_url")
    parser.add_argument("rust_url")
    parser.add_argument("--enabled-transports", action="store_true",
                        help="compare two fixtures with RTMP and SRT enabled and no publishers")
    args = parser.parse_args()
    origins = [value.rstrip("/") for value in (args.go_url, args.rust_url)]
    for origin in origins:
        url = urllib.parse.urlsplit(origin)
        if (url.scheme != "http" or url.hostname not in ("127.0.0.1", "::1")
                or url.path or url.username or url.query or url.fragment):
            parser.error("Use disposable loopback instances")
    username = os.environ["PHASE1_TEST_USERNAME"]
    password = os.environ["PHASE1_TEST_PASSWORD"]
    name = "phase3-" + uuid.uuid4().hex
    go, rust = (snapshot(origin, username, password, name, args.enabled_transports)
                for origin in origins)
    differences = [check for check in go if go[check] != rust[check]]
    for check in differences:
        print(f"{check}: Go={go[check]!r}, Rust={rust[check]!r}")
    if differences:
        raise SystemExit(1)
    print(f"{len(go)} media contract comparisons passed")


if __name__ == "__main__":
    main()
