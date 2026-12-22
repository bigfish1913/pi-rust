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

spec = importlib.util.spec_from_file_location('resource_smoke', Path(__file__).with_name('resource-smoke.py'))
resource = importlib.util.module_from_spec(spec)
spec.loader.exec_module(resource)


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        self.connection.settimeout(5)
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.prompts.append(resource.text(request["messages"][0]["content"]))
        self.server.requests.append({t['function']['name']: t['function'] for t in request['tools']})
        frame = {'id': 'fixture', 'object': 'chat.completion.chunk', 'model': 'local',
                 'choices': [{'index': 0, 'delta': {'role': 'assistant', 'content': 'done'}, 'finish_reason': 'stop'}]}
        data = ('data: ' + json.dumps(frame) + '\n\ndata: [DONE]\n\n').encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def exercise(args, root, server, invalid, explicit=False):
    server.prompts = []
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}), encoding='utf-8')
    plugin = str(args.plugin.resolve(strict=True))
    policy = agent / 'plugin-loadout.json'
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root),
               RPI_CODING_AGENT_DIR=str(agent), RPI_PLUGIN_STUB_LOADOUT='1')
    if invalid:
        env['RPI_PLUGIN_STUB_BAD_LOADOUT'] = '1'
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--no-session', '--no-approve',
               '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only', '--extension', plugin,
               '--tools', 'echo,read', '--provider', 'fixture', '--model', 'local']
    command += ['--append-system-prompt', 'Preserve this user appendix.']
    if explicit:
        command += ['--system-prompt', 'Custom prompt with read and echo.']
    host = resource.Host(command, root, env, timeout=20)
    try:
        host.wait(lambda msg: msg['type'] == 'ready')
        for grant in [None, 'read', 'echo', None]:
            if grant:
                policy.write_text(json.dumps([{'plugin': plugin, 'tool': grant}]), encoding='utf-8')
            elif policy.exists():
                policy.unlink()
            if server.requests:
                host.call('reload_resources')
            host.call('prompt', message='check declarations')
            host.settlement()
            projected = server.requests[-1]
            prompt = server.prompts[-1]
            assert prompt.count('Preserve this user appendix.') == 1, prompt
            if explicit:
                assert 'Custom prompt with read and echo.' in prompt and 'Available tools:' not in prompt, prompt
            else:
                assert prompt.count('Use echo only when an echo is requested') == 1, prompt
                assert ('- read ' in prompt) == ('read' in projected), prompt
            active = grant == 'echo' and not invalid
            assert ('read' not in projected) == active, projected
            assert (projected['echo']['description'] == 'runtime echo declaration') == active
            assert projected['echo']['parameters'] == server.requests[0]['echo']['parameters']
            loadout = host.call('get_available_tools')['loadout']
            assert {'read', 'echo'} <= set(loadout['declared']) & set(loadout['callable']), loadout
        host.call('set_active_tools', tools=['read'])
        host.call('prompt', message='narrow the selection')
        host.settlement()
        assert 'echo' not in server.requests[-1]
        assert 'Echo the supplied text' not in server.prompts[-1]
        assert 'Use echo only when an echo is requested' not in server.prompts[-1]
        assert 'Preserve this user appendix.' in server.prompts[-1]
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
            for invalid, explicit in [(False, False), (True, False), (False, True)]:
                with tempfile.TemporaryDirectory() as tmp:
                    exercise(args, Path(tmp).resolve(), server, invalid, explicit)
        finally:
            server.shutdown()
            thread.join(timeout=5)
    print('PASS declaration projection, wrong tool, invalid patch, registry isolation and revocation')
