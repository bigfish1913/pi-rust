#!/usr/bin/env python3
"""Check locally built pi-rust and rpi-extension artifacts with loopback fixtures."""
import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('extensions', type=Path, help='trusted rpi-extension source checkout')
    parser.add_argument('--native-artifacts', type=Path, default=Path('target/debug'))
    parser.add_argument('--extension-artifacts', type=Path, help='default is EXTENSIONS/target/debug')
    parser.add_argument('--mcp-preview', required=True, type=Path, help='adapter built by build-live.py')
    parser.add_argument('--codemode-preview', type=Path, help='also test CodeMode built by build-loadout.py')
    parser.add_argument('--installer-tests', type=Path, help='also run both POSIX PTY launch paths')
    args = parser.parse_args()
    if args.installer_tests and os.name != 'posix':
        parser.error('the optional dual PTY test requires POSIX')

    scripts = Path(__file__).resolve().parent
    extensions = args.extensions / 'packages'
    packages = args.extension_artifacts or args.extensions / 'target/debug'
    native = args.native_artifacts.resolve()
    tests = extensions / 'rpi-mcp-adapter/tests'
    prefix = '' if sys.platform == 'win32' else 'lib'
    suffix = {'win32': '.dll', 'darwin': '.dylib'}.get(sys.platform, '.so')

    def required(path):
        if not path.is_file():
            parser.error(f'missing fixture or artifact: {path}')
        return path.resolve(strict=True)

    def library(directory, name):
        return required(directory / (prefix + name + suffix))

    host = required(native / ('rpi.exe' if sys.platform == 'win32' else 'rpi'))
    stub = library(native, 'plugin_stub')
    mcp = required(args.mcp_preview)
    code = library(packages, 'rpi_codemode')
    cases = [
        (scripts / 'native-contract-matrix.py', '--artifacts', native),
        (scripts / 'native-cache-controls-smoke.py', host, stub, '--provider', library(packages, 'rpi_provider')),
        (scripts / 'native-exposure-smoke.py', host, stub, '--codemode', code),
        (scripts / 'native-discovery-hints-smoke.py', host, stub, mcp),
        (scripts / 'native-usage-smoke.py', host, stub, '--codemode', code),
    ]
    for mode in ('--deferred', '--exact', '--automatic'):
        cases.append((tests / 'live_native_smoke.py', host, mcp, mode))
    cases.append((tests / 'live_native_smoke.py', host, mcp, '--pending-codemode', code))
    for options in [('--automatic',), ('--restricted',), ('--mixed',), ('--automatic', '--exact'), ('--structured',)]:
        cases.append((tests / 'codemode_smoke.py', host, mcp, code, *options))
    if args.codemode_preview:
        preview = required(args.codemode_preview)
        cases.append((tests / 'live_native_smoke.py', host, mcp, '--pending-codemode', preview, '--loadout'))
        for mode in ('--automatic', '--restricted', '--mixed'):
            cases.append((tests / 'codemode_smoke.py', host, mcp, preview, mode, '--loadout'))
        for options in [('--automatic', '--exact'), ('--structured',)]:
            cases.append((tests / 'codemode_smoke.py', host, mcp, preview, *options))
    cases.append((extensions / 'rpi-workflow/tests/native_workflow_smoke.py', '--rpi', host,
                  '--workflow', library(packages, 'rpi_workflow'), '--todo', library(packages, 'rpi_todo'),
                  '--contract-stub', stub))
    if args.installer_tests:
        cases.append((extensions / 'rpi-tui/tests/pty_tool_presentation.py', '--host', host, '--stub', stub,
                      '--tui', required(packages / 'rpi-tui'), '--extension', library(packages, 'rpi_tui_extension'),
                      '--installer-tests', required(args.installer_tests)))

    # Validate every entry point before starting the first host. Run the paired
    # checkout's scripts without inheriting credentials or user plugin settings.
    commands = [(required(script), *arguments) for script, *arguments in cases]
    for script, *arguments in commands:
        print('Checking', script.name, *arguments, flush=True)
        with tempfile.TemporaryDirectory(prefix='rpi-check-') as tmp:
            env = {k: os.environ[k] for k in ('PATH', 'SYSTEMROOT', 'WINDIR', 'PATHEXT') if k in os.environ}
            env.update(HOME=tmp, USERPROFILE=tmp, TEMP=tmp, TMP=tmp, TMPDIR=tmp)
            subprocess.run([sys.executable, '-B', '-X', 'utf8', script, *arguments], cwd=tmp, env=env,
                           check=True, timeout=300)
    print('PASS cross-repository native plugin contracts', len(commands), 'checks')


if __name__ == '__main__':
    main()
