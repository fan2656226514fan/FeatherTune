#!/usr/bin/env python3
"""Bind the packaged ELFs (bin/feather & bin/scx_feather) to the Rust/BPF sources that produced them."""
import hashlib
import json
import pathlib
import subprocess
from datetime import datetime, timezone

ROOT = pathlib.Path(__file__).resolve().parent.parent
INFO = ROOT / 'module/etc/build-info.json'
BIN = ROOT / 'module/bin/feather'
SCX_BIN = ROOT / 'module/bin/scx_feather'


def _digest_files(files):
    digest = hashlib.sha256()
    for path in files:
        if not path.exists():
            continue
        digest.update(path.relative_to(ROOT).as_posix().encode() + b'\0')
        digest.update(path.read_bytes().replace(b'\r\n', b'\n'))
        digest.update(b'\0')
    return digest.hexdigest()


def source_digest():
    files = sorted((ROOT / 'rust').rglob('*.rs')) + [
        ROOT / 'Cargo.toml',
        ROOT / 'Cargo.lock',
        ROOT / '.cargo/config.toml',
    ]
    return _digest_files(files)


def scx_source_digest():
    files = sorted((ROOT / 'scx').rglob('*.[ch]'))
    return _digest_files(files)


def verify():
    info = json.loads(INFO.read_text(encoding='utf-8'))
    if info['source_sha256'] != source_digest():
        raise ValueError('Rust sources changed after compilation; run tools/build_arm64.sh')
    if info['binary_sha256'] != hashlib.sha256(BIN.read_bytes()).hexdigest():
        raise ValueError('bin/feather does not match build-info.json')
    if not SCX_BIN.exists():
        raise ValueError('module/bin/scx_feather missing; run tools/build_scx.sh')
    if info.get('scx_source_sha256') != scx_source_digest():
        raise ValueError('scx BPF/loader sources changed after compilation; run tools/build_scx.sh && tools/build_arm64.sh')
    if info.get('scx_binary_sha256') != hashlib.sha256(SCX_BIN.read_bytes()).hexdigest():
        raise ValueError('bin/scx_feather does not match build-info.json')
    return info


def main():
    info = {
        'target': 'aarch64-unknown-linux-gnu',
        'linkage': 'static',
        'rustc': subprocess.check_output(['rustc', '--version'], text=True).strip(),
        'built_at_utc': datetime.now(timezone.utc).isoformat(),
        'source_sha256': source_digest(),
        'binary_sha256': hashlib.sha256(BIN.read_bytes()).hexdigest(),
        'scx_source_sha256': scx_source_digest(),
        'scx_binary_sha256': hashlib.sha256(SCX_BIN.read_bytes()).hexdigest() if SCX_BIN.exists() else '',
        'device_tested': False,
    }
    INFO.write_text(json.dumps(info, ensure_ascii=False, indent=2) + '\n', encoding='utf-8')
    print(json.dumps(info, ensure_ascii=False))


if __name__ == '__main__':
    main()
