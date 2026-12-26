#!/usr/bin/env python3
"""Make ca-roots.der, the root certificates the browsers trust, at build time.

The list is not kept in the repository. It is made from the one
installed on the build machine, or from the PEM bundle named by $OXIDE_CA_BUNDLE.

Output is the DER certificates concatenated back to back; the browser walks
them with their own length headers.

Usage: update-roots.py [bundle.pem]
"""
import base64, os, re, sys

# Lists that are kept up to date. Not macOS's /etc/ssl/cert.pem: it is years old,
# lacks newer authorities and has some that browsers no longer trust.
LISTS = ("/opt/homebrew/share/ca-certificates/cacert.pem",  # Homebrew
         "/usr/local/share/ca-certificates/cacert.pem",
         "/etc/ssl/certs/ca-certificates.crt",              # Debian, Ubuntu, Arch, Alpine
         "/etc/pki/tls/certs/ca-bundle.crt")                # Fedora, RHEL


def certifi():
    try:
        return __import__("certifi").where()
    except ImportError:
        return None


src = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("OXIDE_CA_BUNDLE")
src = src or next((p for p in LISTS if os.path.exists(p)), None) or certifi()
if not src:
    sys.exit("update-roots.py: no CA bundle found; install ca-certificates (apt or brew) or set OXIDE_CA_BUNDLE")
with open(src, encoding="utf-8", errors="replace") as f:
    pem = f.read()
blobs = re.findall(r"-----BEGIN CERTIFICATE-----(.*?)-----END CERTIFICATE-----", pem, re.S)
if not blobs:
    sys.exit(f"update-roots.py: no certificates in {src}")
out = b"".join(base64.b64decode("".join(b.split())) for b in blobs)
dst = os.path.join(os.path.dirname(os.path.abspath(__file__)), "ca-roots.der")
with open(dst + ".tmp", "wb") as f:
    f.write(out)
os.replace(dst + ".tmp", dst)
print(f"{len(blobs)} roots from {src}, {len(out)} bytes -> {dst}")
