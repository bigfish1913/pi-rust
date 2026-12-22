#!/usr/bin/env python3
"""Compare native message edits across RPC events, model history and saved messages."""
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
            delta = {'role': 'assistant', 'content': 'calling', 'tool_calls': [{
                'index': 0, 'id': 'original', 'type': 'function',
                'function': {'name': 'echo', 'arguments': json.dumps({'text': 'test'})}}]}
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


class Host(resource.Host):
    def __init__(self, *args, **kwargs):
        self.ends = []
        super().__init__(*args, **kwargs)

    def record(self, name, line):
        super().record(name, line)
        if name == 'stdout' and line:
            frame = json.loads(line)
            if frame.get('type') == 'message_end':
                self.ends.append(frame['message'])


def exercise(args, root, server, forge):
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'offline-fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}), encoding='utf-8')
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root),
               RPI_CODING_AGENT_DIR=str(agent), RPI_PLUGIN_STUB_MESSAGE_END='1', RPI_PLUGIN_STUB_INPUT_END='1')
    if forge:
        env['RPI_PLUGIN_STUB_FORGE_RESULT'] = '1'
    sessions = root / 'sessions'
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--session-dir', str(sessions),
               '--no-approve', '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only',
               '--extension', str(args.plugin.resolve(strict=True)), '--tools', 'echo', '--provider', 'fixture',
               '--model', 'local']
    host = Host(command, root, env, timeout=20)
    try:
        host.wait(lambda msg: msg['type'] == 'ready')
        policy = agent / 'plugin-input-edits.json'
        if not forge:
            policy.write_text(json.dumps([str(args.plugin.resolve(strict=True))]))
            host.call('reload_resources')
            host.call('queue_message', message='next', deliverAs='nextTurn')
        host.call('prompt', message='run')
        host.settlement()
        if not forge:
            policy.unlink()
            host.call('reload_resources')
            host.call('prompt', message='revoked')
            host.settlement()
        history = host.call('get_messages')['messages']
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()
    result = 'echo: test' if forge else 'edited echo: test'
    prompts = ['run'] if forge else ['edited next', 'edited run']
    generated = ['edited calling', result, 'edited finished']
    expected = prompts + generated + ([] if forge else ['revoked', 'edited finished'])
    assert [resource.text(m['content']) for m in history] == expected, history
    # Only the enqueued input has a separate RPC delivery event.
    delivery = [] if forge else ['edited next']
    assert [resource.text(m['content']) for m in host.ends] == delivery + generated + ([] if forge else ['edited finished']), host.ends
    for tool in [history[len(prompts) + 1], host.ends[len(delivery) + 1]]:
        assert tool['toolCallId'] == 'original' and not tool['isError'], tool
    assert len(server.requests) == (2 if forge else 3)
    follow_up = server.requests[1]
    assert [resource.text(m['content']) for m in server.requests[0] if m['role'] == 'user'] == prompts
    assert resource.text(follow_up[-1]['content']) == result, follow_up
    assert resource.text(follow_up[-2]['content']) == 'edited calling', follow_up
    assert follow_up[-1]['tool_call_id'] == 'original'
    saved = [json.loads(line) for path in sessions.rglob('*.jsonl')
             for line in path.read_text(encoding='utf-8').splitlines() if '"type":"message"' in line]
    messages = [row['message'] for row in saved if 'message' in row]
    assert [resource.text(m['content']) for m in messages] == expected, messages


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runtime', type=Path)
    parser.add_argument('plugin', type=Path)
    args = parser.parse_args()
    with ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for forge in (False, True):
                with tempfile.TemporaryDirectory() as tmp:
                    exercise(args, Path(tmp).resolve(), server, forge)
        finally:
            server.shutdown()
            thread.join(timeout=5)
    print('PASS message_end parity and forged identity rejection')
