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
    newline = '\r\n' if any(line.endswith('\r\n') for line in lines) else '\n'
    section = None
    replaced_version = False
    replaced_description = False
    replaced_requires = False
    skipping_requires = False
    requires_depth = 0
    has_license_files = 'license-files' in parsed['project']
    pkg_data_table = parsed.get('tool', {}).get('setuptools', {}).get('package-data')
    has_package_data = isinstance(pkg_data_table, dict)
    has_pgarbor_package_data = isinstance(pkg_data_table, dict) and 'pgarbor' in pkg_data_table

    def _bracket_delta(text: str) -> int:
        depth = 0
        in_basic = False
        in_literal = False
        escaped = False
        for ch in text:
            if in_basic:
                if escaped:
                    escaped = False
                elif ch == '\\':
                    escaped = True
                elif ch == '"':
                    in_basic = False
            elif in_literal:
                if ch == "'":
                    in_literal = False
            elif ch == '#':
                break
            elif ch == '"':
                in_basic = True
            elif ch == "'":
                in_literal = True
            elif ch == '[':
                depth += 1
            elif ch == ']':
                depth -= 1
        return depth

    out: list[str] = []
    for line in lines:
        if skipping_requires:
            requires_depth += _bracket_delta(line)
            if requires_depth <= 0:
                skipping_requires = False
                requires_depth = 0
            continue

        sec_match = re.match(r'^\s*\[([^\]]+)\]\s*(?:#.*)?$', line)
        if sec_match:
            new_section = sec_match.group(1).strip()
            if section == 'project' and not has_license_files and new_section == 'project.urls':
                out.append(f'license-files = ["LICENSE*", "LICENSING.md", "THIRD_PARTY_NOTICES.md"]{newline}{newline}')
                has_license_files = True
            if section == 'tool.setuptools.package-data' and has_package_data and not has_pgarbor_package_data:
                out.append(f'pgarbor = ["*.so", "*.dylib"]{newline}')
                has_pgarbor_package_data = True
            section = new_section
            out.append(line)
            continue

        if section == 'project' and re.match(r'^\s*version\s*=', line):
            out.append(f'version = "{wheel_version}"{newline}')
            replaced_version = True
        elif section == 'project' and re.match(r'^\s*description\s*=', line):
            cleaned = line.replace(' (requires local libpgarbor_ffi build)', '')
            out.append(cleaned)
            replaced_description = True
        elif section == 'build-system' and re.match(r'^\s*requires\s*=', line):
            rhs = line.split('=', 1)[1]
            requires_depth = _bracket_delta(rhs)
            if requires_depth > 0:
                skipping_requires = True
            out.append(f'requires = ["setuptools>=77"]{newline}')
            replaced_requires = True
        else:
            out.append(line)

    if skipping_requires:
        raise ValueError("Unterminated [build-system].requires array in pyproject.toml")
    if not replaced_version:
        raise ValueError("Failed to replace [project].version in pyproject.toml")
    if not replaced_description:
        raise ValueError("Failed to locate [project].description in pyproject.toml")
    if not replaced_requires:
        raise ValueError("Failed to replace [build-system].requires in pyproject.toml")

    if section == 'tool.setuptools.package-data' and has_package_data and not has_pgarbor_package_data:
        out.append(f'pgarbor = ["*.so", "*.dylib"]{newline}')
        has_pgarbor_package_data = True

    result = ''.join(out)
    if not has_license_files:
        result = result.rstrip('\r\n') + newline
        result = re.sub(
            r'(?m)^(\s*\[project\][^\r\n]*\r?\n)',
            rf'\1license-files = ["LICENSE*", "LICENSING.md", "THIRD_PARTY_NOTICES.md"]{newline}',
            result,
            count=1,
        )
    if not has_package_data:
        result = result.rstrip('\r\n') + f'{newline}{newline}[tool.setuptools.package-data]{newline}pgarbor = ["*.so", "*.dylib"]{newline}'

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
    # Verify multiline [build-system].requires, header comments, and CRLF endings.
    multiline = (
        '[project] # pkg\r\n'
        'name = "pgarbor"\r\n'
        'version = "2.3.4"\r\n'
        'description = "Demo (requires local libpgarbor_ffi build)"\r\n'
        '\r\n'
        '[build-system] # build\r\n'
        'requires = [\r\n'
        '    "setuptools>=61", # comment with ]\r\n'
        '    "wheel",\r\n'
        ']\r\n'
        'build-backend = "setuptools.build_meta"\r\n'
        '\r\n'
        '[tool.setuptools.package-data]\r\n'
        'other = ["*.txt"]\r\n'
    )
    updated3 = update_pyproject_toml(multiline, '2.3.4a5')
    parsed3 = tomllib.loads(updated3)
    assert parsed3['project']['version'] == '2.3.4a5'
    assert parsed3['build-system']['requires'] == ['setuptools>=77']
    assert parsed3['tool']['setuptools']['package-data']['other'] == ['*.txt']
    assert parsed3['tool']['setuptools']['package-data']['pgarbor'] == ['*.so', '*.dylib']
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
