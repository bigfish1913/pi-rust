#!/usr/bin/env python3
"""Exercise prepared input hints with an actual MCP adapter and native tool program."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import argparse
import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import time

spec = importlib.util.spec_from_file_location('resource_smoke', Path(__file__).with_name('resource-smoke.py'))
resource = importlib.util.module_from_spec(spec)
spec.loader.exec_module(resource)


def mcp(root):
    for line in sys.stdin:
        request = json.loads(line)
        if 'id' not in request:
            continue
        if request['method'] == 'initialize':
            (root / 'connecting').touch()
            while not (root / 'release').exists() and not (root / 'called').exists():
                time.sleep(.02)
            result = {'protocolVersion': '2025-06-18', 'capabilities': {'tools': {}},
                      'serverInfo': {'name': 'fixture', 'version': '1'}}
        elif request['method'] == 'tools/list':
            result = {'tools': [{'name': name, 'inputSchema': {'type': 'object'}, 'description': name}
                                for name in ('echo', 'outside')]}
        elif request['method'] == 'tools/call' and request['params']['name'] == 'echo':
            with (root / 'executions').open('a') as log:
                log.write('echo\n')
            result = {'content': [{'type': 'text', 'text': 'ok'}]}
        else:
            (root / 'unexpected').touch()
            return
        print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.requests.append(request)
        if len(self.server.requests) == 1:
            delta = {'role': 'assistant', 'tool_calls': [{'index': 0, 'id': 'outer', 'type': 'function',
                     'function': {'name': 'echo', 'arguments': json.dumps({'text': self.server.text})}}]}
            reason = 'tool_calls'
        else:
            delta, reason = {'role': 'assistant', 'content': 'done'}, 'stop'
        frame = {'id': 'fixture', 'object': 'chat.completion.chunk', 'model': 'local',
                 'choices': [{'index': 0, 'delta': delta, 'finish_reason': reason}]}
        data = ('data: ' + json.dumps(frame) + '\n\ndata: [DONE]\n\n').encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def exercise(root, args, server, text, granted, expected, explicit=False):
    server.text, server.requests = text, []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}))
    target = {'command': sys.executable, 'args': ['-B', str(Path(__file__).resolve()), '--mcp', str(root)],
              'exposure': 'direct', 'autoDiscover': True}
    (agent / 'mcp.json').write_text(json.dumps({'mcpServers': {'demo': target}}))
    plugin = str(args.plugin.resolve(strict=True))
    if granted:
        (agent / 'plugin-discovery.json').write_text(json.dumps([{'plugin': plugin, 'tool': granted}]))
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root), RPI_CODING_AGENT_DIR=str(agent),
               RPI_PLUGIN_STUB_HINTS=str(root / ('called' if expected else 'callback')), RPI_PLUGIN_STUB_LAZY_TOOLS='0')
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--no-session', '--no-approve',
               '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only', '--extension', plugin,
               '--extension', str(args.adapter.resolve(strict=True)), '--provider', 'fixture', '--model', 'local']
    host = resource.Host(command, root, env, timeout=15)
    try:
        host.wait(lambda frame: frame['type'] == 'ready')
        deadline = time.monotonic() + 12
        while not (root / 'connecting').exists():
            assert time.monotonic() < deadline
            time.sleep(.04)
        if explicit:
            host.call('set_active_tools', tools=['echo'])
        started = time.monotonic()
        host.call('prompt', message='inspect effective catalog')
        host.settlement()
        if not expected:
            assert time.monotonic() - started < 4, 'unrelated input waited for a connection'
        first, second = server.requests
        assert 'mcp__demo__echo' not in str(first['tools'])
        result = json.loads(second['messages'][-1]['content'].removeprefix('echo: '))
        assert result == {'rc': 0, 'names': ['mcp__demo__echo'] if expected else [], 'pending': False, 'outsideDenied': True}, result
        assert (root / ('called' if expected else 'callback')).exists() == (granted == 'echo' and not explicit)
        executions = root / 'executions'
        assert (executions.read_text() if executions.exists() else '') == ('echo\n' if text == 'call' else '')
        assert not (root / 'unexpected').exists()
        (root / 'release').touch()
        if text == 'none':
            # Same library and name, but the new registration has no grant.
            (agent / 'plugin-discovery.json').unlink()
            (root / 'callback').unlink()
            host.call('reload_resources')
            server.requests = []
            host.call('prompt', message='verify discovery was revoked')
            host.settlement()
            assert len(server.requests) == 2
            assert not (root / 'callback').exists()
        host.call('stop')
        host.exit_ok()
    finally:
        (root / 'release').touch()
        host.close()
    print('PASS input hints', text, granted, expected, explicit)


if __name__ == '__main__':
    if sys.argv[1:2] == ['--mcp']:
        mcp(Path(sys.argv[2]))
        raise SystemExit
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ['runtime', 'plugin', 'adapter']:
        parser.add_argument(key, type=Path)
    args = parser.parse_args()
    with ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for case in [('all', None, False), ('all', 'other', False), ('all', 'echo', False, True),
                         ('none', 'echo', False), ('foreign', 'echo', False), ('democracy', 'echo', False),
                         ('demo', 'echo', True), ('mcp__demo__echo', 'echo', True), ('all', 'echo', True),
                         ('call', 'echo', True)]:
                with tempfile.TemporaryDirectory() as tmp:
                    exercise(Path(tmp).resolve(), args, server, *case)
        finally:
            server.shutdown()
            thread.join(timeout=5)
