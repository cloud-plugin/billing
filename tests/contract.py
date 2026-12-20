"""Compare the standalone release against the private Cloud contract sources."""
import os
from pathlib import Path
import subprocess

root=Path(__file__).resolve().parents[1]
core=Path(os.getenv("SPITZLI_CLOUD_SOURCE", root.parent/"cloud-stripe-operator")).resolve()
source=core/"contracts/spitzli/billing/v1"
assert (root/"proto/billing.proto").read_bytes()==(source/"billing.proto").read_bytes()
export=subprocess.check_output(["cargo","run","--offline","--locked","--quiet","--example","export_contract"],cwd=root)
assert export==(source/"requests.json").read_bytes(), "Review the billing schema diff before updating the contract"
print("All private billing RPCs and request schemas match the Cloud source.")
