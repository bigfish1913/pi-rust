#!/usr/bin/env python3
"""Run the cross-platform native plugin contracts without an external model or credentials."""
import argparse
from pathlib import Path
import subprocess
import sys

CASES = (
    'tool-contract', 'exposure', 'loadout', 'tool-presentation', 'message-end',
    'before-settle', 'context', 'overflow', 'cache-controls', 'usage',
)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--artifacts', type=Path, default=Path('target/debug'))
    args = parser.parse_args()
    directory = args.artifacts.resolve(strict=True)
    runtime = directory / ('rpi.exe' if sys.platform == 'win32' else 'rpi')
    library = directory / {'win32': 'plugin_stub.dll', 'darwin': 'libplugin_stub.dylib'}.get(
        sys.platform, 'libplugin_stub.so')
    for artifact in (runtime, library):
        if not artifact.is_file():
            parser.error(f'missing {artifact}, build rpi-cli and plugin-stub first')
    failed = []
    for case in CASES:
        print(f'Running native {case} smoke', flush=True)
        script = Path(__file__).resolve().with_name(f'native-{case}-smoke.py')
        try:
            subprocess.run([sys.executable, '-B', '-X', 'utf8', script, runtime, library], check=True, timeout=180)
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
            print(f'{case} failed: {error}', file=sys.stderr, flush=True)
            failed.append(case)
    if failed:
        raise SystemExit('Failed native contracts: ' + ', '.join(failed))


if __name__ == '__main__':
    main()
