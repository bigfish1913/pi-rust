#!/usr/bin/env python3
"""Verify the host attributes independent plugin usage to the exact tool call and branch."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import threading

spec = importlib.util.spec_from_file_location('resource_smoke', Path(__file__).with_name('resource-smoke.py'))
resource = importlib.util.module_from_spec(spec)
spec.loader.exec_module(resource)


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        self.connection.settimeout(5)
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.requests.append(request['messages'])
        if len(self.server.requests) == 1:
            params = {'text': self.server.mode, 'liveFixture': 'usage'}
            if self.server.nested:
                params = {'code': 'return (await tools.echo(' + json.dumps(params) + ')).content[0].text'}
            delta = {'role': 'assistant', 'tool_calls': [{
                'index': 0, 'id': 'original', 'type': 'function',
                'function': {'name': 'codemode' if self.server.nested else 'echo', 'arguments': json.dumps(params)}}]}
            finish = 'tool_calls'
        else:
            delta, finish = {'role': 'assistant', 'content': 'finished'}, 'stop'
        frame = {'id': 'fixture', 'object': 'chat.completion.chunk', 'model': 'local',
                 'choices': [{'index': 0, 'delta': delta, 'finish_reason': finish}]}
        data = ('data: ' + json.dumps(frame) + '\n\ndata: [DONE]\n\n').encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def exercise(args, root, server, nested):
    server.nested = nested
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'offline-fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}), encoding='utf-8')
    stub = str(args.plugin.resolve(strict=True))
    policy = agent / 'plugin-usage.json'
    if nested:
        policy.write_text(json.dumps([stub]))
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root), RPI_CODING_AGENT_DIR=str(agent),
               RPI_PLUGIN_STUB_LIVE_FIXTURE='1', RPI_PLUGIN_STUB_LAZY_TOOLS='0')
    sessions = root / 'sessions'
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--session-dir', str(sessions),
               '--no-approve', '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only',
               '--extension', stub, '--provider', 'fixture', '--model', 'local']
    if nested:
        command += ['--extension', str(args.codemode.resolve(strict=True))]
    host = resource.Host(command, root, env, timeout=20)
    try:
        host.wait(lambda msg: msg['type'] == 'ready')

        def prompt(mode, expected):
            server.requests = []
            server.mode = mode
            host.call('prompt', message='record usage')
            host.settlement()
            assert len(server.requests) == 2, len(server.requests)
            assert expected in str(server.requests[-1][-1]), server.requests[-1][-1]
            assert 'native smoke' not in json.dumps(server.requests)

        if not nested:
            prompt('check', 'usage refused')
            policy.write_text(json.dumps([stub, stub]))
            host.call('reload_resources')
            prompt('check', 'usage refused')
            policy.write_text(json.dumps([stub]))
            host.call('reload_resources')
            prompt('invalid', 'usage refused')
        prompt('check', 'usage recorded')
        if not nested:
            policy.unlink()
            host.call('reload_resources')
            prompt('check', 'usage refused')
        stats = host.call('get_stats')
        assert stats['totalTokens'] == 3, stats
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()
    records = [json.loads(line) for path in sessions.rglob('*.jsonl')
               for line in path.read_text(encoding='utf-8').splitlines()]
    row, = [r for r in records if r.get('type') == 'usage' and r.get('cause') == 'adjustment']
    details = row['details']
    assert row['lane'] == 'main' and row['runId'] and row['entryId'], row
    assert any(r.get('type') == 'operation_started' and r.get('id') == row['runId'] for r in records)
    previous = [r for r in records if r.get('kind') == 'entry' and r['seq'] < row['seq']]
    assert max(previous, key=lambda r: r['seq'])['id'] == row['entryId'], row
    assert row['usage']['totalTokens'] == 3 and details['note'] == 'native smoke'
    assert details['plugin'] == Path(stub).name
    if nested:
        assert details['toolCallId'] != 'original', row
        assert details['parentToolCallId'] == details['rootToolCallId'] == 'original', row
        assert details['rootToolName'] == 'codemode', row
    else:
        assert details['toolCallId'] == 'original' and 'parentToolCallId' not in details, row
    print('PASS', 'nested' if nested else 'direct', 'usage attribution')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runtime', type=Path)
    parser.add_argument('plugin', type=Path)
    parser.add_argument('--codemode', type=Path)
    args = parser.parse_args()
    with ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for nested in ([False, True] if args.codemode else [False]):
                with tempfile.TemporaryDirectory() as tmp:
                    exercise(args, Path(tmp).resolve(), server, nested)
        finally:
            server.shutdown()
            thread.join(timeout=5)
