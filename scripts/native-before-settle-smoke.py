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
        messages = request['messages']
        last = messages[-1]
        if last['role'] == 'user' and resource.text(last['content']) == 'allowed':
            delta = {'role': 'assistant', 'tool_calls': [{
                'index': 0, 'id': 'settle-echo', 'type': 'function',
                'function': {'name': 'echo', 'arguments': json.dumps({'text': 'once'})}}]}
            finish = 'tool_calls'
        else:
            continued = resource.text(last['content']) == 'continue with this context'
            content = 'second response' if continued else 'request continuation'
            delta, finish = {'role': 'assistant', 'content': content}, 'stop'
        frame = {'id': 'fixture', 'object': 'chat.completion.chunk', 'model': 'local',
                 'choices': [{'index': 0, 'delta': delta, 'finish_reason': finish}]}
        data = ('data: ' + json.dumps(frame) + '\n\ndata: [DONE]\n\n').encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def exercise(args, root, server, limited=False):
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'offline-fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}), encoding='utf-8')
    log = root / 'boundary.jsonl'
    calls = root / 'calls.log'
    policy = agent / 'plugin-before-settle.json'
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root),
               RPI_CODING_AGENT_DIR=str(agent), RPI_PLUGIN_STUB_BOUNDARY_LOG=str(log),
               RPI_PLUGIN_STUB_ECHO_LOG=str(calls))
    sessions = root / 'sessions'
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--session-dir', str(sessions),
               '--no-approve', '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only',
               '--extension', str(args.plugin.resolve(strict=True)), '--tools', 'echo', '--provider', 'fixture',
               '--model', 'local']
    plugin = str(args.plugin.resolve(strict=True))
    if limited:
        policy.write_text(json.dumps([plugin]), encoding='utf-8')
        env['RPI_MAX_TURNS_PER_RUN'] = '1'
    host = resource.Host(command, root, env, timeout=20)
    try:
        host.wait(lambda msg: msg['type'] == 'ready')
        if limited:
            host.call('prompt', message='budget check')
            host.settlement()
            assert len(server.requests) == 1 and not log.exists()
            host.call('stop')
            host.exit_ok()
            return
        host.call('prompt', message='no grant')
        host.settlement()
        assert len(server.requests) == 1 and not log.exists()
        for paths in [[plugin, plugin], [str(root / args.plugin.name)]]:
            policy.write_text(json.dumps(paths), encoding='utf-8')
            host.call('reload_resources')
            host.call('prompt', message='invalid grant')
            host.settlement()
            assert not log.exists()
        policy.write_text(json.dumps([plugin]), encoding='utf-8')
        host.call('reload_resources')
        host.call('prompt', message='allowed')
        host.settlement()
        assert len(server.requests) == 6, (server.requests, log.read_text() if log.exists() else None)
        continuation = server.requests[-1]
        assert resource.text(continuation[-1]['content']) == 'continue with this context'
        assert continuation[-1]['role'] == 'user'
        assert [m['tool_call_id'] for m in continuation if m['role'] == 'tool'] == ['settle-echo']
        assert 'fixture.state' not in str(continuation)
        first, second = [json.loads(line) for line in log.read_text().splitlines()]
        assert first == second and first['last'] == 'assistant' and first['outcome'] == 'completed'
        assert first['runId']
        policy.unlink()
        host.call('reload_resources')
        host.call('prompt', message='revoked')
        host.settlement()
        assert len(server.requests) == 7 and len(log.read_text().splitlines()) == 2
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()
    assert calls.read_text().splitlines() == ['echo']
    records = [json.loads(line) for path in sessions.rglob('*.jsonl')
               for line in path.read_text(encoding='utf-8').splitlines()]
    notes = [row for row in records if row.get('customType') == 'fixture.state']
    assert len(notes) == 1 and notes[0]['data'] == {'done': True}, notes
    messages = [row['message'] for row in records if row.get('type') == 'message']
    assert [resource.text(m['content']) for m in messages] == [
        'no grant', 'request continuation', 'invalid grant', 'request continuation',
        'invalid grant', 'request continuation', 'allowed', '', 'echo: once', 'request continuation',
        'continue with this context', 'second response', 'revoked', 'request continuation'], messages


