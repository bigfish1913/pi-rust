#!/usr/bin/env python3
"""Exercise explicitly granted settlement callbacks on a real native host."""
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
        content = 'second response' if len(self.server.requests) == 3 else 'request continuation'
        if getattr(self.server, 'repeat', False):
            content = f'request continuation {len(self.server.requests)}'
        delta, finish = {'role': 'assistant', 'content': content}, 'stop'
        frame = {'id': 'fixture', 'object': 'chat.completion.chunk', 'model': 'local',
                 'choices': [{'index': 0, 'delta': delta, 'finish_reason': finish}]}
        data = ('data: ' + json.dumps(frame) + '\n\ndata: [DONE]\n\n').encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def exercise(args, root, server, repeated=False):
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'offline-fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}), encoding='utf-8')
    log = root / 'boundary.jsonl'
    policy = agent / 'plugin-before-settle.json'
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root),
               RPI_CODING_AGENT_DIR=str(agent), RPI_PLUGIN_STUB_BOUNDARY_LOG=str(log))
    sessions = root / 'sessions'
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--session-dir', str(sessions),
               '--no-approve', '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only',
               '--extension', str(args.plugin.resolve(strict=True)), '--tools', 'echo', '--provider', 'fixture',
               '--model', 'local']
    host = resource.Host(command, root, env, timeout=20)
    try:
        host.wait(lambda msg: msg['type'] == 'ready')
        if repeated:
            server.repeat = True
            grant = agent / 'plugin-continuations.json'
            plugin = str(args.plugin.resolve(strict=True))
            def allow(path, limit):
                grant.write_text(json.dumps([{'plugin': path, 'maxContinuations': limit}]))
                host.call('reload_resources')
            def turn(message, count):
                before = len(server.requests)
                host.call('prompt', message=message)
                host.settlement()
                assert len(server.requests) == before + count, (message, len(server.requests), before)
                for index, request in enumerate(server.requests[before:]):
                    assert resource.text(request[-1]['content']) == (message if index == 0 else 'continue with this context')
                    if index:
                        assert resource.text(request[-2]['content']) == f'request continuation {before + index}'
            allow(plugin, 3)
            turn('no basic grant', 1)
            assert not log.exists()
            policy.write_text(json.dumps([plugin]))
            allow(str(root / 'other'), 3)
            turn('other library', 2)
            allow(plugin, 3)
            turn('three continuations', 4)
            grant.unlink()
            host.call('reload_resources')
            turn('back to one', 2)
            assert len(log.read_text().splitlines()) == 8
            host.call('stop')
            host.exit_ok()
            records = [json.loads(line) for path in sessions.rglob('*.jsonl')
                       for line in path.read_text(encoding='utf-8').splitlines()]
            replies = [resource.text(row['message']['content']) for row in records
                       if row.get('type') == 'message' and row['message']['role'] == 'assistant']
            assert replies == [f'request continuation {n}' for n in range(1, 10)], replies
            print('PASS repeated settlement limits, owner, revocation and persisted order')
            return
        host.call('prompt', message='no grant')
        host.settlement()
        assert len(server.requests) == 1 and not log.exists()
        policy.write_text(json.dumps([str(args.plugin.resolve(strict=True))]), encoding='utf-8')
        host.call('reload_resources')
        host.call('prompt', message='allowed')
        host.settlement()
        assert len(server.requests) == 3, (server.requests, log.read_text() if log.exists() else None)
        assert resource.text(server.requests[2][-1]['content']) == 'continue with this context'
        assert server.requests[2][-1]['role'] == 'user'
        first, second = [json.loads(line) for line in log.read_text().splitlines()]
        assert first == second and first['last'] == 'assistant' and first['outcome'] == 'completed'
        assert first['runId']
        policy.unlink()
        host.call('reload_resources')
        host.call('prompt', message='revoked')
        host.settlement()
        assert len(server.requests) == 4 and len(log.read_text().splitlines()) == 2
        host.call('stop')
        host.exit_ok()
    finally:
        server.repeat = False
        host.close()
    records = [json.loads(line) for path in sessions.rglob('*.jsonl')
               for line in path.read_text(encoding='utf-8').splitlines()]
    notes = [row for row in records if row.get('customType') == 'fixture.state']
    assert len(notes) == 1 and notes[0]['data'] == {'done': True}, notes
    messages = [row['message'] for row in records if row.get('type') == 'message']
    assert [resource.text(m['content']) for m in messages] == [
        'no grant', 'request continuation', 'allowed', 'request continuation',
        'continue with this context', 'second response', 'revoked', 'request continuation'], messages


def exercise_drafts(args, root, server, mode, granted):
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}))
    plugin = str(args.plugin.resolve(strict=True))
    (agent / 'plugin-before-settle.json').write_text(json.dumps([plugin]))
    if granted:
        (agent / 'plugin-context-drafts.json').write_text(json.dumps([plugin]))
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root), RPI_CODING_AGENT_DIR=str(agent),
               RPI_PLUGIN_STUB_BOUNDARY_LOG=str(root / 'callbacks'), RPI_PLUGIN_STUB_CONTEXT_DRAFT=mode)
    sessions = root / 'sessions'
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--session-dir', str(sessions),
               '--no-approve', '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only',
               '--extension', plugin, '--tools', 'echo', '--provider', 'fixture', '--model', 'local']
    for resume in (False, True):
        if resume:
            (agent / 'plugin-before-settle.json').unlink()
            command.append('--continue')
        host = resource.Host(command, root, env, timeout=20)
        try:
            host.wait(lambda msg: msg['type'] == 'ready')
            host.call('prompt', message='next question' if resume else 'original question')
            host.settlement()
            host.call('get_state')
            host.call('stop')
            host.exit_ok()
        finally:
            host.close()
    first, second = server.requests
    valid = granted and mode in ('omit', 'replace', 'summary')
    assert 'original question' in str(first)
    assert 'next question' in str(second)
    assert ('original question' in str(second)) != valid, (mode, second)
    assert ('projected text' in str(second)) == (valid and mode == 'replace')
    assert ('A summary prepared by the fixture.' in str(second)) == (valid and mode == 'summary')
    records = [json.loads(line) for path in sessions.rglob('*.jsonl')
               for line in path.read_text(encoding='utf-8').splitlines()]
    assert sum(r.get('customType') == 'fixture.prefix' for r in records) == int(valid)
    assert sum(r.get('customType') == 'rpi.context.edit.v1' for r in records) == int(valid and mode != 'summary')
    assert sum(r.get('type') == 'compaction' for r in records) == int(valid and mode == 'summary')
    assert sum(r.get('message', {}).get('content') == 'original question' for r in records) == 1
    print('PASS context draft', mode, granted)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runtime', type=Path)
    parser.add_argument('plugin', type=Path)
    args = parser.parse_args()
    with ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                exercise(args, Path(tmp).resolve(), server)
            with tempfile.TemporaryDirectory() as tmp:
                exercise(args, Path(tmp).resolve(), server, repeated=True)
            for mode, granted in [('replace', False), ('replace', True), ('omit', True),
                                  ('foreign', True), ('bad', True), ('summary', True)]:
                with tempfile.TemporaryDirectory() as tmp:
                    exercise_drafts(args, Path(tmp).resolve(), server, mode, granted)
        finally:
            server.shutdown()
            thread.join(timeout=5)
    print('PASS before-settle grant, continuation, saved order and reload revocation')
