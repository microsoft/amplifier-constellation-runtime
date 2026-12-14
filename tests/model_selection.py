"""Actual ACP subprocess and local provider, including durable choices and refusals."""
from contextlib import closing
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import sqlite3
import subprocess
import threading
import unittest

import protocol


class Tests(unittest.TestCase):
    setUpClass = classmethod(protocol.Tests.setUpClass.__func__)
    tearDownClass = classmethod(protocol.Tests.tearDownClass.__func__)
    tearDown = protocol.Tests.tearDown
    client = protocol.Tests.client
    new = protocol.Tests.new
    prompt = protocol.Tests.prompt

    def setUp(self):
        protocol.Tests.setUp(self)
        self.path = self.home / 'runtime.json'
        config = json.loads(self.path.read_text())
        config['model_options'] = [
            {'model': 'fixture', 'name': 'Default', 'reasoning_efforts': ['default', 'low', 'high']},
            {'model': 'fixture-fast', 'name': 'Fast', 'reasoning_effort': 'low',
             'reasoning_efforts': ['low', 'medium']},
        ]
        self.path.write_text(json.dumps(config))

    def select(self, client, sid, key, value):
        return client.call('session/set_config_option',
                           {'sessionId': sid, 'configId': key, 'value': value})

    def snapshot(self, sid):
        with closing(sqlite3.connect(self.home / 'history.sqlite3')) as db:
            return {table: db.execute(f'SELECT * FROM {table} WHERE '
                                     f'{"id" if table == "sessions" else "session"}=?',
                                     (sid,)).fetchall()
                    for table in ['sessions', 'session_providers', 'session_model_choices',
                                  'turn_inputs', 'turns', 'context_checkpoints', 'events']}

    def test_choice_survives_restart_without_changing_installation_or_other_session(self):
        original = self.path.read_bytes()
        c = self.client()
        sid = self.new(c)
        result = self.select(c, sid, 'model', 'fixture-fast')
        self.assertIn('result', result)
        values = {x['id']: x['currentValue'] for x in result['result']['configOptions']}
        self.assertEqual(values, {'mode': 'ask', 'model': 'fixture-fast', 'reasoning_effort': 'low'})
        self.assertIn('result', self.select(c, sid, 'reasoning_effort', 'medium'))
        self.prompt(c, sid, 'remember apricot')
        self.assertEqual(protocol.REQUESTS[-1]['model'], 'fixture-fast')
        self.assertEqual(protocol.REQUESTS[-1]['reasoning']['effort'], 'medium')
        other = self.new(c)
        self.prompt(c, other, 'another conversation')
        self.assertEqual(protocol.REQUESTS[-1]['model'], 'fixture')
        c.close()
        self.clients.remove(c)
        c = self.client()
        loaded = c.call('session/load', {'sessionId': sid, 'cwd': str(self.work), 'mcpServers': []})
        values = {x['id']: x['currentValue'] for x in loaded['result']['configOptions']}
        self.assertEqual(values['model'], 'fixture-fast')
        self.assertEqual(values['reasoning_effort'], 'medium')
        self.prompt(c, sid, 'recall')
        self.assertEqual(protocol.REQUESTS[-1]['model'], 'fixture-fast')
        self.assertIn('remember apricot', json.dumps(protocol.REQUESTS[-1]['input']))
        self.assertEqual(self.path.read_bytes(), original)

    def test_other_loaded_connection_reads_latest_durable_selection_at_turn_boundary(self):
        c = self.client()
        sid = self.new(c)
        other = self.client()
        other.call('session/load', {'sessionId': sid, 'cwd': str(self.work), 'mcpServers': []})
        self.assertIn('result', self.select(c, sid, 'model', 'fixture-fast'))
        self.prompt(other, sid, 'fresh input')
        self.assertEqual(protocol.REQUESTS[-1]['model'], 'fixture-fast')

    def test_text_history_switch_preserves_original_items_and_unknown_receipts(self):
        c = self.client()
        sid = self.new(c)
        self.prompt(c, sid, 'retained text')
        with closing(sqlite3.connect(self.home / 'history.sqlite3')) as db, db:
            db.execute("INSERT INTO turn_inputs(session,turn,input_id,item,state) VALUES(?,?,?,?,'unknown')",
                       (sid, 'old-turn', 'unknown-old-input', '{"role":"user","content":"NEVER_REPLAY"}'))
        before = self.snapshot(sid)
        self.assertIn('result', self.select(c, sid, 'model', 'fixture-fast'))
        after = self.snapshot(sid)
        for field in ['sessions', 'turn_inputs', 'turns', 'context_checkpoints']:
            self.assertEqual(before[field], after[field])
        self.prompt(c, sid, 'new request')
        self.assertIn('retained text', json.dumps(protocol.REQUESTS[-1]['input']))
        self.assertNotIn('NEVER_REPLAY', json.dumps(protocol.REQUESTS[-1]['input']))

    def test_opaque_or_effect_history_refuses_without_normalization(self):
        c = self.client()
        for item in [
            {'type': 'reasoning', 'encrypted_content': 'opaque'},
            {'type': 'provider_state', 'provider': 'anthropic', 'message': {'content': []}},
            {'type': 'function_call', 'call_id': 'old-effect', 'name': 'workspace_write', 'arguments': '{}'},
            {'role': 'user', 'content': [{'type': 'input_image', 'image_url': 'data:image/png;base64,AAAA'}]},
        ]:
            sid = self.new(c)
            with closing(sqlite3.connect(self.home / 'history.sqlite3')) as db, db:
                db.execute('UPDATE sessions SET items=? WHERE id=?', (json.dumps([item]), sid))
            before = self.snapshot(sid)
            result = self.select(c, sid, 'model', 'fixture-fast')
            self.assertIn('error', result)
            self.assertIn('saved history is preserved', result['error']['message'])
            self.assertEqual(before, self.snapshot(sid))

    def test_invalid_values_are_atomic_and_do_not_change_permissions(self):
        c = self.client()
        sid = self.new(c)
        before = self.snapshot(sid)
        for key, value in [('model', 'unlisted'), ('reasoning_effort', 'max'),
                           ('model', {'endpoint': 'https://other.invalid'}), ('endpoint', 'other')]:
            self.assertEqual(self.select(c, sid, key, value)['error']['code'], -32602)
            self.assertEqual(before, self.snapshot(sid))

    def test_active_turn_refuses_model_and_reasoning_changes(self):
        c = self.client()
        sid = self.new(c)
        other = self.client()
        other.call('session/load', {'sessionId': sid, 'cwd': str(self.work), 'mcpServers': []})
        protocol.CLOSE_STARTED.clear()
        protocol.CLOSE_RELEASE.clear()
        request = c.request('session/prompt', {'sessionId': sid, 'prompt': [{'type': 'text', 'text': 'hold-for-close'}]})
        try:
            self.assertTrue(protocol.CLOSE_STARTED.wait(5))
            for key, value in [('model', 'fixture-fast'), ('reasoning_effort', 'high')]:
                self.assertIn('error', self.select(other, sid, key, value))
        finally:
            protocol.CLOSE_RELEASE.set()
        self.assertIn('result', c.finish(request))
        self.assertEqual(protocol.REQUESTS[-1]['model'], 'fixture')

    def test_changed_account_or_retired_model_cannot_fall_back(self):
        c = self.client()
        sid = self.new(c)
        self.select(c, sid, 'model', 'fixture-fast')
        self.prompt(c, sid, 'retained conversation must not replay on failed load')
        original = json.loads(self.path.read_text())
        before = self.snapshot(sid)
        for kind in ['account', 'retired']:
            config = json.loads(json.dumps(original))
            if kind == 'account':
                config['provider']['api_key_env'] = 'DIFFERENT_ACCOUNT_SELECTOR'
            else:
                config['model_options'] = config['model_options'][:1]
            self.path.write_text(json.dumps(config))
            other = self.client()
            count = len(protocol.REQUESTS)
            result = other.call('session/load', {'sessionId': sid, 'cwd': str(self.work), 'mcpServers': []})
            self.assertIn('error', result)
            self.assertEqual(other.updates, [])
            self.assertEqual(len(protocol.REQUESTS), count)
            self.assertEqual(before, self.snapshot(sid))
        self.path.write_text(json.dumps(original))

    def test_reasoning_default_is_only_available_when_explicitly_offered(self):
        c = self.client()
        sid = self.new(c)
        self.assertIn('result', self.select(c, sid, 'reasoning_effort', 'high'))
        self.assertIn('result', self.select(c, sid, 'reasoning_effort', 'default'))
        self.select(c, sid, 'model', 'fixture-fast')
        before = self.snapshot(sid)
        self.assertEqual(self.select(c, sid, 'reasoning_effort', 'default')['error']['code'], -32602)
        self.assertEqual(before, self.snapshot(sid))
        self.assertIn('result', c.call('session/delete', {'sessionId': sid}))
        self.assertEqual(self.snapshot(sid)['session_model_choices'], [])

    def test_unlisted_model_option_needs_the_owner_opt_in_and_keeps_saved_choices(self):
        c = self.client()
        earlier = self.new(c)
        self.assertIn('result', self.select(c, earlier, 'model', 'fixture-fast'))
        c.close()
        self.clients.remove(c)
        config = json.loads(self.path.read_text())
        config['model_options'].append({'model': 'gpt-7-unlisted-fixture', 'name': 'Unlisted'})
        self.path.write_text(json.dumps(config))
        command = [str(protocol.BINARY), '--home', str(self.home), 'capabilities']
        refused = subprocess.run(command, capture_output=True, text=True, timeout=10)
        self.assertNotEqual(refused.returncode, 0, refused.stdout)
        self.assertIn('allow_unverified_model', refused.stderr)
        config['provider']['allow_unverified_model'] = True
        self.path.write_text(json.dumps(config))
        report = json.loads(subprocess.run(command, capture_output=True, text=True, timeout=10,
                                           check=True).stdout)
        self.assertEqual({x['model']: x['model_catalog_status'] for x in report['model_options']},
                         {'fixture': 'not_enforced', 'fixture-fast': 'not_enforced',
                          'gpt-7-unlisted-fixture': 'unverified'})
        c = self.client()
        loaded = c.call('session/load', {'sessionId': earlier, 'cwd': str(self.work), 'mcpServers': []})
        values = {x['id']: x['currentValue'] for x in loaded['result']['configOptions']}
        self.assertEqual(values['model'], 'fixture-fast', 'The opt-in is not a route change')
        sid = self.new(c)
        self.assertIn('result', self.select(c, sid, 'model', 'gpt-7-unlisted-fixture'))
        self.prompt(c, sid, 'use the selected model')
        self.assertEqual(protocol.REQUESTS[-1]['model'], 'gpt-7-unlisted-fixture')

    def test_invalid_owner_options_fail_configuration_without_touching_history(self):
        original = json.loads(self.path.read_text())
        for mutate in [
            lambda c: c['model_options'].append(c['model_options'][0]),
            lambda c: c['model_options'][0].update(reasoning_efforts=['bogus']),
            lambda c: c['model_options'][0].update(reasoning_effort='low'),
            lambda c: c['model_options'][0].update(endpoint='https://other.invalid'),
        ]:
            config = json.loads(json.dumps(original))
            mutate(config)
            self.path.write_text(json.dumps(config))
            result = subprocess.run([str(protocol.BINARY), '--home', str(self.home), 'capabilities'],
                                    capture_output=True, text=True, timeout=10)
            self.assertNotEqual(result.returncode, 0, result.stdout)
        self.path.write_text(json.dumps(original))

    def test_chat_completions_switches_after_plain_reply_and_settled_tool_call(self):
        requests = []

        class ChatHandler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                length = int(self.headers.get('Content-Length', '0'))
                body = json.loads(self.rfile.read(length))
                requests.append(body)
                last_user = next(
                    (m.get('content', '') for m in reversed(body['messages']) if m.get('role') == 'user'),
                    '',
                )
                has_tool_result = any(m.get('role') == 'tool' for m in body['messages'])
                if 'call tool now' in str(last_user) and not has_tool_result:
                    chunks = [
                        {'choices': [{'delta': {
                            'role': 'assistant',
                            'reasoning_content': 'model-b-tool-plan',
                            'tool_calls': [{'index': 0, 'id': 'call_1', 'type': 'function',
                                            'function': {'name': 'workspace_list', 'arguments': '{}'}}],
                        }}]},
                        {'choices': [{'delta': {}, 'finish_reason': 'tool_calls'}]},
                    ]
                else:
                    chunks = [
                        {'choices': [{'delta': {
                            'role': 'assistant',
                            'reasoning_content': f"secret-thought-from-{body['model']}",
                            'content': f"reply from {body['model']}",
                        }}]},
                        {'choices': [{'delta': {}, 'finish_reason': 'stop'}]},
                    ]
                payload = ''.join(f'data: {json.dumps(c)}\n\n' for c in chunks) + 'data: [DONE]\n\n'
                encoded = payload.encode()
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.send_header('Content-Length', str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)

        server = ThreadingHTTPServer(('127.0.0.1', 0), ChatHandler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            config = json.loads(self.path.read_text())
            config['provider']['kind'] = 'chat-completions'
            config['provider']['endpoint'] = f'http://127.0.0.1:{server.server_address[1]}/v1/chat/completions'
            config['provider']['model'] = 'local-m1'
            config['model_options'] = [
                {'model': 'local-m1', 'name': 'Model 1', 'reasoning_efforts': ['default', 'low']},
                {'model': 'local-m2', 'name': 'Model 2', 'reasoning_effort': 'low', 'reasoning_efforts': ['low', 'high']},
                {'model': 'local-m3', 'name': 'Model 3', 'reasoning_efforts': ['default']},
            ]
            self.path.write_text(json.dumps(config))

            c = self.client()
            sid = self.new(c)
            # Turn 1 on local-m1 (plain reply with reasoning_content).
            self.prompt(c, sid, 'remember cobalt')
            self.assertEqual(requests[-1]['model'], 'local-m1')

            # Switch to local-m2 after plain reply: must succeed and keep SQLite intact.
            before_switch = self.snapshot(sid)
            self.assertIn('result', self.select(c, sid, 'model', 'local-m2'))
            self.assertEqual(before_switch['sessions'], self.snapshot(sid)['sessions'])

            # Turn 2 on local-m2: sees Turn 1 text, omits local-m1 reasoning_content on wire.
            self.prompt(c, sid, 'call tool now')
            tool_turn_req = requests[-2]
            self.assertEqual(tool_turn_req['model'], 'local-m2')
            self.assertIn('remember cobalt', json.dumps(tool_turn_req['messages']))
            self.assertNotIn('secret-thought-from-local-m1', json.dumps(tool_turn_req['messages']))
            # Second step of Turn 2 (after tool result) keeps local-m2's own reasoning_content.
            self.assertIn('model-b-tool-plan', json.dumps(requests[-1]['messages']))

            # Switch to local-m3 after settled tool call: must succeed!
            self.assertIn('result', self.select(c, sid, 'model', 'local-m3'))
            self.prompt(c, sid, 'final recall')
            final_req = requests[-1]
            self.assertEqual(final_req['model'], 'local-m3')
            wire = json.dumps(final_req['messages'])
            self.assertIn('remember cobalt', wire)
            self.assertIn('workspace_list', wire)
            self.assertNotIn('secret-thought-from-local-m1', wire)
            self.assertNotIn('model-b-tool-plan', wire)
            self.assertNotIn('secret-thought-from-local-m2', wire)

            # SQLite still holds the original untouched reasoning_content from all models.
            with closing(sqlite3.connect(self.home / 'history.sqlite3')) as db:
                saved_items = db.execute('SELECT items FROM sessions WHERE id=?', (sid,)).fetchone()[0]
            self.assertIn('secret-thought-from-local-m1', saved_items)
            self.assertIn('model-b-tool-plan', saved_items)
        finally:
            server.shutdown()
            server.server_close()

    def test_active_tool_images_refuse_while_archived_tool_images_allow_switch(self):
        config = json.loads(self.path.read_text())
        config['limits']['max_context_bytes'] = 4096
        config['context']['auto_compact'] = True
        config['context']['retain_recent_turns'] = 1
        self.path.write_text(json.dumps(config))
        c = self.client()

        # Active (uncompacted) _tool_images must refuse model switch.
        active_sid = self.new(c)
        active_items = [
            {'role': 'user', 'content': 'short'},
            {'type': 'function_call', 'call_id': 'c1', 'name': 'snap', 'arguments': '{}'},
            {'type': 'function_call_output', 'call_id': 'c1', 'output': 'ok',
             '_tool_images': [{'mimeType': 'image/png', 'data': 'AAAA'}]},
        ]
        with closing(sqlite3.connect(self.home / 'history.sqlite3')) as db, db:
            db.execute('UPDATE sessions SET items=? WHERE id=?', (json.dumps(active_items), active_sid))
        self.assertIn('error', self.select(c, active_sid, 'model', 'fixture-fast'))

        # Archived (compacted-out) _tool_images must allow model switch.
        archived_sid = self.new(c)
        archived_items = [
            {'role': 'user', 'content': 'old turn ' + ('x' * 4200)},
            {'type': 'function_call', 'call_id': 'c1', 'name': 'snap', 'arguments': '{}'},
            {'type': 'function_call_output', 'call_id': 'c1', 'output': 'ok',
             '_tool_images': [{'mimeType': 'image/png', 'data': 'AAAA'}]},
            {'role': 'user', 'content': 'latest turn'},
            {'type': 'message', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': 'latest reply'}]},
        ]
        with closing(sqlite3.connect(self.home / 'history.sqlite3')) as db, db:
            db.execute('UPDATE sessions SET items=? WHERE id=?', (json.dumps(archived_items), archived_sid))
        self.assertIn('result', self.select(c, archived_sid, 'model', 'fixture-fast'))

    def test_native_tools_change_preserves_saved_session_and_legacy_route(self):
        c = self.client()
        sid = self.new(c)
        self.assertIn('result', self.select(c, sid, 'model', 'fixture-fast'))
        self.prompt(c, sid, 'before native tool change')
        # Also simulate a legacy-route saved session from earlier runtimes (hashed full provider minus 4 keys).
        legacy_sid = self.new(c)
        self.assertIn('result', self.select(c, legacy_sid, 'model', 'fixture-fast'))
        cfg = json.loads(self.path.read_text())
        provider_legacy = json.loads(json.dumps(cfg['provider']))
        for k in ('model', 'reasoning_effort', 'allow_unverified_model', 'token_limit_parameter'):
            provider_legacy.pop(k, None)
        legacy_hash = hashlib.sha256(
            json.dumps(provider_legacy, sort_keys=True, separators=(',', ':')).encode()
        ).hexdigest()
        with closing(sqlite3.connect(self.home / 'history.sqlite3')) as db, db:
            row = json.loads(db.execute(
                'SELECT data FROM session_model_choices WHERE session=?', (legacy_sid,)
            ).fetchone()[0])
            row['route'] = legacy_hash
            db.execute('UPDATE session_model_choices SET data=? WHERE session=?',
                       (json.dumps(row), legacy_sid))
        c.close()
        self.clients.remove(c)

        # Add a native provider tool — neither session should break or need reconciliation.
        cfg['provider'].setdefault('native', {})['tools'] = [{'type': 'web_search'}]
        self.path.write_text(json.dumps(cfg))
        c = self.client()
        for session_id in (sid, legacy_sid):
            loaded = c.call('session/load', {'sessionId': session_id, 'cwd': str(self.work), 'mcpServers': []})
            self.assertIn('result', loaded, loaded)
            values = {x['id']: x['currentValue'] for x in loaded['result']['configOptions']}
            self.assertEqual(values['model'], 'fixture-fast')


if __name__ == '__main__':
    unittest.main(verbosity=2)
