#!/usr/bin/env python3
"""Compare plugin-visible cache options to real requests sent to loopback API fixtures."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import argparse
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
        self.server.requests.append((self.path, json.loads(self.rfile.read(int(self.headers['Content-Length'])))))
        if self.path.endswith('/responses'):
            events = [{'type': 'response.created', 'response': {'id': 'response', 'model': 'local'}},
                      {'type': 'response.output_text.delta', 'output_index': 0, 'delta': 'ok'},
                      {'type': 'response.completed', 'response': {'id': 'response', 'status': 'completed', 'usage': {}}}]
        elif '/messages' in self.path:
            events = [{'type': 'message_start', 'message': {'id': 'm', 'role': 'assistant', 'model': 'local',
                       'content': [], 'usage': {'input_tokens': 1, 'output_tokens': 0}}},
                      {'type': 'content_block_start', 'index': 0, 'content_block': {'type': 'text', 'text': ''}},
                      {'type': 'content_block_delta', 'index': 0, 'delta': {'type': 'text_delta', 'text': 'ok'}},
                      {'type': 'content_block_stop', 'index': 0},
                      {'type': 'message_delta', 'delta': {'stop_reason': 'end_turn'}, 'usage': {'output_tokens': 1}},
                      {'type': 'message_stop'}]
        else:
            events = [{'id': 'f', 'object': 'chat.completion.chunk', 'model': 'local', 'choices': [
                {'index': 0, 'delta': {'role': 'assistant', 'content': 'ok'}, 'finish_reason': 'stop'}]}]
        data = ''.join(('event: ' + e['type'] + '\n' if 'type' in e else '') + 'data: ' + json.dumps(e) + '\n\n'
                       for e in events).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def native_registration(args, root):
    (root / 'workspace').mkdir()
    (root / 'agent').mkdir()
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root), RPI_CODING_AGENT_DIR=str(root / 'agent'),
               RPI_PLUGIN_STUB_TOOL_CONTRACT='1', DEEPSEEK_API_KEY='private-fixture', RPI_OFFLINE='1')
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--no-session', '--no-approve',
               '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only', '--extension',
               str(args.plugin.resolve(strict=True)), '--extension', str(args.provider.resolve(strict=True)),
               '--provider', 'deepseek', '--model', 'deepseek-v4-pro', '--tools', 'echo']
    host = resource.Host(command, root, env, timeout=20)
    try:
        host.wait(lambda frame: frame['type'] == 'ready')
        for index in range(2):
            if index:
                host.call('reload_resources')
            tool, = host.call('list_session_tools', names=['echo'])['tools']
            result = host.call('call_session_tool', name='echo', schemaId=tool['schemaId'], callId=str(uuid.uuid4()),
                               arguments={'text': 'config', 'query': True})
            data = json.loads(result['text'].removeprefix('echo: '))
            provider = data['capabilities']['provider']
            assert provider['id'] == 'deepseek', provider
            registration = provider['nativeRegistration']
            assert registration['streaming'] and registration['declaredModels'] > 0, registration
            assert not any(key in result['text'] for key in ('private-fixture', 'https://', 'apiKey', 'DEEPSEEK_API_KEY'))
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()
    print('PASS scoped native provider registration and reload')


def exercise(args, server, root, api, retention, compat, expected):
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    suffix = '' if api == 'anthropic-messages' else '/v1'
    provider = {'api': api, 'baseUrl': f'http://127.0.0.1:{server.server_port}{suffix}',
                'apiKey': 'private-fixture', 'models': [{'id': 'local', 'name': 'local', 'compat': compat}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}))
    (agent / 'settings.json').write_text(json.dumps({'cacheRetention': retention, 'retry': {'enabled': False}}))
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root), RPI_CODING_AGENT_DIR=str(agent),
               RPI_PLUGIN_STUB_TOOL_CONTRACT='1', RPI_PLUGIN_STUB_LAZY_TOOLS='0')
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--no-session', '--no-approve',
               '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only', '--extension',
               str(args.plugin.resolve(strict=True)), '--provider', 'fixture', '--model', 'local', '--tools', 'echo']
    host = resource.Host(command, root, env, timeout=20)
    try:
        host.wait(lambda frame: frame['type'] == 'ready')
        tool, = host.call('list_session_tools', names=['echo'])['tools']
        result = host.call('call_session_tool', name='echo', schemaId=tool['schemaId'], callId=str(uuid.uuid4()),
                           arguments={'text': 'config', 'query': True})
        data = json.loads(result['text'].removeprefix('echo: '))
        assert data['settings']['cacheRetention'] == retention
        caps = data['capabilities']['provider']
        assert caps['api'] == api and caps['supportedThinkingLevels'], caps
        assert 'private-fixture' not in result['text'] and '127.0.0.1' not in result['text']
        host.call('prompt', message='cache check')
        host.settlement()
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()
    (path, request), = server.requests
    assert path.split('?')[0] == {'anthropic-messages': '/v1/messages', 'openai-completions': '/v1/chat/completions',
                                 'openai-responses': '/v1/responses'}[api], path
    cache = {k: v for k, v in request.items() if k.startswith('prompt_cache_')}
    if api == 'anthropic-messages':
        assert ('cache_control' in json.dumps(request)) == (retention != 'none')
        assert ('"1h"' in json.dumps(request)) == (retention == 'long' and caps['cache']['longRetention'])
    if 'prompt_cache_key' in cache:
        assert 0 < len(cache['prompt_cache_key']) <= 64
        assert caps['cache']['promptCacheKey']
        cache['prompt_cache_key'] = True
    assert cache == expected, (api, retention, cache, expected)
    print('PASS', api, retention, compat)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runtime', type=Path)
    parser.add_argument('plugin', type=Path)
    parser.add_argument('--provider', type=Path, help='optional rpi-provider shared library')
    args = parser.parse_args()
    if args.provider:
        with tempfile.TemporaryDirectory() as tmp:
            native_registration(args, Path(tmp).resolve())
    chat, responses, anthropic = 'openai-completions', 'openai-responses', 'anthropic-messages'
    key = {'prompt_cache_key': True}
    long = dict(key, prompt_cache_retention='24h')
    cases = [(chat, 'short', {}, {}), (chat, 'none', {'promptCacheKeyMode': 'enabled'}, {}),
             (chat, 'short', {'promptCacheKeyMode': 'enabled'}, key),
             (chat, 'long', {'supportsLongCacheRetention': True}, long),
             (responses, 'short', {}, key), (responses, 'long', {}, long),
             (responses, 'none', {}, {}), (responses, 'short', {'promptCacheKeyMode': 'disabled'}, {}),
             (responses, 'long', {'supportsLongCacheRetention': False}, key),
             (responses, 'long', {'supportsExplicitPromptCacheMode': True}, dict(key, prompt_cache_options={'ttl': '30m'})),
             (responses, 'none', {'supportsExplicitPromptCacheMode': True}, {'prompt_cache_options': {'mode': 'explicit'}}),
             (anthropic, 'none', {}, {}), (anthropic, 'long', {}, {}),
             (anthropic, 'long', {'supportsLongCacheRetention': False}, {})]
    with ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for case in cases:
                with tempfile.TemporaryDirectory() as tmp:
                    exercise(args, server, Path(tmp).resolve(), *case)
        finally:
            server.shutdown()
            thread.join(timeout=5)
