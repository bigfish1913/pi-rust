#!/usr/bin/env python3
"""Check registration-bound RPC display hints with real static and live tools."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import argparse
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import threading
import time
import uuid

spec = importlib.util.spec_from_file_location('resource_smoke', Path(__file__).with_name('resource-smoke.py'))
resource = importlib.util.module_from_spec(spec)
spec.loader.exec_module(resource)


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        self.server.requests.append(request)
        name, self.server.tool = self.server.tool, None
        if name:
            delta = {'role': 'assistant', 'tool_calls': [{'index': 0, 'id': 'same-call', 'type': 'function',
                     'function': {'name': name, 'arguments': json.dumps(self.server.arguments)}}]}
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


class Host(resource.Host):
    def __init__(self, *args, **kwargs):
        self.events = []
        super().__init__(*args, **kwargs)

    def record(self, name, line):
        super().record(name, line)
        if name == 'stdout' and line:
            frame = json.loads(line)
            if frame['type'].startswith('tool_execution_'):
                self.events.append(frame)


def exercise(root, args, server, correlated):
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'offline-fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}))
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root), RPI_CODING_AGENT_DIR=str(agent),
               RPI_PLUGIN_STUB_TOOL_CONTRACT='1', RPI_PLUGIN_STUB_BLOCKS='1', RPI_PLUGIN_STUB_LAZY_TOOLS='0', RPI_PLUGIN_STUB_LIVE_FIXTURE='1')
    if correlated:
        env['RPI_RPC_EXECUTION_LIFECYCLE'] = 'correlated-v1'
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--no-session', '--no-approve',
               '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only', '--extension',
               str(args.plugin.resolve(strict=True)), '--provider', 'fixture', '--model', 'local']
    host = Host(command, root, env, timeout=20)

    def publish(op):
        tool, = host.call('list_session_tools', names=['echo'])['tools']
        value = host.call('call_session_tool', name='echo', schemaId=tool['schemaId'], callId=str(uuid.uuid4()),
                          arguments={'text': op, 'liveFixture': op})
        assert not value['isError'], value
        deadline = time.monotonic() + 5
        while 'live_echo' not in host.call('get_available_tools')['effectiveActiveTools']:
            assert time.monotonic() < deadline, op
            time.sleep(.03)

    def run(name, title, *, retire=False, invalid=False):
        server.tool = name
        server.arguments = {'text': 'check'}
        if retire:
            server.arguments['liveFixture'] = 'unregister'
        if invalid:
            server.arguments['text'] = {'unexpected': 1}
        host.events.clear()
        host.call('prompt', message='render ' + name)
        host.settlement()
        first, last = host.events[0], host.events[-1]
        assert first['type'] == 'tool_execution_start' and last['type'] == 'tool_execution_end'
        for frame in host.events:
            assert frame['toolCallId'] == 'same-call' and frame['toolName'] == name, frame
            for key in ('executionId', 'runId', 'requestId', 'lane'):
                assert (key in frame) == correlated, frame
                if correlated:
                    assert frame[key] == first[key], frame
        if invalid:
            assert last['isError'] is True and 'echo: check' not in str(last['result']['content']), last
            assert first['toolPresentation']['fields'] == [], first
            return
        assert 'echo: check' in str(last['result']['content']), last
        assert first['toolName'] == last['toolName'] == name and last['isError'] is False
        if title:
            assert first['toolPresentation']['label'] == title + ' input', first
            assert first['toolPresentation']['fields'] == [{'name': 'text', 'value': 'check'}]
            if retire:
                assert not any('toolPresentation' in frame for frame in host.events[1:]), host.events
                return
            assert last['toolPresentation']['label'] == title + ' reply', last
            if name == 'echo':
                partials = [event for event in host.events if event['type'] == 'tool_execution_update']
                assert any({'type': 'progress', 'value': 10} in frame.get('toolPresentation', {}).get('blocks', [])
                           for frame in partials), partials
                assert last['result']['details']['files'][0]['other'] == 'not displayed', last
                blocks = last['toolPresentation']['blocks']
                assert [b['type'] for b in blocks] == ['badge', 'progress', 'table', 'list', 'text']
                assert blocks[1]['value'] == 75 and blocks[2]['rows'] == [['a.rs', '17']]
                assert 'not displayed' not in str(blocks)
        else:
            assert not any('toolPresentation' in frame for frame in host.events)

    try:
        host.wait(lambda frame: frame['type'] == 'ready')
        run('echo', 'Echo')
        run('echo', 'Echo', invalid=True)
        publish('batch')
        run('live_echo', 'Dynamic')
        run('live_echo', 'Dynamic', retire=True)
        deadline = time.monotonic() + 5
        while 'live_echo' in host.call('get_available_tools')['loadout']['registered']:
            assert time.monotonic() < deadline
            time.sleep(.03)
        publish('register')
        run('live_echo', None)
        host.call('reload_resources')
        run('echo', 'Echo')
        for source in (server.requests, host.call('get_messages')):
            assert not any(key in json.dumps(source) for key in ('x-rpi-renderer', 'toolPresentation', 'Dynamic reply'))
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
            for correlated in (False, True):
                with tempfile.TemporaryDirectory() as tmp:
                    exercise(Path(tmp).resolve(), args, server, correlated)
        finally:
            server.shutdown()
            thread.join(timeout=5)
    print('PASS static and live tool presentation, name replacement, reload and provider isolation')
