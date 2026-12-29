#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Drive real HTTP connection gates, credentials, panes and queued downloads.

Run with the fixture venv:
python crates/owlery-transport/tests/http_fixture.py python scripts/uitest/http_ui.py
Needs an idle Hyprland desktop and the normal session bus, like other UI tests.
"""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
from urllib.parse import urlsplit

import boto3
import requests

REPO = Path(__file__).resolve().parents[2]
WORK = Path(tempfile.mkdtemp(prefix="owlery-http-ui-"))
print(f"test workspace: {WORK}", flush=True)


def run(*args):
    return subprocess.check_output(args, text=True)


def await_condition(predicate, description, seconds=30):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(.1)
    raise AssertionError(description)


def title():
    return json.loads(run("hyprctl", "activewindow", "-j")).get("title", "")


def shot(name):
    c = json.loads(run("hyprctl", "activewindow", "-j"))
    geometry = "%d,%d %dx%d" % (*c["at"], *c["size"])
    run("grim", "-g", geometry, str(WORK / (name + ".png")))


for kind, variable in [("s3", "OWLERY_TEST_S3"), ("dav", "OWLERY_TEST_WEBDAV")]:
    address = os.environ[variable]
    parsed = urlsplit(address)
    endpoint = f"http://{parsed.hostname}:{parsed.port}"
    payload = (kind + " actual GUI download\n").encode()
    name = kind + "-proof.txt"
    # Keep a neighbour on either side of the type-ahead result. An empty
    # listing or a stray cursor move must never pass by copying the only row.
    files = [("aaa.txt", b"before"), (name, payload), ("zzz.txt", b"after")]
    if kind == "s3":
        client = boto3.client("s3", endpoint_url=endpoint, aws_access_key_id="TEST",
                              aws_secret_access_key="secret", region_name="us-east-1")
        for key, contents in files:
            client.put_object(Bucket="owlery-tests", Key=key, Body=contents)
    else:
        for key, contents in files:
            response = requests.put(endpoint + parsed.path + key, data=contents,
                                    auth=("test", "secret"), timeout=10)
            response.raise_for_status()
    root = WORK / kind
    local = root / "local"
    local.mkdir(parents=True)
    env = dict(os.environ, OWLERY_UITEST="1", HOME=str(local), XDG_CONFIG_HOME=str(root / "config"),
               XDG_STATE_HOME=str(root / "state"), RUST_LOG="owlery=info")
    children = []
    try:
        with (root / "daemon.log").open("w") as log:
            children.append(subprocess.Popen([REPO / "target/debug/owlery-daemon"], env=env, stdout=log, stderr=log))
        await_condition(lambda: "listening on" in (root / "daemon.log").read_text(), "daemon start")
        with (root / "app.log").open("w") as log:
            children.append(subprocess.Popen([REPO / "target/debug/owlery", address], env=env, stdout=log, stderr=log))
        await_condition(lambda: "protocol connection gate shown" in (root / "app.log").read_text(), "HTTP gate")
        time.sleep(.8)
        shot(kind + "-gate")
        # Cancel is the default: deliberately traverse backwards to Proceed.
        # ISO_Left_Tab, not Shift+Tab: wtype's keymap does not translate the
        # pair, and GTK then moves focus forward (automation.sh, 2026-12-08).
        run("wtype", "-M", "shift", "-k", "ISO_Left_Tab", "-m", "shift", "-k", "space")
        await_condition(lambda: title() == "Credential needed", "credential dialog")
        time.sleep(.3)
        run("wtype", "secret", "-k", "Return")
        await_condition(lambda: "connected" in (root / "app.log").read_text(), "HTTP browser connection")
        time.sleep(.8)
        shot(kind + "-browser")
        run("wtype", name)
        time.sleep(.3)
        run("wtype", "-k", "F5")
        await_condition(lambda: (local / name).exists() and (local / name).read_bytes() == payload,
                        "queued GUI download must contain exact server bytes")
        if any((local / key).exists() for key, _ in files if key != name):
            raise AssertionError("downloaded an unselected neighbour")
        shot(kind + "-download")
        print(f"PASS {kind}: gate, credential, listing and daemon-owned exact-byte download", flush=True)
    finally:
        for child in reversed(children):
            child.terminate()
            child.wait(timeout=10)
