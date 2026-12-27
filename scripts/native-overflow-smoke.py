#!/usr/bin/env python3
"""Exercise one overflow recovery after a committed tool call, plus a repeated overflow."""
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
        index = len(self.server.requests)
        is_retry = index > 3 and any(m['role'] == 'tool' for m in request['messages'])
        if index == 3 or (is_retry and self.server.repeat):
            data = json.dumps({'error': {'code': 'context_length_exceeded', 'message': 'prompt is too long'}}).encode()
            self.send_response(400)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        if index == 2:
            delta = {'role': 'assistant', 'content': 'calling', 'tool_calls': [{
                'index': 0, 'id': 'original', 'type': 'function',
                'function': {'name': 'echo', 'arguments': json.dumps({'text': 'test'})}}]}
            finish = 'tool_calls'
        else:
            delta, finish = {'role': 'assistant', 'content': 'Earlier work summarized.' if index > 3 and not is_retry else 'finished'}, 'stop'
        frame = {'id': 'fixture', 'object': 'chat.completion.chunk', 'model': 'local',
                 'choices': [{'index': 0, 'delta': delta, 'finish_reason': finish}]}
        data = ('data: ' + json.dumps(frame) + '\n\ndata: [DONE]\n\n').encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def exercise(args, root, server, repeat):
    server.repeat = repeat
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'offline-fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}), encoding='utf-8')
    calls = root / 'calls.log'
    settings = {'compaction': {'enabled': True, 'keepRecentTokens': 1, 'reserveTokens': 128},
                'retry': {'enabled': False}}
    (agent / 'settings.json').write_text(json.dumps(settings), encoding='utf-8')
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root),
               RPI_CODING_AGENT_DIR=str(agent), RPI_PLUGIN_STUB_ECHO_LOG=str(calls))
    sessions = root / 'sessions'
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--session-dir', str(sessions),
               '--no-approve', '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only',
               '--extension', str(args.plugin.resolve(strict=True)), '--tools', 'echo', '--provider', 'fixture',
               '--model', 'local']
    host = resource.Host(command, root, env, timeout=20)
    try:
        host.wait(lambda msg: msg['type'] == 'ready')
        host.call('prompt', message='earlier task ' * 120)
        host.settlement()
        host.call('prompt', message='call echo once')
        result = host.__dict__.pop('settled', None) or host.wait(lambda msg: msg['type'] == 'agent_settled')
        # Earlier turn, tool call, overflow, one history summary and one retry.
        assert len(server.requests) == 5, (len(server.requests), result)
        summary, retry = server.requests[-2:]
        assert 'earlier task' in str(summary) and 'call echo once' not in str(summary)
        assert 'earlier task' not in str(retry)
        assert [m['role'] for m in retry[-3:]] == ['user', 'assistant', 'tool'], retry
        assert resource.text(retry[-3]['content']) == 'call echo once', retry
        assert retry[-2]['tool_calls'][0]['id'] == 'original', retry
        assert retry[-1]['tool_call_id'] == 'original', retry
        assert sum(any(m['role'] == 'tool' for m in msgs) for msgs in server.requests) == 2
        assert result['outcome'] == ('failed' if repeat else 'completed'), result
        assert 'Earlier work summarized.' in str(retry), retry
        assert 'context_length_exceeded' not in str(retry)
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()
    assert calls.read_text().splitlines() == ['echo']
    records = [json.loads(line) for path in sessions.rglob('*.jsonl')
               for line in path.read_text(encoding='utf-8').splitlines()]
    messages = [row['message'] for row in records if row.get('type') == 'message']
    tools = [m for m in messages if m['role'] == 'toolResult']
    assert len(tools) == 1 and tools[0]['toolCallId'] == 'original', tools
    assert resource.text(tools[0]['content']) == 'echo: test'
    compacted, = [row for row in records if row.get('type') == 'compaction']
    tail = compacted['retainedTail']
    assert [m['role'] for m in tail] == ['user', 'assistant', 'toolResult'], tail
    assert resource.text(tail[0]['content']) == 'call echo once'
    assert tail[-1]['toolCallId'] == 'original'
    assert 'split turn' not in compacted['summary']


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runtime', type=Path)
    parser.add_argument('plugin', type=Path)
    args = parser.parse_args()
    with ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for repeat in (False, True):
                with tempfile.TemporaryDirectory() as tmp:
                    exercise(args, Path(tmp).resolve(), server, repeat)
        finally:
            server.shutdown()
            thread.join(timeout=5)
    print('PASS overflow recovery, tool identity, no duplicate execution and retry bound')
