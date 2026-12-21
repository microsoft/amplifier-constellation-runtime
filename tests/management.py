"""Actual CLI configuration and OAuth callback contracts. No live account used."""
import hashlib, json, queue, subprocess, tempfile, threading, unittest, urllib.parse, urllib.request
from pathlib import Path
from protocol import BINARY

class Tests(unittest.TestCase):
    def setUp(self):
        self.temp=tempfile.TemporaryDirectory();self.addCleanup(self.temp.cleanup)
        self.home=Path(self.temp.name)/'state';self.work=Path(self.temp.name)/'workspace'
        self.run_cli('init','--workspace',self.work,'--provider','mock')
    def run_cli(self,*args,check=True):
        return subprocess.run([str(BINARY),'--home',str(self.home),*[str(a) for a in args]],capture_output=True,text=True,check=check)
    def test_schema_inspection_and_concurrent_edit_protection(self):
        schema=json.loads(self.run_cli('config-schema').stdout)
        self.assertEqual(schema['x-agent-runtime']['contract_version'],1)
        self.assertIn('context',schema['properties']);self.assertIn('Native',schema['$defs'])
        inspected=json.loads(self.run_cli('config-inspect').stdout)
        self.assertFalse(inspected['credential_values_included'])
        expected=hashlib.sha256((self.home/'runtime.json').read_bytes()).hexdigest()
        self.assertEqual(inspected['revision'],expected)
        config=inspected['config'];config['name']='Changed safely'
        candidate=Path(self.temp.name)/'candidate.json';candidate.write_text(json.dumps(config))
        self.assertTrue(json.loads(self.run_cli('config-validate',candidate).stdout)['valid'])
        changed=json.loads(self.run_cli('configure',candidate,'--expected-revision',expected).stdout)
        self.assertTrue(Path(changed['previous_config_file']).is_file())
        self.assertEqual(self.run_cli('configure',candidate,'--expected-revision',expected,check=False).returncode,1)
        config['provider']['invented_setting']=True;candidate.write_text(json.dumps(config))
        self.assertNotEqual(self.run_cli('config-validate',candidate,check=False).returncode,0)
        self.assertEqual(json.loads(self.run_cli('config-inspect').stdout)['config']['name'],'Changed safely')
    def test_unlisted_model_needs_an_explicit_opt_in_and_is_reported_unverified(self):
        unlisted='claude-unlisted-fixture';before=(self.home/'runtime.json').read_bytes()
        refused=self.run_cli('configure-provider','--provider','anthropic','--model',unlisted,check=False)
        self.assertNotEqual(refused.returncode,0);self.assertIn('--allow-unverified-model',refused.stderr)
        self.assertEqual((self.home/'runtime.json').read_bytes(),before)
        self.run_cli('configure-provider','--provider','anthropic','--model',unlisted,'--allow-unverified-model')
        inspected=json.loads(self.run_cli('config-inspect').stdout)
        self.assertTrue(inspected['validation']['valid'])
        self.assertEqual(inspected['config']['provider']['model'],unlisted)
        self.assertIs(inspected['config']['provider']['allow_unverified_model'],True)
        report=inspected['capabilities']
        self.assertEqual((report['model'],report['model_catalog_status']),(unlisted,'unverified'))
        self.assertEqual(report['model_options'],[{'model':unlisted,'model_catalog_status':'unverified'}])
        self.assertIs(report['account_and_model_support_verified'],False)
        check=json.loads(self.run_cli('check').stdout)
        self.assertEqual((check['model'],check['model_catalog_status']),(unlisted,'unverified'))
        self.assertNotIn(unlisted,json.dumps(json.loads(self.run_cli('config-schema').stdout)['x-agent-runtime']))
        candidate=Path(self.temp.name)/'candidate.json';config=inspected['config']
        candidate.write_text(json.dumps(config))
        self.assertEqual(json.loads(self.run_cli('config-validate',candidate).stdout)['model_catalog_status'],'unverified')
        # Turning the opt-in off is refused while the unlisted name is configured.
        del config['provider']['allow_unverified_model'];candidate.write_text(json.dumps(config))
        self.assertIn('allow_unverified_model',self.run_cli('config-validate',candidate,check=False).stderr)
        # A listed model needs no opt-in and saves none; other routes have nothing to opt in to.
        self.run_cli('configure-provider','--provider','anthropic','--model','claude-sonnet-5-6')
        inspected=json.loads(self.run_cli('config-inspect').stdout)
        self.assertNotIn('allow_unverified_model',inspected['config']['provider'])
        self.assertEqual(inspected['capabilities']['model_catalog_status'],'listed')
        other=self.run_cli('configure-provider','--provider','gemini','--model','gemini-3.8-flash','--allow-unverified-model',check=False)
        self.assertNotEqual(other.returncode,0);self.assertIn('applies only',other.stderr)
        schema=json.loads(self.run_cli('config-schema').stdout)
        self.assertEqual(schema['$defs']['Provider']['properties']['allow_unverified_model']['type'],'boolean')
        self.assertNotIn('allow_unverified_model',schema['$defs']['Provider']['required'])
    def test_superseded_previous_catalog_models_validate_as_listed_without_opt_in(self):
        schema_catalog=json.dumps(json.loads(self.run_cli('config-schema').stdout)['x-agent-runtime']['model_catalog'])
        for provider,model in (
            ('openai','gpt-6.1-sol'),
            ('openai','gpt-6-astra'),
            ('openai','gpt-6.2-astra'),
            ('anthropic','claude-sonnet-5-5'),
            ('anthropic','claude-opus-5-5'),
            ('anthropic','claude-fable-5-1'),
        ):
            with self.subTest(provider=provider,model=model):
                self.run_cli('configure-provider','--provider',provider,'--model',model)
                inspected=json.loads(self.run_cli('config-inspect').stdout)
                self.assertTrue(inspected['validation']['valid'])
                self.assertNotIn('allow_unverified_model',inspected['config']['provider'])
                self.assertEqual(inspected['capabilities']['model_catalog_status'],'listed')
                candidate=Path(self.temp.name)/f'{provider}-{model}.json'
                candidate.write_text(json.dumps(inspected['config']))
                validated=json.loads(self.run_cli('config-validate',candidate).stdout)
                self.assertTrue(validated['valid'])
                self.assertEqual(validated['model_catalog_status'],'listed')
                self.assertNotIn(model,schema_catalog)
        for provider,model in (('openai','gpt-5.4'),('anthropic','claude-opus-9-9')):
            with self.subTest(refused_provider=provider,refused_model=model):
                refused=self.run_cli('configure-provider','--provider',provider,'--model',model,check=False)
                self.assertNotEqual(refused.returncode,0)
                self.assertIn('allow_unverified_model',refused.stderr)
    def test_native_openai_opt_in_preserves_generation_retirement_without_writing(self):
        before=(self.home/'runtime.json').read_bytes()
        for model in ('gpt-3.5-turbo','gpt-4o','gpt-5.2','o1','o3','o4-mini','gpt-next','gpt-6x'):
            with self.subTest(model=model):
                refused=self.run_cli('configure-provider','--provider','openai','--model',model,'--allow-unverified-model',check=False)
                self.assertNotEqual(refused.returncode,0)
                self.assertIn('retired or unclassified native OpenAI generations',refused.stderr)
                self.assertEqual((self.home/'runtime.json').read_bytes(),before)
        for model in ('gpt-6.2-unlisted-fixture','gpt-7-unlisted-fixture'):
            self.run_cli('configure-provider','--provider','openai','--model',model,'--allow-unverified-model')
            inspected=json.loads(self.run_cli('config-inspect').stdout)
            self.assertEqual(inspected['config']['provider']['model'],model)
            self.assertEqual(inspected['capabilities']['model_catalog_status'],'unverified')
            self.assertIs(inspected['capabilities']['account_and_model_support_verified'],False)
        # The same rule covers offered session choices, not just the default.
        config=inspected['config'];config['model_options']=[{'model':model,'name':model,'reasoning_effort':'medium','reasoning_efforts':['medium']} for model in ('gpt-7-unlisted-fixture','gpt-5.2')]
        candidate=Path(self.temp.name)/'retired-option.json';candidate.write_text(json.dumps(config))
        before=(self.home/'runtime.json').read_bytes()
        refused=self.run_cli('config-validate',candidate,check=False)
        self.assertNotEqual(refused.returncode,0)
        self.assertIn('retired or unclassified native OpenAI generations',refused.stderr)
        self.assertEqual((self.home/'runtime.json').read_bytes(),before)

    def test_real_loopback_signin_rejects_bad_state_without_credential_write(self):
        process=subprocess.Popen([str(BINARY),'--home',str(self.home),'chatgpt-sign-in','--port','0','--no-browser'],stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        try:
            lines=queue.Queue();threading.Thread(target=lambda:[lines.put(line) for line in process.stdout],daemon=True).start()
            info=json.loads(lines.get(timeout=10))
            auth=urllib.parse.urlparse(info['authorization_url']);params=urllib.parse.parse_qs(auth.query)
            self.assertEqual(auth.hostname,'auth.openai.com');self.assertEqual(params['client_id'],['dynamic_agent_client'])
            self.assertEqual(params['code_challenge_method'],['S256']);self.assertEqual(len(params['code_challenge'][0]),43)
            self.assertEqual(urllib.parse.urlparse(info['callback']).hostname,'127.0.0.1')
            self.assertEqual(params['redirect_uri'],[info['callback']])
            with self.assertRaises(urllib.error.HTTPError) as caught:
                urllib.request.urlopen(info['callback']+'?code=not-real&state=wrong&client_id=oaiapp_fixture',timeout=5)
            self.assertEqual(caught.exception.code,400)
            process.wait(timeout=10);self.assertNotEqual(process.returncode,0)
            self.assertFalse((self.home/'accounts/chatgpt/credentials.json').exists())
            self.assertFalse(json.loads(self.run_cli('chatgpt-status').stdout)['connected'])
        finally:
            if process.poll() is None:process.kill();process.wait()
            process.stdout.close();process.stderr.close()

    def test_large_context_model_defaults_and_custom_budget_preservation(self):
        # Fresh mock init starts at 768 KiB.
        self.assertEqual(
            json.loads(self.run_cli('config-inspect').stdout)['config']['limits']['max_context_bytes'],
            768 * 1024,
        )
        # Switching to a 1M-token model upgrades the untouched default to 3.5 MB.
        self.run_cli('configure-provider', '--provider', 'gemini', '--model', 'gemini-4-hydrogen')
        inspected = json.loads(self.run_cli('config-inspect').stdout)
        self.assertEqual(inspected['config']['limits']['max_context_bytes'], 3_500_000)

        # Fresh init directly on a 1M-token model starts at 3.5 MB.
        gemini_home = Path(self.temp.name) / 'gemini-state'
        gemini_work = Path(self.temp.name) / 'gemini-work'
        subprocess.run(
            [str(BINARY), '--home', str(gemini_home), 'init', '--workspace', str(gemini_work),
             '--provider', 'gemini', '--model', 'gemini-4-argon'],
            capture_output=True, text=True, check=True,
        )
        gemini_cfg = json.loads((gemini_home / 'runtime.json').read_text())
        self.assertEqual(gemini_cfg['limits']['max_context_bytes'], 3_500_000)

        # Custom max_context_bytes is never overwritten by configure-provider.
        expected = inspected['revision']
        custom = inspected['config']
        custom['limits']['max_context_bytes'] = 250_000
        candidate = Path(self.temp.name) / 'custom-context.json'
        candidate.write_text(json.dumps(custom))
        self.run_cli('configure', candidate, '--expected-revision', expected)
        self.run_cli('configure-provider', '--provider', 'gemini', '--model', 'gemini-3.8-flash')
        self.assertEqual(
            json.loads(self.run_cli('config-inspect').stdout)['config']['limits']['max_context_bytes'],
            250_000,
        )

if __name__=='__main__':unittest.main(verbosity=2)
