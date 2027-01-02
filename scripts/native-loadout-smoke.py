#!/usr/bin/env python3
"""Check request-only declaration edits against a real native plugin registration."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import threading
import uuid

spec = importlib.util.spec_from_file_location('resource_smoke', Path(__file__).with_name('resource-smoke.py'))
resource = importlib.util.module_from_spec(spec)
spec.loader.exec_module(resource)


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        self.connection.settimeout(5)
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.requests.append({t['function']['name']: t['function'] for t in request.get('tools', [])})
        self.server.prompts.append(resource.text(request['messages'][0]['content']))
        frame = {'id': 'fixture', 'object': 'chat.completion.chunk', 'model': 'local',
                 'choices': [{'index': 0, 'delta': {'role': 'assistant', 'content': 'done'}, 'finish_reason': 'stop'}]}
        data = ('data: ' + json.dumps(frame) + '\n\ndata: [DONE]\n\n').encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def exercise(args, root, server, invalid, sealed=False):
    server.requests, server.prompts = [], []
    (root / 'workspace').mkdir()
    (root / 'workspace/probe.txt').write_text('loadout sentinel', encoding='utf-8')
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}), encoding='utf-8')
    plugin = str(args.plugin.resolve(strict=True))
    policy = agent / 'plugin-loadout.json'
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root),
               RPI_CODING_AGENT_DIR=str(agent), RPI_PLUGIN_STUB_LOADOUT=str(root / 'callbacks'), RPI_PLUGIN_STUB_LAZY_TOOLS='0')
    if invalid:
        env['RPI_PLUGIN_STUB_BAD_LOADOUT'] = '1'
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--no-session', '--no-approve',
               '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only', '--extension', plugin,
               '--tools', 'echo,read', '--provider', 'fixture', '--model', 'local']
    grant = {'plugin': plugin, 'tool': 'echo'}
    if sealed:
        policy.write_text(json.dumps([grant]), encoding='utf-8')
        profile = root / 'resources.json'
        profile.write_text(json.dumps({'version': 1, 'extensions': [plugin],
                                       'tools': {'mode': 'only', 'names': ['read', 'echo']}}))
        command = [str(args.runtime.resolve()), '--mode', 'rpc', '--provider', 'fixture', '--model', 'local',
                   '--resource-config', str(profile), '--session-id', 'loadout-sealed']
    host = resource.Host(command, root, env, timeout=20)
    try:
        host.wait(lambda msg: msg['type'] == 'ready')
        log = root / 'callbacks'
        if sealed:
            host.call('prompt', message='sealed')
            host.settlement()
            assert not log.exists() and {'read', 'echo'} == set(server.requests[0])
            host.call('stop')
            host.exit_ok()
            return
        (agent / 'plugin-discovery.json').write_text(json.dumps([grant]), encoding='utf-8')
        cases = [[], [dict(grant, tool='read')], [dict(grant, plugin=str(root / 'other'))],
                 [dict(grant, plugin='relative')], [grant, grant], [grant], []]
        for grants in cases:
            if grants:
                policy.write_text(json.dumps(grants), encoding='utf-8')
            elif policy.exists():
                policy.unlink()
            if server.requests:
                host.call('reload_resources')
            if log.exists():
                log.unlink()
            host.call('prompt', message='check declarations')
            host.settlement()
            projected = server.requests[-1]
            authorized = grants == [grant]
            active = authorized and not invalid
            assert log.exists() == authorized, (grants, authorized)
            if authorized:
                event, = [json.loads(line) for line in log.read_text(encoding='utf-8').splitlines()]
                assert set(event) == {'kind', 'toolName', 'declared', 'registered', 'callable'}, event.keys()
                assert event['toolName'] == 'echo' and event['kind'] == 'prepare_loadout'
                assert {t['name'] for t in event['declared']} == {'read', 'echo'}
                assert {t['name'] for t in event['callable']} == {'read'}
                assert 'runtime echo declaration' not in str(event) and 'check declarations' not in str(event)
            assert server.prompts[-1] == server.prompts[0]
            assert 'runtime echo declaration' not in server.prompts[-1]
            assert ('read' not in projected) == active, projected
            assert (projected['echo']['description'] == 'runtime echo declaration') == active
            assert projected['echo']['parameters'] == server.requests[0]['echo']['parameters']
            loadout = host.call('get_available_tools')['loadout']
            assert {'read', 'echo'} <= set(loadout['declared']) & set(loadout['callable']), loadout
            if active:
                entry, = host.call('list_session_tools', names=['read'])['tools']
                result = host.call('call_session_tool', name='read', callId=str(uuid.uuid4()),
                                   schemaId=entry['schemaId'], arguments={'path': 'probe.txt'})
                assert not result['isError'] and 'loadout sentinel' in result['text'], result
        assert len(server.requests) == len(cases)
        policy.write_text(json.dumps([grant]), encoding='utf-8')
        host.call('reload_resources')
        host.call('set_active_tools', tools=['read'])
        host.call('prompt', message='disabled')
        host.settlement()
        assert not log.exists() and set(server.requests[-1]) == {'read'}
        assert all('runtime echo declaration' not in str(m) for m in host.call('get_messages')['messages'])
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()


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
                exercise(args, Path(tmp).resolve(), server, invalid=False, sealed=True)
            for invalid in (False, True):
                with tempfile.TemporaryDirectory() as tmp:
                    exercise(args, Path(tmp).resolve(), server, invalid)
        finally:
            server.shutdown()
            thread.join(timeout=5)
    print('PASS declaration projection, wrong tool, invalid patch, registry isolation and revocation')
