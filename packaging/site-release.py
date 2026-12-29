# SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"""Refresh the pinned Next.js download manifest from verified release assets."""
import hashlib
import json
from pathlib import Path
import re
import sys
import tomllib

here = Path(__file__).resolve().parent
version = (here / 'VERSION').read_text().strip()
match = re.fullmatch(r'([0-9]+[.][0-9]+[.][0-9]+)-pre-alpha[.]([1-9][0-9]*)', version)
if not match:
    raise SystemExit('Invalid packaging/VERSION')
wheel = 'a'.join(match.groups())
folder = Path(sys.argv[1])
sums = (folder / 'SHA256SUMS').read_text().splitlines()
assets = {}
for key, filename in {
    'linux': 'pgarbor-linux-x64.tar.gz',
    'mac': 'pgarbor-darwin-arm64.tar.gz',
    'linuxNode': 'pgarbor-node-linux-x64.tgz',
    'macNode': 'pgarbor-node-darwin-arm64.tgz',
    'docker': 'pgarbor-image-linux-x64.tar.gz',
    'rust': f'pgarbor-source-{version}.tar.gz',
}.items():
    assets[key] = filename
for key, suffix in [('linuxPython', 'linux_x86_64'), ('macPython', 'macosx_*_arm64')]:
    path, = folder.glob(f'pgarbor-{wheel}-py3-none-{suffix}.whl')
    if not re.fullmatch(r'[a-zA-Z0-9._-]+', path.name):
        raise SystemExit('Unexpected wheel name')
    assets[key] = path.name
manifest = {}
for key, filename in assets.items():
    path = folder / filename
    with path.open('rb') as stream:
        digest = hashlib.file_digest(stream, 'sha256').hexdigest()
    sums.remove(f'{digest}  ./{filename}')
    manifest[key] = dict(name=filename, bytes=path.stat().st_size, sha256=digest)
members = tomllib.loads((here.parent / 'Cargo.toml').read_text())["workspace"]["members"]
for member in members:
    package = tomllib.loads((here.parent / member / "Cargo.toml").read_text())["package"]
    if package.get("publish") is False:
        continue
    path = folder / f'{package["name"]}-{version}.crate'
    with path.open('rb') as stream:
        digest = hashlib.file_digest(stream, 'sha256').hexdigest()
    sums.remove(f'{digest}  ./{path.name}')
if sums:
    raise SystemExit('Unrecognized checksums')
output = here.parent / 'console/app/(site)/install/release.json'
output.write_text(json.dumps(dict(tag='v'+version, assets=manifest), indent=2)+'\n')
