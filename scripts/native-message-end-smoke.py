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


def exercise(args, root, server, mode):
    forge = mode == 'forge'
    inputs = mode in ('both', 'input')
    generated = mode in ('both', 'generated', 'forge')
    log = root / 'generated.log'
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'offline-fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}), encoding='utf-8')
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root),
               RPI_CODING_AGENT_DIR=str(agent), RPI_PLUGIN_STUB_GENERATED_LOG=str(log),
               RPI_PLUGIN_STUB_MESSAGE_END='1', RPI_PLUGIN_STUB_INPUT_END='1')
    if mode == 'observer':
        del env['RPI_PLUGIN_STUB_MESSAGE_END']
    if forge:
        env['RPI_PLUGIN_STUB_FORGE_RESULT'] = '1'
    sessions = root / 'sessions'
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--session-dir', str(sessions),
               '--no-approve', '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only',
               '--extension', str(args.plugin.resolve(strict=True)), '--tools', 'echo', '--provider', 'fixture',
               '--model', 'local']
    if mode == 'sealed':
        config = root / 'resources.json'
        config.write_text(json.dumps({'version': 1, 'extensions': [str(args.plugin.resolve())],
                                      'tools': {'mode': 'only', 'names': ['echo']}}))
        (agent / 'plugin-generated-edits.json').write_text(json.dumps([str(args.plugin.resolve())]))
        command = [str(args.runtime.resolve()), '--mode', 'rpc', '--provider', 'fixture', '--model', 'local',
                   '--resource-config', str(config), '--session-id', 'sealed', '--session-dir', str(sessions)]
    host = Host(command, root, env, timeout=20)
    try:
        host.wait(lambda msg: msg['type'] == 'ready')
        policy = agent / 'plugin-input-edits.json'
        output = agent / 'plugin-generated-edits.json'
        plugin = str(args.plugin.resolve(strict=True))
        if inputs:
            policy.write_text(json.dumps([plugin]))
        if generated or mode == 'observer':
            output.write_text(json.dumps([plugin]))
        elif mode == 'foreign':
            output.write_text(json.dumps([str(root / 'other')]))
        elif mode == 'duplicate':
            output.write_text(json.dumps([plugin, plugin]))
        elif mode == 'invalid':
            output.write_text(json.dumps([plugin, 'relative']))
        if mode not in ('none', 'sealed'):
            host.call('reload_resources')
        if inputs:
            host.call('queue_message', message='next', deliverAs='nextTurn')
        host.call('prompt', message='run')
        host.settlement()
        if generated:
            assert [json.loads(line) for line in log.read_text().splitlines()] == ['assistant', 'tool_result', 'assistant']
            output.unlink()
            host.call('reload_resources')
            host.call('prompt', message='revoked')
            host.settlement()
            assert len(log.read_text().splitlines()) == 3
        else:
            assert not log.exists(), mode
        if inputs:
            policy.unlink()
            host.call('reload_resources')
            host.call('prompt', message='input revoked')
            host.settlement()
        history = host.call('get_messages')['messages']
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()
    result = 'edited echo: test' if generated and not forge else 'echo: test'
    prompts = ['edited next', 'edited run'] if inputs else ['run']
    calling = 'edited calling' if generated else 'calling'
    replies = [calling, result, 'edited finished' if generated else 'finished']
    expected = prompts + replies
    if generated:
        expected += ['edited revoked' if inputs else 'revoked', 'finished']
    if inputs:
        expected += ['input revoked', 'finished']
    assert [resource.text(m['content']) for m in history] == expected, history
    delivery = ['edited next'] if inputs else []
    assert [resource.text(m['content']) for m in host.ends] == delivery + replies + ['finished'] * (inputs + generated), host.ends
    for tool in [history[len(prompts) + 1], host.ends[len(delivery) + 1]]:
        assert tool['toolCallId'] == 'original' and not tool['isError'], tool
    assert len(server.requests) == 2 + inputs + generated
    follow_up = server.requests[1]
    assert [resource.text(m['content']) for m in server.requests[0] if m['role'] == 'user'] == prompts
    assert resource.text(follow_up[-1]['content']) == result, follow_up
    assert resource.text(follow_up[-2]['content']) == calling, follow_up
    assert follow_up[-1]['tool_call_id'] == 'original'
    call, = follow_up[-2]['tool_calls']
    assert call['id'] == 'original' and call['function']['name'] == 'echo'
    assert json.loads(call['function']['arguments']) == {'text': 'test'}
    if generated:
        assert resource.text(server.requests[2][-2]['content']) == 'edited finished'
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
            for mode in ('none', 'foreign', 'invalid', 'duplicate', 'observer', 'sealed', 'input', 'generated', 'forge', 'both'):
                with tempfile.TemporaryDirectory() as tmp:
                    exercise(args, Path(tmp).resolve(), server, mode)
                    print("PASS message_end", mode)
        finally:
            server.shutdown()
            thread.join(timeout=5)
    print('PASS message_end parity, isolated grants, revocation and forged identity rejection')
