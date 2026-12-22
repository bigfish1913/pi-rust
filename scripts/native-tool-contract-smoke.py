"""Verify the native plugin-stub tool contract in an isolated CLI session."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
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
    pending_log = root / 'pending-namespaces.log'
    env = dict(PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root),
               RPI_CODING_AGENT_DIR=str(agent), RPI_PLUGIN_STUB_TOOL_CONTRACT='1',
               RPI_PLUGIN_STUB_LAZY_TOOLS='0', RPI_PLUGIN_STUB_PENDING_NAMESPACE='1',
               RPI_PLUGIN_STUB_PENDING_LOG=str(pending_log))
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
            usage_result = call({'text': 'prepared', 'appendUsage': True})
            assert 'usage recorded' in usage_result['text'], usage_result
            rejected = call({'legacyText': {'bad': True}})
            assert rejected['isError'] and not rejected['text'].startswith('echo: '), rejected

        probe(False)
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
    usage_records = [line for path in sessions.rglob('*.jsonl') for line in path.read_text().splitlines()
                     if '"type":"usage"' in line and '"kind":"plugin"' in line]
    assert usage_records, 'plugin usage record was not persisted'


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runtime', type=Path)
    parser.add_argument('plugin', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as temp:
        exercise(args.runtime.resolve(strict=True), args.plugin.resolve(strict=True), Path(temp).resolve())
    print('PASS native annotations, preparation, revalidation, outcome grant and revocation')
