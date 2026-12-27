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
    pending_log = root / 'pending.jsonl'
    env = dict(RPI_PLUGIN_STUB_PENDING_LOG=str(pending_log), PATH=os.environ['PATH'], HOME=str(root), TMPDIR=str(root),
               RPI_CODING_AGENT_DIR=str(agent), RPI_PLUGIN_STUB_TOOL_CONTRACT='1',
               RPI_PLUGIN_STUB_LAZY_TOOLS='0')
    command = [str(runtime), '--mode', 'rpc', '--no-session', '--no-context-files', '--no-approve',
               '--local-only', '--no-skills', '--no-prompt-templates', '--extension', str(plugin),
               '--tools', 'echo', '--provider', 'fixture', '--model', 'local']
    policy = agent / 'plugin-tool-outcomes.json'
    host = resource.Host(command, root, env, timeout=20)
    try:
        host.wait(lambda msg: msg['type'] == 'ready')

        def probe(expected_error):
            entry, = host.call('list_session_tools', names=['echo'])['tools']
            assert entry['annotations'] == {'readOnlyHint': True, 'openWorldHint': False}
            assert entry['outputSchema']['required'] == ['echo']
            assert entry['namespace']['name'] == 'mcp__fixture'
            assert entry['namespace']['aliases'] == ['fixture']
            assert entry['reachesTools'] == ['read']
            assert not any(key.startswith('x-rpi-') for key in entry['parameters'])
            def call(args):
                return host.call('call_session_tool', name='echo', callId=str(uuid.uuid4()),
                                 schemaId=entry['schemaId'], arguments=args)
            result = call({'legacyText': 'prepared'})
            assert result['text'] == 'echo: prepared' and result['isError'] is expected_error, result
            rejected = call({'legacyText': {'bad': True}})
            assert rejected['isError'] and not rejected['text'].startswith('echo: '), rejected

        probe(False)
        grant = {'plugin': str(plugin), 'tool': 'echo', 'isError': True}

        def reload_with(*grants):
            policy.write_text(json.dumps(grants), encoding='utf-8')
            host.call('reload_resources')

        reload_with(grant)
        probe(True)
        # Keep the literal traversal. Resolving this value before writing the
        # policy would silently turn the negative test into a real grant.
        alias = plugin.parent / '..' / plugin.parent.name / plugin.name
        reload_with(dict(grant, plugin=str(alias)))
        probe(False)
        reload_with(dict(grant, tool='other'))
        probe(False)
        duplicate = grant
        if os.name == 'nt':
            path = str(plugin)
            verbatim = '\\\\?\\UNC\\' + path[2:] if path.startswith('\\\\') else '\\\\?\\' + path
            duplicate = dict(grant, plugin=verbatim)
            reload_with(duplicate)
            probe(True)
        # A duplicate policy must fail closed even across Windows spellings.
        reload_with(grant, duplicate)
        probe(False)
        reload_with(grant)
        probe(True)
        policy.unlink()
        host.call('reload_resources')
        probe(False)
        registrations = pending_log.read_text(encoding='utf-8').splitlines()
        assert len(registrations) >= 2
        previous = 0
        for registration in registrations:
            assert 'private' not in registration and 'owner' not in registration
            start, listing, end, after = json.loads(registration)
            item, = listing['namespaces']
            assert item['namespace'] == {'name': 'fixture', 'aliases': ['alias']}
            assert start['generation'] == item['generation'] == end['generation'] > previous
            assert start['status'] == item['status'] == 'connecting'
            assert end['status'] == 'failed' and after['namespaces'] == []
            previous = start['generation']
        host.call('stop')
        host.exit_ok()
    finally:
        host.close()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runtime', type=Path)
    parser.add_argument('plugin', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as temp:
        exercise(args.runtime.resolve(strict=True), args.plugin.resolve(strict=True), Path(temp).resolve())
    print('PASS native annotations, preparation, revalidation, outcome grant, alias rejection, duplicate rejection and revocation')
