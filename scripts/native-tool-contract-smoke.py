"""Verify the native plugin-stub tool contract in an isolated CLI session."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import uuid

spec = importlib.util.spec_from_file_location('resource_smoke', Path(__file__).with_name('resource-smoke.py'))
resource = importlib.util.module_from_spec(spec)
spec.loader.exec_module(resource)


def exercise(runtime, plugin, root):
    (root / 'workspace').mkdir()
    agent = root / 'agent'
    agent.mkdir()
    provider = {'api': 'openai-completions', 'baseUrl': 'http://127.0.0.1:1/v1',
                'apiKey': 'offline-fixture', 'models': [{'id': 'local', 'name': 'local'}]}
    (agent / 'models.json').write_text(json.dumps({'providers': {'fixture': provider}}), encoding='utf-8')
    program = str(Path(sys.executable).resolve(strict=True))
    pending_log = root / 'pending-namespaces.log'
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root),
               RPI_CODING_AGENT_DIR=str(agent), RPI_PLUGIN_STUB_TOOL_CONTRACT='1',
               RPI_PLUGIN_STUB_LAZY_TOOLS='0', RPI_PLUGIN_STUB_PENDING_NAMESPACE='1',
               RPI_PLUGIN_STUB_PENDING_LOG=str(pending_log), RPI_PLUGIN_STUB_PROGRAM=program,
               RPI_TEST_PRIVATE='do-not-inherit')
    sessions = root / 'sessions'
    command = [str(runtime), '--mode', 'rpc', '--session-dir', str(sessions), '--no-context-files', '--no-approve',
               '--local-only', '--no-skills', '--no-prompt-templates', '--extension', str(plugin),
               '--tools', 'echo', '--provider', 'fixture', '--model', 'local']
    policy = agent / 'plugin-tool-outcomes.json'
    host = resource.Host(command, root, env, timeout=20)
    try:
        host.wait(lambda msg: msg['type'] == 'ready')
        assert 'mcp__pending' in pending_log.read_text()

        def probe(expected_error):
            entry, = host.call('list_session_tools', names=['echo'])['tools']
            assert entry['annotations'] == {'readOnlyHint': True, 'openWorldHint': False}
            assert entry['outputSchema']['required'] == ['echo']
            assert entry['namespace']['name'] == 'mcp__fixture'
            assert entry['namespace']['aliases'] == ['fixture']
            assert entry['reachesTools'] == ['echo']
            assert not any(key.startswith('x-rpi-') for key in entry['parameters'])
            def call(args):
                return host.call('call_session_tool', name='echo', callId=str(uuid.uuid4()),
                                 schemaId=entry['schemaId'], arguments=args)
            result = call({'legacyText': 'prepared'})
            assert result['text'] == 'echo: prepared' and result['isError'] is expected_error, result
            rejected = call({'legacyText': {'bad': True}})
            assert rejected['isError'] and not rejected['text'].startswith('echo: '), rejected

        probe(False)
        def invoke(**fields):
            entry, = host.call('list_session_tools', names=['echo'])['tools']
            result = host.call('call_session_tool', name='echo', callId=str(uuid.uuid4()),
                               schemaId=entry['schemaId'], arguments={'text': 'literal $x; \' "', **fields})
            assert not result['isError'] and not result['truncated'], result
            return result['text'].removeprefix('echo: ')

        def check_grants(enabled):
            data = json.loads(invoke(query=True))
            caps = data['capabilities']
            assert caps['execGranted'] is enabled and caps['appendUsageGranted'] is enabled, caps
            assert caps['provider']['model'] == 'local'
            assert 'compaction' in data['settings']
            for private in ['cliFlags', 'apiKey', 'baseUrl', 'headers', 'sessionDir', 'offline-fixture']:
                assert private not in json.dumps(data), private

        check_grants(False)
        assert invoke(exec={}) == 'exec refused 1'
        assert invoke(appendUsage='ok') == 'usage refused'
        exec_policy = agent / 'plugin-exec.json'
        usage_policy = agent / 'plugin-usage.json'
        grant = {'plugin': str(plugin), 'commands': [program]}
        exec_policy.write_text(json.dumps([grant, {'plugin': 'relative', 'commands': ['bad']}]))
        host.call('reload_resources')
        check_grants(False)
        assert invoke(exec={}) == 'exec refused 1'
        exec_policy.write_text(json.dumps([grant]))
        usage_policy.write_text(json.dumps([str(plugin)]))
        host.call('reload_resources')
        check_grants(True)
        result = json.loads(invoke(exec={'cwd': '.'}))
        assert result['stdout'].strip() == 'literal $x; \' " clean' and result['stderr'].strip() == 'err', result
        assert result['code'] == result['exitCode'] == 7 and not result['killed'], result
        assert invoke(exec={'cwd': '..'}) == 'exec refused 1'
        assert invoke(appendUsage='ok') == 'usage recorded'
        assert invoke(appendUsage='invalid') == 'usage refused'
        exec_policy.unlink()
        usage_policy.unlink()
        host.call('reload_resources')
        check_grants(False)
        assert invoke(exec={}) == 'exec refused 1'
        assert invoke(appendUsage='ok') == 'usage refused'
        policy.write_text(json.dumps([{'plugin': str(plugin), 'tool': 'echo', 'isError': True}]), encoding='utf-8')
        host.call('reload_resources')
        probe(True)
        policy.unlink()
        host.call('reload_resources')
        probe(False)
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()
    records = [json.loads(line) for path in sessions.rglob('*.jsonl')
               for line in path.read_text(encoding='utf-8').splitlines()
               if 'native smoke' in line and '"type":"usage"' in line]
    assert len(records) == 1 and '"cause": "adjustment"' in json.dumps(records[0]), records
    assert plugin.name in json.dumps(records[0])


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runtime', type=Path)
    parser.add_argument('plugin', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as temp:
        exercise(args.runtime.resolve(strict=True), args.plugin.resolve(strict=True), Path(temp).resolve())
    print('PASS contracts, isolated settings, argv, metering, invalid policy and revocation')
