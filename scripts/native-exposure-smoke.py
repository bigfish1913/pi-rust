#!/usr/bin/env python3
"""Verify native exposure at actual provider, plugin driver and Session Tool boundaries."""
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
        if self.server.plan:
            name, args = self.server.plan.pop(0)
            delta = {'role': 'assistant', 'tool_calls': [{'index': 0, 'id': str(uuid.uuid4()), 'type': 'function',
                     'function': {'name': name, 'arguments': json.dumps(args)}}]}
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


def exercise(args, server, root, exposure, live, selection=None, explicit=False):
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': f'http://127.0.0.1:{server.server_port}/v1',
                'apiKey': 'fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}))
    log = root / 'executions'
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root), RPI_CODING_AGENT_DIR=str(agent),
               RPI_PLUGIN_STUB_ECHO_LOG=str(log), RPI_PLUGIN_STUB_LAZY_TOOLS='0')
    if live:
        env.update(RPI_PLUGIN_STUB_LIVE_FIXTURE='1', RPI_PLUGIN_STUB_LIVE_EXPOSURE=exposure)
    else:
        env.update(RPI_PLUGIN_STUB_STATIC_EXPOSURE=exposure, RPI_PLUGIN_STUB_LIVE_FIXTURE='1')
    name = 'live_echo' if live else 'echo'
    command = [str(args.runtime.resolve(strict=True)), '--mode', 'rpc', '--no-session', '--no-approve',
               '--no-context-files', '--no-skills', '--no-prompt-templates', '--local-only', '--extension',
               str(args.plugin.resolve(strict=True)), '--provider', 'fixture', '--model', 'local']
    if selection:
        if not live:
            env['RPI_PLUGIN_STUB_DORMANT'] = '1'
        else:
            name = 'live_peer'
        if selection == 'explicit':
            command += ['--tools', 'echo,read' + (',live_peer' if live else '')]
        if selection in ('settings', 'excluded'):
            (agent / 'settings.json').write_text(json.dumps({'defaultTools': ['read', name]}))
        if selection == 'excluded':
            command += ['--exclude-tools', name]
    exact = selection and selection.startswith('exact-')
    if exact:
        # Exact resources take precedence over ordinary saved user defaults.
        (agent / 'settings.json').write_text(json.dumps({'defaultTools': ['echo']}))
        policy = {'mode': selection.removeprefix('exact-')}
        if policy['mode'] == 'only':
            policy['names'] = ['echo']
        config = root / 'resources.json'
        config.write_text(json.dumps({'version': 1, 'extensions': [str(args.plugin.resolve())], 'tools': policy}))
        command = [str(args.runtime.resolve()), '--mode', 'rpc', '--provider', 'fixture', '--model', 'local',
                   '--resource-config', str(config), '--session-id', 'activation']
    elif args.codemode:
        command += ['--extension', str(args.codemode.resolve(strict=True))]
    if explicit:
        command += ['--system-prompt', 'Custom system prompt.']
    if selection == 'dormant' and not live:
        # Only this disposable fixture loads a project instruction file.
        command[command.index('--no-approve')] = '--approve'
        command.remove('--no-context-files')
        command.remove('--no-skills')
        (root / 'workspace' / 'AGENTS.md').write_text('Context sentinel.')
        skill = agent / 'skills' / 'visible-skill'
        skill.mkdir(parents=True)
        (skill / 'SKILL.md').write_text('---\nname: visible-skill\ndescription: Skill sentinel\n---\nbody')
        command += ['--append-system-prompt', 'Appendix sentinel.']
    host = resource.Host(command, root, env, timeout=20)

    def run(*plan):
        server.requests, server.plan = [], list(plan)
        host.call('prompt', message='verify exposure')
        host.settlement()
        assert len(server.requests) == len(plan) + 1
        for request in server.requests:
            definitions = json.dumps(request.get('tools', []))
            for field in ('x-rpi-execution-mode', 'executionMode', 'promptSnippet', 'promptGuidelines',
                          'x-rpi-reaches-tools', 'reachesTools'):
                assert field not in definitions, field
            names = {tool['function']['name'] for tool in request.get('tools', [])}
            prompt = resource.text(request['messages'][0]['content'])
            if selection == 'dormant' and not live:
                assert prompt.count('Context sentinel.') == 1, prompt
                assert prompt.count('Appendix sentinel.') == 1, prompt
                assert ('<name>visible-skill</name>' in prompt) == ('read' in names), prompt
            if explicit:
                assert prompt.startswith('Custom system prompt.'), prompt
                for generated in ('Available tools:', 'Echo the supplied text', 'Use echo only when an echo is requested'):
                    assert generated not in prompt, prompt
                continue
            for tool_name, snippet, rule in (
                ('echo', 'Echo the supplied text', 'Use echo only when an echo is requested'),
                ('live_echo', 'Echo a live value', 'Use live echo carefully'),
            ):
                for hint in (snippet, rule):
                    assert prompt.count(hint) == int(tool_name in names), (selection, exposure, names, hint, prompt)
            assert ('- read ' in prompt) == ('read' in names), (names, prompt)
        return [{t['function']['name'] for t in r.get('tools', [])} for r in server.requests]

    try:
        host.wait(lambda frame: frame['type'] == 'ready')
        if live:
            tool, = host.call('list_session_tools', names=['echo'])['tools']
            host.call('call_session_tool', name='echo', schemaId=tool['schemaId'], callId=str(uuid.uuid4()),
                      arguments={'text': 'register', 'liveFixture': 'batch'})
            deadline = time.monotonic() + 5
            while not any(t.startswith('live_') for t in host.call('get_available_tools')['loadout']['registered']):
                assert time.monotonic() < deadline, exposure
                time.sleep(.05)
            log.unlink()
        state = host.call('get_available_tools', includeMetadata=True, includeSchemas=True)
        if selection:
            def verify(enabled):
                state = host.call('get_available_tools', includeMetadata=True, includeSchemas=True)
                assert (name in state['loadout']['registered']) == (selection != 'excluded'), state
                if selection != 'excluded':
                    item, = [t for t in state['catalog'] if t['name'] == name]
                    assert item['defaultActive'] is False, item
                    assert 'x-rpi-default-active' not in item['parameters']
                for view in ('declared', 'callable'):
                    assert (name in state['loadout'][view]) == enabled, state
                assert bool(host.call('list_session_tools', names=[name])['tools']) == enabled
                initial, _ = run((name, {'text': 'opt-in'}))
                assert (name in initial) == enabled, (selection, initial)
                assert log.exists() == enabled, (name, selection, server.requests[-1]['messages'][-1])
                if log.exists():
                    log.unlink()
            if exact:
                assert state['toolsEditable'] is False
                host.send({'type': 'set_active_tools', 'id': 'sealed', 'tools': [name],
                           'expectedToolRevision': state['toolRevision']})
                assert not host.wait(lambda frame: frame.get('id') == 'sealed')['success']
            verify(selection in ('explicit', 'settings', 'exact-only'))
            if selection == 'dormant':
                revision = host.call('get_available_tools')['toolRevision']
                host.call('set_active_tools', tools=[name], expectedToolRevision=revision)
                current = host.call('get_available_tools')
                assert current['toolRevision'] != revision and not current['followsRegistry']
                for index, invalid in enumerate((revision, None, 42)):
                    ident = f'stale-{index}'
                    host.send({'type': 'set_active_tools', 'id': ident, 'tools': [],
                               'expectedToolRevision': invalid})
                    assert not host.wait(lambda frame: frame.get('id') == ident)['success']
                    assert host.call('get_available_tools')['toolRevision'] == current['toolRevision']
                verify(True)
                if not live:
                    host.call('reload_resources')
                    assert host.call('get_available_tools')['toolRevision'] != current['toolRevision']
                    verify(True)
                host.call('set_active_tools', tools=[])
                verify(False)
            host.call('stop')
            host.exit_ok()
            print('PASS defaultActive', name, selection, 'explicit prompt' if explicit else 'generated prompt')
            return
        assert (name in state['selectableTools']) == (exposure != 'hidden')
        assert name in state['loadout']['registered']
        assert (name in state['loadout']['callable']) == (exposure in ('direct', 'codemode', 'deferred'))
        entry, = [t for t in state['catalog'] if t['name'] == name]
        assert entry['exposure'] == exposure and 'instructions' not in entry.get('namespace', {})
        assert entry['executionMode'] == 'sequential' and 'x-rpi-execution-mode' not in entry['parameters']
        assert entry['promptSnippet'] == ('Echo a live value' if live else 'Echo the supplied text')
        assert entry['promptGuidelines'] == (['Use live echo carefully'] if live else ['Use echo only when an echo is requested'])
        assert (name in state['effectiveActiveTools']) == (exposure != 'hidden'), state
        assert (name in state['loadout']['declared']) == (exposure in ('direct', 'model-only'))
        assert bool(host.call('list_session_tools', names=[name])['tools']) == (exposure == 'direct')
        if exposure == 'hidden':
            host.send({'type': 'set_active_tools', 'id': 'hidden', 'tools': [name]})
            assert not host.wait(lambda frame: frame.get('id') == 'hidden')['success']
            assert host.call('get_available_tools')['effectiveActiveTools'] == state['effectiveActiveTools']
        target = (name, {'text': 'one'})
        initial, _ = run(target)
        declared = exposure in ('direct', 'model-only')
        assert (name in initial) == declared, (name, exposure, initial)
        assert 'x-rpi-exposure' not in json.dumps(server.requests[0].get('tools', []))
        assert 'Fixture usage notes' not in json.dumps(server.requests[0])
        assert log.exists() == declared, (exposure, server.requests[-1]['messages'][-1])
        if exposure == 'direct':
            # The same normally active builtin is permitted by the static
            # registration and excluded by the live batch's explicit empty set.
            expected = [] if live else ['read']
            assert 'read' in initial and entry['reachesTools'] == expected, entry
            assert 'x-rpi-reaches-tools' not in entry['parameters']
            (root / 'workspace/probe.txt').write_text('nested read sentinel')
            run((name, {'text': 'probe', 'liveFixture': 'probe_reach'}))
            body = resource.text(server.requests[-1]['messages'][-1]['content'])
            probe = json.loads(body.removeprefix('echo: '))
            assert probe['names'] == expected and [t['name'] for t in probe['tools']] == expected, probe
            assert probe['started'] == (not live), probe
            if not live:
                assert probe['reply']['isError'] is False and 'nested read sentinel' in str(probe['reply']), probe
        if exposure == 'deferred':
            search = {'query': name, 'limit': 1}
            if not live:
                _, after = run(('tool_search', dict(search, namespace='foreign')))
                assert name not in after
                search.update(namespace='sample', query='text')
            before, after, _ = run(('tool_search', search), target)
            assert 'tool_search' in before and name not in before and name in after
            assert log.read_text().splitlines() == ['echo']
        if args.codemode:
            run(('codemode', {'action': 'list', 'limit': 128}))
            listed = json.loads(server.requests[-1]['messages'][-1]['content'])['tools']
            assert not any(t['name'] == 'tool_search' for t in listed)
            allowed = exposure in ('direct', 'codemode')
            assert any(t['name'] == name for t in listed) == allowed
            assert 'Fixture usage notes' not in json.dumps(listed)
            if allowed and not live:
                run(('codemode', {'code': "return tools.describeNamespace('sample').instructions"}))
                result = json.loads(server.requests[-1]['messages'][-1]['content'])
                assert result['result'] == 'Fixture usage notes', result
            prior = log.read_bytes() if log.exists() else b''
            run(('codemode', {'code': f"const r = await tools.call('{name}', {{text:'nested'}}); return r.content[0].text"}))
            result = json.loads(server.requests[-1]['messages'][-1]['content'])
            assert result['status'] == ('completed' if allowed else 'error'), result
            current = log.read_bytes() if log.exists() else b''
            assert current == prior + (b'echo\n' if allowed else b''), (exposure, result)
        if live:
            # Ask the host from inside a normal native tool, without CodeMode privileges.
            run(('echo', {'text': 'catalog', 'liveFixture': 'list_guidelines'}))
            result = server.requests[-1]['messages'][-1]['content']
            assert result.startswith('echo: '), result
            assert json.loads(result[6:]) == (['Use live echo carefully'] if exposure == 'direct' else None), result
        if exposure == 'deferred':
            host.call('set_active_tools', tools=['tool_search'])
            state = host.call('get_available_tools')
            assert 'tool_search' not in state['loadout']['declared']
            assert name in state['loadout']['callable']
            initial, = run()
            assert 'tool_search' not in initial and name not in initial
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()
    print('PASS', 'live' if live else 'static', exposure)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runtime', type=Path)
    parser.add_argument('plugin', type=Path)
    parser.add_argument('--codemode', type=Path)
    args = parser.parse_args()
    with ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                exercise(args, server, Path(tmp).resolve(), 'direct', False, 'dormant', explicit=True)
            for selection in ('exact-default', 'exact-only', 'exact-none'):
                with tempfile.TemporaryDirectory() as tmp:
                    exercise(args, server, Path(tmp).resolve(), 'direct', False, selection)
            for live in (False, True):
                for selection in ('dormant', 'explicit', 'settings', 'excluded'):
                    with tempfile.TemporaryDirectory() as tmp:
                        exercise(args, server, Path(tmp).resolve(), 'direct', live, selection)
                for exposure in ('model-only', 'hidden', 'direct', 'deferred', 'codemode'):
                    with tempfile.TemporaryDirectory() as tmp:
                        exercise(args, server, Path(tmp).resolve(), exposure, live)
        finally:
            server.shutdown()
            thread.join(timeout=5)
