#!/usr/bin/env python3
"""Time spawn to the first get_state response, then verify the tool inventory."""
import argparse
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import tempfile
import threading
import time


def sample(binary, root, home, mode, count, diagnostic=False):
    env = {k: os.environ[k] for k in ('PATH', 'SYSTEMROOT', 'WINDIR', 'TMPDIR', 'TMP', 'TEMP')
           if k in os.environ}
    agent = home / ('plain' if mode == 'eager' else 'cached')
    env.update(HOME=str(root), USERPROFILE=str(root), RPI_CODING_AGENT_DIR=str(agent),
               RPI_OFFLINE='1', ANTHROPIC_API_KEY='offline-fixture',
               RPI_PLUGIN_STUB_LAZY_TOOLS='0' if mode == 'eager' else '1')
    if diagnostic:
        env['RPI_PLUGIN_TIMINGS'] = '1'
    with tempfile.TemporaryFile() as stderr:
        start = time.perf_counter_ns()
        with subprocess.Popen([binary, '--mode', 'rpc', '--extensions-dir', home / 'extensions'], cwd=root, env=env,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=stderr, text=True, encoding='utf-8') as proc:
            timer = threading.Timer(30, proc.kill)
            timer.start()
            elapsed = None
            tools = None
            try:
                proc.stdin.write('{"id":"s","type":"get_state"}\n'
                                 '{"id":"t","type":"get_available_tools"}\n')
                proc.stdin.flush()
                for line in proc.stdout:
                    reply = json.loads(line)
                    if reply.get('type') != 'response' or not reply.get('success'):
                        continue
                    if reply.get('id') == 's':
                        elapsed = (time.perf_counter_ns() - start) / 1e6
                    if reply.get('id') == 't':
                        tools = reply['data']['tools']
                    if tools is not None and elapsed is not None:
                        break
                proc.stdin.close()
                proc.wait()
            finally:
                timer.cancel()
            stderr.seek(0)
            log = stderr.read().decode(errors='replace')
            if proc.returncode or elapsed is None or tools is None or tools.count('echo') != int(count > 0):
                raise RuntimeError(f'{mode} failed RPC validation, exit {proc.returncode}: {log[:400]}')
            if diagnostic:
                timings = [dict(pair.split('=') for pair in line.split()[1:])
                           for line in log.splitlines() if line.startswith('RPI_PLUGIN_TIMINGS ')]
                if len(timings) != count or any(int(t['deferred']) != int(mode == 'hit') for t in timings):
                    raise RuntimeError(f'unexpected registration timings for {mode}: {timings}')
                return [sum(int(t[key]) for t in timings) / 1e6 for key in ('open_ns', 'register_ns')]
            return elapsed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--rpi', type=Path, required=True)
    parser.add_argument('--stub', type=Path, required=True)
    parser.add_argument('--runs', type=int, default=9)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error('runs must be positive')
    binary = args.rpi.resolve(strict=True)
    stub = args.stub.resolve(strict=True)
    print('copies  eager_ms  first_fill_ms  hit_ms  open_ms  register_ms')
    with tempfile.TemporaryDirectory(prefix='rpi-bench-') as tmp:
        root = Path(tmp)
        for n in (0, 7, 25):
            home = root / str(n)
            extensions = home / 'extensions'
            extensions.mkdir(parents=True)
            for agent in ('plain', 'cached'):
                (home / agent).mkdir()
            for i in range(n):
                shutil.copy(stub, extensions / f'fixture-{i}{stub.suffix}')
            # Exclude OS first-open verification of newly copied libraries.
            sample(binary, root, home, 'eager', n)
            opened, registered = sample(binary, root, home, 'eager', n, True)
            fill = sample(binary, root, home, 'fill', n)
            sample(binary, root, home, 'hit', n, True)
            # Alternate order to reduce bias from load and filesystem warming.
            samples = {'eager': [], 'hit': []}
            for run in range(args.runs):
                for mode in (('eager', 'hit') if run % 2 else ('hit', 'eager')):
                    samples[mode].append(sample(binary, root, home, mode, n))
            eager = statistics.median(samples['eager'])
            hit = statistics.median(samples['hit'])
            print(f'{n:6}  {eager:8.2f}  {fill:13.2f}  {hit:6.2f}  {opened:7.2f}  {registered:11.2f}')


if __name__ == '__main__':
    main()
