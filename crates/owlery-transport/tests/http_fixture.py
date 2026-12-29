#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run HTTP transport tests using temporary local moto + WsgiDAV servers.
Install moto[server], wsgidav and cheroot in a disposable venv, then run this.
Everything binds loopback ephemeral ports and writes only a temporary directory.

Set OWLERY_TEST_HTTPD to an Apache httpd binary (with mod_dav and mod_dav_fs
in its ServerRoot's modules/) to also run the ranged-upload WebDAV tests,
which WsgiDAV cannot: it refuses partial PUTs. OWLERY_TEST_HTTPD_ROOT
overrides the ServerRoot (default: <httpd>/../../lib/httpd).
"""
import os
import socket
import subprocess
import sys
import tempfile
import threading
from moto.server import ThreadedMotoServer
from wsgidav.wsgidav_app import WsgiDAVApp
from cheroot.wsgi import Server
import boto3

with tempfile.TemporaryDirectory(prefix="owlery-http-") as root:
    s3 = ThreadedMotoServer(ip_address="127.0.0.1", port=0, verbose=False)
    s3.start()
    _, s3_port = s3.get_host_and_port()
    app = WsgiDAVApp({"provider_mapping": {"/dav": root}, "simple_dc": {"user_mapping": {"/dav": {"test": {"password": "secret"}}}}, "http_authenticator": {"accept_basic": True, "accept_digest": False, "default_to_digest": False}, "verbose": 0})
    dav = Server(("127.0.0.1", 0), app)
    dav.prepare()
    dav_port = dav.bind_addr[1]
    thread = threading.Thread(target=dav.serve, daemon=True)
    thread.start()
    httpd = None
    ranged = {}
    if os.environ.get("OWLERY_TEST_HTTPD"):
        binary = os.environ["OWLERY_TEST_HTTPD"]
        server_root = os.environ.get("OWLERY_TEST_HTTPD_ROOT") or os.path.join(os.path.dirname(binary), "..", "lib", "httpd")
        docs = os.path.join(root, "apache-dav")
        os.makedirs(docs)
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            httpd_port = s.getsockname()[1]
        conf = os.path.join(root, "httpd.conf")
        with open(conf, "w") as f:
            f.write(f"""ServerRoot "{server_root}"
ServerName 127.0.0.1
Listen 127.0.0.1:{httpd_port}
PidFile {root}/httpd.pid
ErrorLog {root}/httpd-error.log
LoadModule mpm_event_module modules/mod_mpm_event.so
LoadModule unixd_module modules/mod_unixd.so
LoadModule authz_core_module modules/mod_authz_core.so
LoadModule dav_module modules/mod_dav.so
LoadModule dav_fs_module modules/mod_dav_fs.so
DocumentRoot "{docs}"
DAVLockDB {root}/DAVLock
<Directory "{docs}">
  Dav On
  Require all granted
</Directory>
""")
        httpd = subprocess.Popen([binary, "-f", conf, "-DFOREGROUND"])
        for _ in range(50):
            try:
                socket.create_connection(("127.0.0.1", httpd_port), timeout=0.1).close()
                break
            except OSError:
                import time
                time.sleep(0.1)
        ranged = {"OWLERY_TEST_WEBDAV_RANGED": f"webdav://test@127.0.0.1:{httpd_port}/"}
    try:
        endpoint = f"http://127.0.0.1:{s3_port}"
        client = boto3.client("s3", endpoint_url=endpoint, aws_access_key_id="TEST", aws_secret_access_key="secret", region_name="us-east-1")
        client.create_bucket(Bucket="owlery-tests")
        env = dict(os.environ, OWLERY_TEST_S3=f"s3+http://TEST@127.0.0.1:{s3_port}/owlery-tests", OWLERY_TEST_WEBDAV=f"webdav://test@127.0.0.1:{dav_port}/dav/", **ranged)
        command = sys.argv[1:] or ["cargo", "test", "-p", "owlery-transport", "--test", "http_rig", "--", "--nocapture", "--test-threads=1"]
        result = subprocess.run(command, env=env)
    finally:
        if httpd is not None:
            httpd.terminate()
            httpd.wait()
        dav.stop()
        s3.stop()
    raise SystemExit(result.returncode)
