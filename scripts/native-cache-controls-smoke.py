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
    def log_message(self, *args):
        pass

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


def native_registration(args, root, library=None):
    (root / 'workspace').mkdir()
    (root / 'agent').mkdir()
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root), RPI_CODING_AGENT_DIR=str(root / 'agent'),
               RPI_PLUGIN_STUB_LIVE_FIXTURE='1', RPI_OFFLINE='1')
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--no-session', '--no-approve',
               '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only', '--extension',
               str(args.plugin.resolve(strict=True)), '--tools', 'echo']
    if library:
        # Query registration only. Never send a prompt to the external provider.
        provider_id, model = 'deepseek', 'deepseek-v4-pro'
        env['DEEPSEEK_API_KEY'] = 'private-fixture'
        command.extend(['--extension', str(library.resolve(strict=True))])
    else:
        provider_id, model = 'stub-streaming-provider', 'local'
        provider = {'api': 'openai-completions', 'baseUrl': 'http://127.0.0.1:1/v1',
                    'apiKey': 'private-fixture', 'models': [{'id': model, 'name': model}]}
        (root / 'agent/models.json').write_text(json.dumps({'providers': {provider_id: provider}}))
    command.extend(['--provider', provider_id, '--model', model])
    host = resource.Host(command, root, env, timeout=20)
    try:
        host.wait(lambda frame: frame['type'] == 'ready')
        for index in range(2):
            if index:
                host.call('reload_resources')
            tool, = host.call('list_session_tools', names=['echo'])['tools']
            result = host.call('call_session_tool', name='echo', schemaId=tool['schemaId'], callId=str(uuid.uuid4()),
                               arguments={'text': 'config', 'liveFixture': 'cache_controls'})
            data = json.loads(result['text'].removeprefix('echo: '))
            provider = data['capabilities']['provider']
            assert provider['id'] == provider_id, provider
            registration = provider['nativeRegistration']
            if library:
                assert registration['streaming'] and registration['declaredModels'] > 0, registration
                assert 'DEEPSEEK_API_KEY' not in result['text']
            else:
                assert registration == {'streaming': True, 'declaredModels': 0, 'oauth': False}, registration
            assert not any(key in result['text'] for key in ('private-fixture', 'https://', 'apiKey', '127.0.0.1', 'headers', 'baseUrl', 'compat'))
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()
    print('PASS scoped native provider registration and reload', provider_id)


def exercise(args, server, root, api, retention, compat, expected):
    server.requests = []
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    suffix = '' if api == 'anthropic-messages' else '/v1'
    provider = {'api': api, 'baseUrl': f'http://127.0.0.1:{server.server_port}{suffix}',
                'apiKey': 'private-fixture', 'models': [{'id': 'local', 'name': 'local', 'compat': compat}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}))
    settings = {'retry': {'enabled': False}}
    if retention is not None:
        settings['cacheRetention'] = retention
    (agent / 'settings.json').write_text(json.dumps(settings))
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root), RPI_CODING_AGENT_DIR=str(agent),
               RPI_PLUGIN_STUB_LIVE_FIXTURE='1', RPI_PLUGIN_STUB_LAZY_TOOLS='0')
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--no-session', '--no-approve',
               '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only', '--extension',
               str(args.plugin.resolve(strict=True)), '--provider', 'fixture', '--model', 'local', '--tools', 'echo']
    host = resource.Host(command, root, env, timeout=20)
    try:
        host.wait(lambda frame: frame['type'] == 'ready')
        tool, = host.call('list_session_tools', names=['echo'])['tools']
        result = host.call('call_session_tool', name='echo', schemaId=tool['schemaId'], callId=str(uuid.uuid4()),
                           arguments={'text': 'config', 'liveFixture': 'cache_controls'})
        data = json.loads(result['text'].removeprefix('echo: '))
        effective = retention if retention in ('none', 'short', 'long') else 'short'
        assert data['settings']['cacheRetention'] == effective, data
        actions = data['capabilities']['runtimeActions']
        assert data['capabilities']['appendUsageGranted'] is False
        assert {39, 40, 41}.issubset(actions) and not {36, 37, 38, 42}.intersection(actions), actions
        caps = data['capabilities']['provider']
        assert caps['api'] == api and caps['supportedThinkingLevels'], caps
        assert caps['nativeRegistration'] is None, caps
        assert not any(key in result['text'] for key in ('private-fixture', '127.0.0.1', 'apiKey', 'headers', 'compat', 'baseUrl'))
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
    parser.add_argument('--provider', type=Path, help='also check the rpi-provider library offline')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        native_registration(args, Path(tmp).resolve())
    if args.provider:
        with tempfile.TemporaryDirectory() as tmp:
            native_registration(args, Path(tmp).resolve(), args.provider)
    chat, responses, anthropic = 'openai-completions', 'openai-responses', 'anthropic-messages'
    key = {'prompt_cache_key': True}
    long = dict(key, prompt_cache_retention='24h')
    cases = [(chat, None, {}, {}), (chat, 'invalid', {}, {}),
             (chat, 'short', {}, {}), (chat, 'none', {'promptCacheKeyMode': 'enabled'}, {}),
             (chat, 'short', {'promptCacheKeyMode': 'enabled'}, key),
             (chat, 'long', {'supportsLongCacheRetention': True}, long),
             (chat, 'long', {}, {}),
             (chat, 'long', {'supportsLongCacheRetention': True, 'promptCacheKeyMode': 'disabled'},
              {'prompt_cache_retention': '24h'}),
             (responses, 'short', {}, key), (responses, 'long', {}, long),
             (responses, 'none', {}, {}), (responses, 'short', {'promptCacheKeyMode': 'disabled'}, {}),
             (responses, 'long', {'supportsLongCacheRetention': False}, key),
             (responses, 'long', {'supportsExplicitPromptCacheMode': True}, dict(key, prompt_cache_options={'ttl': '30m'})),
             (responses, 'none', {'supportsExplicitPromptCacheMode': True}, {'prompt_cache_options': {'mode': 'explicit'}}),
             (anthropic, 'short', {}, {}), (anthropic, 'none', {}, {}), (anthropic, 'long', {}, {}),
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
