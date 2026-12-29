"""Stage GitHub prerelease assets without editing the source package manifests."""
import json
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from pathlib import Path

root = Path(__file__).resolve().parents[1]


def parse_wheel_version(version: str) -> str:
    match = re.fullmatch(r'([0-9]+[.][0-9]+[.][0-9]+)-pre-alpha[.]([1-9][0-9]*)', version)
    if not match:
        raise SystemExit(f"Invalid packaging/VERSION: {version!r}")
    return 'a'.join(match.groups())


def update_pyproject_toml(src_text: str, wheel_version: str) -> str:
    """Update bindings/python/pyproject.toml using TOML validation (no brittle literal version replace)."""
    parsed = tomllib.loads(src_text)
    if 'project' not in parsed or 'version' not in parsed['project']:
        raise ValueError("pyproject.toml is missing [project].version")
    if 'build-system' not in parsed or 'requires' not in parsed['build-system']:
        raise ValueError("pyproject.toml is missing [build-system].requires")

    lines = src_text.splitlines(keepends=True)
    section = None
    replaced_version = False
    replaced_description = False
    replaced_requires = False
    has_license_files = 'license-files' in parsed['project']
    has_package_data = 'package-data' in parsed.get('tool', {}).get('setuptools', {})

    out: list[str] = []
    for line in lines:
        sec_match = re.match(r'^\s*\[([^\]]+)\]\s*$', line)
        if sec_match:
            new_section = sec_match.group(1).strip()
            if section == 'project' and not has_license_files and new_section == 'project.urls':
                out.append('license-files = ["LICENSE*", "LICENSING.md", "THIRD_PARTY_NOTICES.md"]\n\n')
                has_license_files = True
            section = new_section
            out.append(line)
            continue

        if section == 'project' and re.match(r'^\s*version\s*=', line):
            out.append(f'version = "{wheel_version}"\n')
            replaced_version = True
        elif section == 'project' and re.match(r'^\s*description\s*=', line):
            cleaned = line.replace(' (requires local libpgarbor_ffi build)', '')
            out.append(cleaned)
            replaced_description = True
        elif section == 'build-system' and re.match(r'^\s*requires\s*=', line):
            out.append('requires = ["setuptools>=77"]\n')
            replaced_requires = True
        else:
            out.append(line)

    if not replaced_version:
        raise ValueError("Failed to replace [project].version in pyproject.toml")
    if not replaced_description:
        raise ValueError("Failed to locate [project].description in pyproject.toml")
    if not replaced_requires:
        raise ValueError("Failed to replace [build-system].requires in pyproject.toml")

    result = ''.join(out)
    if not has_license_files:
        result = result.rstrip('\n') + '\n'
        result = re.sub(
            r'(?m)^(\[project\]\n)',
            r'\1license-files = ["LICENSE*", "LICENSING.md", "THIRD_PARTY_NOTICES.md"]\n',
            result,
            count=1,
        )
    if not has_package_data:
        result = result.rstrip('\n') + '\n\n[tool.setuptools.package-data]\npgarbor = ["*.so", "*.dylib"]\n'

    validated = tomllib.loads(result)
    assert validated['project']['version'] == wheel_version, (
        f"version mismatch: {validated['project']['version']!r} != {wheel_version!r}"
    )
    assert validated['project'].get('license-files') == ["LICENSE*", "LICENSING.md", "THIRD_PARTY_NOTICES.md"], (
        f"unexpected license-files: {validated['project'].get('license-files')!r}"
    )
    assert validated['build-system']['requires'] == ["setuptools>=77"], (
        f"unexpected build-system.requires: {validated['build-system']['requires']!r}"
    )
    assert validated['tool']['setuptools']['package-data']['pgarbor'] == ["*.so", "*.dylib"]
    assert '(requires local libpgarbor_ffi build)' not in validated['project'].get('description', '')
    return result


def self_test() -> None:
    sample = (root / 'bindings/python/pyproject.toml').read_text()
    updated = update_pyproject_toml(sample, '0.2.0a7')
    parsed = tomllib.loads(updated)
    assert parsed['project']['version'] == '0.2.0a7'
    # Verify non-0.1.0 input versions work too (proving we aren't hardcoded to "0.1.0").
    bumped = re.sub(r'(?m)^version = "[^"]+"$', 'version = "9.8.7"', sample, count=1)
    updated2 = update_pyproject_toml(bumped, '9.8.7a3')
    assert tomllib.loads(updated2)['project']['version'] == '9.8.7a3'
    # Verify malformed TOML or missing version raises.
    for bad in ['[project]\nname = "x"\n', 'not valid toml = =']:
        try:
            update_pyproject_toml(bad, '1.0.0a1')
        except (ValueError, tomllib.TOMLDecodeError):
            pass
        else:
            raise AssertionError(f"expected error for bad input: {bad!r}")
    assert parse_wheel_version('0.1.0-pre-alpha.4') == '0.1.0a4'
    print("packaging/native.py self-test PASSED")


def main() -> None:
    if len(sys.argv) == 2 and sys.argv[1] == '--self-test':
        self_test()
        return

    version = (root/'packaging/VERSION').read_text().strip()
    wheel_version = parse_wheel_version(version)
    target = Path(sys.argv[1]).resolve()
    output = Path(sys.argv[2]).resolve()
    output.mkdir(parents=True, exist_ok=True)
    system = {'linux': 'linux', 'darwin': 'darwin'}[sys.platform]
    arch = {'aarch64':'arm64', 'arm64':'arm64', 'x86_64':'x64'}[platform.machine()]
    native = 'libpgarbor_ffi.' + ('so' if system == 'linux' else 'dylib')
    suffix = f'{system}-{arch}'
    licenses = ['LICENSE','LICENSE-MIT','LICENSE-APACHE','LICENSING.md','THIRD_PARTY_NOTICES.md']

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
        project = update_pyproject_toml((root/'bindings/python/pyproject.toml').read_text(), wheel_version)
        (python/'pyproject.toml').write_text(project)
        shutil.copy(root/'packaging/wheel_setup.py',python/'setup.py')
        subprocess.run(['uv','build','--wheel','--out-dir',str(output)],cwd=python,check=True)


if __name__ == '__main__':
    main()
