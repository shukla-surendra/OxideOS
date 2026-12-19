#!/usr/bin/env python3
"""Regenerate mozilla-roots.der, the browser's built-in trusted root CAs.

Input is Mozilla's CA bundle in PEM form, as shipped by curl
(https://curl.se/ca/cacert.pem) or by Python's `certifi` package. It holds
only the roots Mozilla trusts for TLS servers.

Output is the DER certificates concatenated back to back; the browser walks
them with their own length headers. The bundle is MPL-2.0 licensed.

Usage: update-roots.py [cacert.pem]   (default: certifi's bundle)
"""
import base64, os, re, sys

src = sys.argv[1] if len(sys.argv) > 1 else __import__("certifi").where()
pem = open(src, encoding="ascii").read()
blobs = re.findall(r"-----BEGIN CERTIFICATE-----(.*?)-----END CERTIFICATE-----", pem, re.S)
out = b"".join(base64.b64decode("".join(b.split())) for b in blobs)
dst = os.path.join(os.path.dirname(os.path.abspath(__file__)), "mozilla-roots.der")
open(dst, "wb").write(out)
print(f"{len(blobs)} roots, {len(out)} bytes -> {dst}")
