"""Loopback WSS through the same billing dispatcher used by HTTP/2."""
import json
from pathlib import Path
import re
import ssl
import subprocess
import tempfile
from websockets.sync.client import connect
from websockets.exceptions import InvalidStatus
from billing import database, service

with tempfile.TemporaryDirectory() as tmp, database() as (_, dsn):
    directory=Path(tmp)
    cert=directory/"cert.pem"
    key=directory/"key.pem"
    subprocess.run(["openssl","req","-x509","-newkey","ec","-pkeyopt",
        "ec_paramgen_curve:prime256v1","-nodes","-days","1","-subj","/CN=localhost",
        "-addext","subjectAltName=IP:127.0.0.1","-keyout",str(key),"-out",str(cert)],
        check=True,stderr=subprocess.PIPE)
    tls=f"tls:\n  listen: 127.0.0.1:0\n  certificate_file: {cert}\n  private_key_file: {key}\n"
    with service(directory,dsn,tls=tls) as c:
        port=re.search(r"tls_address=127\.0\.0\.1:(\d+)",(directory/"server.log").read_text())[1]
        url=f"wss://127.0.0.1:{port}/v1/billing/ws"
        opts=dict(ssl=ssl.create_default_context(cafile=str(cert)),proxy=None,open_timeout=6)
        try:
            with connect(url,**opts):
                raise AssertionError("WSS requires operator credentials")
        except InvalidStatus as e:
            assert e.response.status_code==401
        headers={"Authorization":"Bearer "+c.token}
        with connect(url,additional_headers=headers,**opts) as socket:
            socket.send(json.dumps(dict(id="test",method="configure",params=c.intent(
                dict(enabled=True,providers=[],grace_days=2,invoice_terms_days=7)))))
            assert json.loads(socket.recv(timeout=5))["result"]["revision"]==1
            c.revision=1
            assert c.read("snapshot")["settings"]["grace_days"]==2
print("WSS write and REST read passed.")
