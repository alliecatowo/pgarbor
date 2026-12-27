"""Stage GitHub prerelease assets without editing the source package manifests."""
import json
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

root = Path(__file__).resolve().parents[1]
version = (root/'packaging/VERSION').read_text().strip()
match = re.fullmatch(r'([0-9]+[.][0-9]+[.][0-9]+)-pre-alpha[.]([1-9][0-9]*)', version)
if not match:
    raise SystemExit("Invalid packaging/VERSION")
wheel_version = 'a'.join(match.groups())
target = Path(sys.argv[1]).resolve()
output = Path(sys.argv[2]).resolve()
output.mkdir(parents=True, exist_ok=True)
system = {'linux': 'linux', 'darwin': 'darwin'}[sys.platform]
arch = {'aarch64':'arm64', 'arm64':'arm64', 'x86_64':'x64'}[platform.machine()]
native = 'libpgarbor_ffi.' + ('so' if system == 'linux' else 'dylib')
suffix = f'{system}-{arch}'
licenses = ['LICENSE','LICENSE-MIT','LICENSE-APACHE','LICENSING.md']

with tempfile.TemporaryDirectory(dir=output) as tmp:
    stage = Path(tmp)
    with tarfile.open(output / f'pgarbor-{suffix}.tar.gz','w:gz') as archive:
        for file in [target/'pgarbor', target/native, root/'include/pgarbor.h', root/'packaging/VERSION', *(root/p for p in licenses)]:
            archive.add(file, arcname=f'pgarbor/{file.name}')
    node = stage/'node'
    node.mkdir()
    for name in ['index.js','index.d.ts']:
        shutil.copy(root/'bindings/node'/name, node)
    shutil.copy(target/native, node)
    meta = json.loads((root/'bindings/node/package.json').read_text())
    meta.update(os=[system], cpu=[arch], version=version)
    meta.pop('scripts')
    (node/'package.json').write_text(json.dumps(meta))
    python = stage/'python'
    python.mkdir()
    for folder in [node, python]:
        for name in licenses:
            shutil.copy(root/name, folder)
    subprocess.run(['npm','pack','--ignore-scripts','--pack-destination',str(stage)],cwd=node,check=True)
    next(stage.glob('*.tgz')).rename(output/f'pgarbor-node-{suffix}.tgz')
    shutil.copytree(root/'bindings/python/pgarbor',python/'pgarbor',ignore=shutil.ignore_patterns('__pycache__'))
    shutil.copy(target/native,python/'pgarbor')
    project = (root/'bindings/python/pyproject.toml').read_text().replace('version = "0.1.0"', f'version = "{wheel_version}"')
    project = project.replace(' (requires local libpgarbor_ffi build)','').replace('["setuptools"]','["setuptools>=77"]')
    project = project.replace('[project.urls]', 'license-files = ["LICENSE*", "LICENSING.md"]\n\n[project.urls]')
    (python/'pyproject.toml').write_text(project+'\n[tool.setuptools.package-data]\npgarbor = ["*.so", "*.dylib"]\n')
    shutil.copy(root/'packaging/wheel_setup.py',python/'setup.py')
    subprocess.run(['uv','build','--wheel','--out-dir',str(output)],cwd=python,check=True)
