#!/usr/bin/env python3
"""Exercise a trusted plugin-stub against an isolated native RPC host and loopback model."""
import argparse
import importlib.util
import json
import os
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

spec = importlib.util.spec_from_file_location('resource_smoke', Path(__file__).with_name('resource-smoke.py'))
resource = importlib.util.module_from_spec(spec)
spec.loader.exec_module(resource)
require = resource.require


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        self.connection.settimeout(5)
        size = int(self.headers['Content-Length'])
        if not 0 < size <= resource.MAX_LINE or len(self.server.requests) >= 2:
            self.server.extra_request = True
            self.send_error(400)
            return
        self.server.requests.append(json.loads(self.rfile.read(size))['messages'])
        payload = b''.join(b'data: ' + json.dumps({
            'id': 'fixture', 'object': 'chat.completion.chunk', 'model': 'local',
            'choices': [{'index': 0, 'delta': delta, 'finish_reason': finish}],
        }).encode() + b'\n\n' for delta, finish in [({'role': 'assistant', 'content': 'ok'}, None), ({}, 'stop')])
        payload += b'data: [DONE]\n\n'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def compact(host, instructions):
    host.call('compact', customInstructions=instructions)
    return host.__dict__.pop('settled', None) or host.wait(lambda msg: msg['type'] == 'agent_settled')


def exercise(args, root, server):
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'offline-fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}), encoding='utf-8')
    failures = root / 'compaction-failures.jsonl'
    env = dict(RPI_PLUGIN_STUB_COMPACT_LOG=str(failures), PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root),
               RPI_CODING_AGENT_DIR=str(agent), RPI_PLUGIN_STUB_CONTEXT='1')
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--no-session', '--no-context-files',
               '--no-skills', '--no-prompt-templates', '--local-only', '--extension', str(args.plugin.resolve(strict=True)),
               '--tools', 'echo', '--provider', 'fixture', '--model', 'local']
    host = resource.Host(command, root, env, timeout=15)
    try:
        host.wait(lambda msg: msg['type'] == 'ready')
        original = ['first durable prompt', 'second durable prompt']
        for prompt in original:
            host.call('prompt', message=prompt)
            host.settlement()
        history = host.call('get_messages')['messages']
        require([m['content'] for m in history if m['role'] == 'user'] == original, 'stored input changed')
        failed = compact(host, 'bad')
        require(failed['outcome'] == 'failed' and 'headings' in failed['error'], 'invalid summary accepted')
        require(compact(host, 'focus')['outcome'] == 'compacted', 'custom compaction failed')
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()
    event, = [json.loads(line) for line in failures.read_text(encoding='utf-8').splitlines()]
    require(event['kind'] == 'session_compact_failed' and event['reason'] == 'manual', 'missing failure event')
    require(event['fromExtension'] and not event['aborted'] and not event['willRetry'], 'incorrect failure source')
    require('headings' in event['errorMessage'], 'incorrect validation error')
    require(len(server.requests) == 2 and not server.extra_request, 'unexpected summary request')
    for messages in server.requests:
        require(resource.text(messages[-1]['content']) == 'temporary user text', 'user edit missing')
        require('temporary system prompt' in resource.text(messages[0]['content']), 'system edit missing')
    require(original[0] in str(server.requests[1]), 'previous edit leaked into next request')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runtime', type=Path)
    parser.add_argument('plugin', type=Path)
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        server.requests, server.extra_request = [], False
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            exercise(parser.parse_args(), Path(tmp), server)
        finally:
            server.shutdown()
            thread.join(timeout=5)
    print('PASS request-local edits, original transcript, summary validation and custom compaction')
