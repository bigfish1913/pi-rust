#!/usr/bin/env python3
"""Check byte preflight, 413 recovery and auto-compaction through native RPC."""
import argparse
import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
import os
from pathlib import Path
import random
import struct
import tempfile
import threading
import zlib

spec = importlib.util.spec_from_file_location('resource_smoke', Path(__file__).with_name('resource-smoke.py'))
resource = importlib.util.module_from_spec(spec)
spec.loader.exec_module(resource)


def image(n):
    def chunk(kind, payload):
        return struct.pack('!I', len(payload)) + kind + payload + struct.pack('!I', zlib.crc32(kind + payload))

    rng = random.Random(123)
    rows = zlib.compress(b''.join(b'\0' + rng.randbytes(n * 3) for _ in range(n)))
    header = struct.pack('!IIBBBBB', n, n, 8, 2, 0, 0, 0)
    png = b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', header) + chunk(b'IDAT', rows) + chunk(b'IEND', b'')
    return {'type': 'image', 'mimeType': 'image/png', 'data': base64.b64encode(png).decode()}


class Gateway(BaseHTTPRequestHandler):
    def do_POST(self):
        self.connection.settimeout(5)
        body = self.rfile.read(int(self.headers['Content-Length']))
        self.server.requests.append(body)
        if len(body) > 105000:
            self.send_response(413)
            self.send_header('Content-Length', '0')
            self.end_headers()
            return
        delta = {'role': 'assistant', 'content': 'Earlier work summarized.'}
        frame = {'choices': [{'index': 0, 'delta': delta, 'finish_reason': 'stop'}]}
        data = ('data: ' + json.dumps(frame) + '\n\ndata: [DONE]\n\n').encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def exercise(binary, root, server, limit, auto):
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    model = {'id': 'local', 'name': 'local', 'input': ['text', 'image'], 'contextWindow': 1000000, 'maxTokens': 2048}
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'offline-fixture', 'models': [model]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}), encoding='utf-8')
    (agent / 'settings.json').write_text(json.dumps({'compaction': {'enabled': auto}}), encoding='utf-8')
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root), RPI_CODING_AGENT_DIR=str(agent),
               RPI_OFFLINE='1', RPI_MAX_REQUEST_BYTES=str(limit))
    cmd = [str(binary), '--mode', 'rpc', '--offline', '--local-only', '--no-builtin-tools', '--no-extensions',
           '--no-prompt-templates', '--no-skills', '--no-context-files', '--session-dir', str(root / 'sessions'),
           '--provider', 'fixture', '--model', 'local']
    host = resource.Host(cmd, root, env, timeout=20)

    def ask(n, failed=False):
        blocks = [{'type': 'text', 'text': 'inspect' if n else 'continue'}]
        if n:
            blocks.append(image(n))
        # These image commands exceed the resource fixture's 4 KiB send limit.
        command = {'type': 'prompt', 'id': 'image', 'contentBlocks': blocks}
        host.proc.stdin.write((json.dumps(command) + '\n').encode())
        host.proc.stdin.flush()
        reply = host.wait(lambda m: m.get('id') == 'image' and m['type'] == 'response')
        assert reply['success'], reply
        if failed:
            result = host.__dict__.pop('settled', None) or host.wait(lambda m: m['type'] == 'agent_settled')
            assert result['outcome'] == 'failed' and 'byte budget' in result['error'], result
        else:
            host.settlement()

    try:
        host.wait(lambda m: m['type'] == 'ready')
        ask(128)
        ask(128)
        ask(0)
        requests = server.requests
        sizes = list(map(len, requests))
        assert max(sizes) <= limit, sizes
        if limit > 105000:
            # Exactly one rejection. The next prompt uses the learned hint.
            assert len(sizes) == 4 and sizes[1] > 105000 and max(sizes[2:]) <= 105000, sizes
        elif auto:
            assert any(b'<conversation>' in body for body in requests), sizes
        else:
            assert len(sizes) == 3 and b'Image omitted' in requests[1], sizes
            ask(200, failed=True)
            assert len(requests) == 3, 'oversized latest input reached the gateway'
            ask(0)
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runtime', type=Path)
    args = parser.parse_args()
    with ThreadingHTTPServer(('127.0.0.1', 0), Gateway) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for limit, auto in [(105000, False), (230000, False), (105000, True)]:
                with tempfile.TemporaryDirectory() as tmp:
                    exercise(args.runtime.resolve(strict=True), Path(tmp).resolve(), server, limit, auto)
        finally:
            server.shutdown()
            thread.join(timeout=5)
    print('PASS native request byte limits, image aging, 413 recovery and automatic compaction')
