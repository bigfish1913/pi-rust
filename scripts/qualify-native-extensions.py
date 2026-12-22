#!/usr/bin/env python3
"""Qualify locally built pi-rust and rpi-extension artifacts with isolated loopback fixtures."""
import argparse
from pathlib import Path
import subprocess
import sys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('extensions', type=Path, help='rpi-extension source checkout')
    parser.add_argument('--native-artifacts', type=Path, default=Path('target/debug'))
    parser.add_argument('--extension-artifacts', type=Path, help='default is EXTENSIONS/target/debug')
    parser.add_argument('--mcp-preview', required=True, type=Path, help='live adapter library')
    parser.add_argument('--codemode-preview', required=True, type=Path, help='loadout preview library')
    parser.add_argument('--installer-tests', type=Path, help='also run both POSIX PTY launch paths')
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    extension = args.extensions.resolve(strict=True)
    native = args.native_artifacts.resolve(strict=True)
    packages = (args.extension_artifacts or extension / 'target/debug').resolve(strict=True)
    tests = extension / 'packages/rpi-mcp-adapter/tests'
    exe = '.exe' if sys.platform == 'win32' else ''
    prefix = '' if exe else 'lib'
    suffix = {'win32': '.dll', 'darwin': '.dylib'}.get(sys.platform, '.so')

    def lib(directory, name):
        return (directory / (prefix + name + suffix)).resolve(strict=True)

    host = (native / ('rpi' + exe)).resolve(strict=True)
    stub = lib(native, 'plugin_stub')
    mcp = args.mcp_preview.resolve(strict=True)
    preview = args.codemode_preview.resolve(strict=True)
    code = lib(packages, 'rpi_codemode')

    def check(script, *arguments):
        print('Checking', script.name, *arguments, flush=True)
        subprocess.run([sys.executable, '-B', '-X', 'utf8', script, *arguments], check=True, timeout=300)

    check(root / 'scripts/native-contract-matrix.py', '--artifacts', native)
    check(root / 'scripts/native-cache-controls-smoke.py', host, stub, '--provider', lib(packages, 'rpi_provider'))
    check(root / 'scripts/native-exposure-smoke.py', host, stub, '--codemode', code)
    check(root / 'scripts/native-usage-smoke.py', host, stub, '--codemode', code)
    check(root / 'scripts/native-discovery-hints-smoke.py', host, stub, mcp)
    check(tests / 'live_native_smoke.py', host, mcp, '--pending-codemode', code)
    check(tests / 'live_native_smoke.py', host, mcp, '--pending-codemode', preview, '--loadout')
    for options in [('--automatic', '--loadout'), ('--restricted', '--loadout'), ('--mixed', '--loadout'),
                    ('--automatic', '--exact'), ('--structured',)]:
        check(tests / 'codemode_smoke.py', host, mcp, preview, *options)
    check(extension / 'packages/rpi-workflow/tests/native_workflow_smoke.py', '--rpi', host,
          '--workflow', lib(packages, 'rpi_workflow'), '--todo', lib(packages, 'rpi_todo'), '--contract-stub', stub)
    if args.installer_tests:
        if sys.platform == 'win32':
            parser.error('the optional dual PTY test requires POSIX')
        check(extension / 'packages/rpi-tui/tests/pty_tool_presentation.py', '--host', host, '--stub', stub,
              '--tui', packages / 'rpi-tui', '--extension', lib(packages, 'rpi_tui_extension'),
              '--installer-tests', args.installer_tests.resolve(strict=True))
    print('PASS cross-repository native plugin contracts')


if __name__ == '__main__':
    main()