def exercise_drafts(args, root, server, mode, policy):
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}))
    plugin = str(args.plugin.resolve(strict=True))
    basic = agent / 'plugin-before-settle.json'
    advanced = agent / 'plugin-context-drafts.json'
    if policy != 'advanced-only':
        basic.write_text(json.dumps([plugin]))
    if policy != 'basic-only':
        path = str(root / args.plugin.name) if policy == 'wrong-path' else plugin
        advanced.write_text(json.dumps([path]))
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root), RPI_CODING_AGENT_DIR=str(agent),
               RPI_PLUGIN_STUB_BOUNDARY_LOG=str(root / 'callbacks'), RPI_PLUGIN_STUB_CONTEXT_DRAFT=mode)
    sessions = root / 'sessions'
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--session-dir', str(sessions),
               '--no-approve', '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only',
               '--extension', plugin, '--tools', 'echo', '--provider', 'fixture', '--model', 'local']
    for resume in (False, True):
        if resume:
            basic.unlink(missing_ok=True)
            command.append('--continue')
        host = resource.Host(command, root, env, timeout=20)
        try:
            host.wait(lambda msg: msg['type'] == 'ready')
            if not resume and policy == 'revoked':
                advanced.unlink()
                host.call('reload_resources')
            host.call('prompt', message='next question' if resume else 'original question')
            host.settlement()
            host.call('get_state')
            host.call('stop')
            host.exit_ok()
        finally:
            host.close()
    first, second = server.requests
    log = root / 'callbacks'
    if policy == 'advanced-only':
        assert not log.exists()
    else:
        callback, = [json.loads(line) for line in log.read_text().splitlines()]
        assert callback['contextDrafts'] == (policy == 'both'), callback
    summary = mode in ('summary', 'keep')
    valid = policy == 'both' and (summary or mode in ('omit', 'replace'))
    assert 'original question' in str(first)
    assert 'next question' in str(second)
    assert ('original question' in str(second)) != valid, (mode, second)
    assert ('projected text' in str(second)) == (valid and mode == 'replace')
    assert ('A summary prepared by the fixture.' in str(second)) == (valid and summary)
    records = [json.loads(line) for path in sessions.rglob('*.jsonl')
               for line in path.read_text(encoding='utf-8').splitlines()]
    assert sum(r.get('customType') == 'fixture.prefix' for r in records) == int(valid)
    assert sum(r.get('customType') == 'rpi.context.edit.v1' for r in records) == int(valid and not summary)
    assert sum(r.get('type') == 'compaction' for r in records) == int(valid and summary)
    assert sum(r.get('message', {}).get('content') == 'original question' for r in records) == 1
    if valid and summary:
        saved, = [r for r in records if r.get('type') == 'compaction']
        assert len(saved['retainedTail']) == int(mode == 'keep'), saved
        assert ('request continuation' in str(second)) == (mode == 'keep'), second
    print('PASS context draft', mode, policy)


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
                exercise(args, Path(tmp).resolve(), server, limited=True)
            cases = [('replace', policy) for policy in ('basic-only', 'advanced-only', 'wrong-path', 'revoked')]
            cases.extend((mode, 'both') for mode in ('replace', 'omit', 'foreign', 'bad', 'summary', 'keep'))
            for mode, policy in cases:
                with tempfile.TemporaryDirectory() as tmp:
                    exercise_drafts(args, Path(tmp).resolve(), server, mode, policy)
        finally:
            server.shutdown()
            thread.join(timeout=5)
    print('PASS before-settle grants, bounded continuation, tool identity, saved order, budget and revocation')
