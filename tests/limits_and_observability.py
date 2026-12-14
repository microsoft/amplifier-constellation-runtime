"""End-to-end ACP tests for unlimited turn defaults, explicit caps, and live usage/compaction updates."""
import json
import os
import subprocess
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import protocol
from responses_ws import ResponsesWebSocketMixin

try:
    import acp.schema as acp_schema
except ImportError:
    acp_schema = None

RUNTIME_META = "io.github.bkrabach.agent-runtime"


class Handler(ResponsesWebSocketMixin, BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.headers.get("Upgrade", "").lower() == "websocket":
            return super().do_GET()
        self.send_response(404)
        self.end_headers()

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((self.path, body))
        step = len(self.server.requests)
        mode = self.server.mode

        if mode == "openai_sweep":
            target = self.server.target_calls
            usage = {
                "input_tokens": 100 + step * 10,
                "output_tokens": 25,
                "total_tokens": 125 + step * 10,
                "input_tokens_details": {"cached_tokens": 40},
                "output_tokens_details": {"reasoning_tokens": 5},
            }
            if step < target:
                output = [
                    {
                        "type": "function_call",
                        "call_id": f"ws-call-{step}",
                        "name": "workspace_list",
                        "arguments": "{}",
                    }
                ]
                events = [
                    {
                        "type": "response.completed",
                        "response": {
                            "id": f"resp-{step}",
                            "status": "completed",
                            "output": output,
                            "usage": usage,
                        },
                    }
                ]
            else:
                output = [
                    {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": f"Finished {target} calls"}],
                    }
                ]
                events = [
                    {"type": "response.output_text.delta", "delta": f"Finished {target} calls"},
                    {
                        "type": "response.completed",
                        "response": {
                            "id": f"resp-{step}",
                            "status": "completed",
                            "output": output,
                            "usage": usage,
                        },
                    },
                ]
        elif mode == "gemini":
            if step == 1:
                events = [
                    {
                        "candidates": [
                            {
                                "content": {
                                    "role": "model",
                                    "parts": [
                                        {
                                            "functionCall": {
                                                "id": "g-1",
                                                "name": "workspace_list",
                                                "args": {},
                                            }
                                        }
                                    ],
                                },
                                "finishReason": "STOP",
                            }
                        ],
                        "usageMetadata": {
                            "promptTokenCount": 300,
                            "candidatesTokenCount": 40,
                            "cachedContentTokenCount": 120,
                            "thoughtsTokenCount": 15,
                            "totalTokenCount": 355,
                        },
                    }
                ]
            else:
                events = [
                    {
                        "candidates": [
                            {
                                "content": {
                                    "role": "model",
                                    "parts": [{"text": "Gemini done"}],
                                },
                                "finishReason": "STOP",
                            }
                        ],
                        "usageMetadata": {
                            "promptTokenCount": 420,
                            "candidatesTokenCount": 60,
                            "cachedContentTokenCount": 180,
                            "thoughtsTokenCount": 25,
                            "totalTokenCount": 505,
                        },
                    }
                ]
        else:
            events = [
                {
                    "type": "response.output_text.delta",
                    "delta": "Compacted reply",
                },
                {
                    "type": "response.completed",
                    "response": {
                        "id": f"resp-{step}",
                        "status": "completed",
                        "output": [
                            {
                                "type": "message",
                                "role": "assistant",
                                "content": [{"type": "output_text", "text": "Compacted reply"}],
                            }
                        ],
                        "usage": {
                            "input_tokens": 200,
                            "output_tokens": 20,
                            "total_tokens": 220,
                        },
                    },
                },
            ]

        raw = "".join("data: " + json.dumps(e) + "\n\n" for e in events)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw.encode())


class LimitsAndObservabilityTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.home = Path(self.tmp.name) / "state"
        self.work = Path(self.tmp.name) / "work"
        self.clients = []
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.requests = []
        self.server.mode = "openai_sweep"
        self.server.target_calls = 18
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self._stop_server)
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        subprocess.run(
            [str(protocol.BINARY), "--home", str(self.home), "init", "--workspace", str(self.work)],
            check=True,
            stdout=subprocess.DEVNULL,
        )
        cfg = json.loads((self.home / "runtime.json").read_text())
        self.assertEqual(cfg["limits"]["max_model_calls"], 0)
        self.assertEqual(cfg["limits"]["max_tool_calls"], 0)
        cfg["provider"].update(
            endpoint=self.url + "/responses",
            reasoning_effort=None,
            api_key_env="RUNTIME_FIXTURE_KEY",
        )
        cfg["context"]["provider_compaction"] = False
        (self.home / "runtime.json").write_text(json.dumps(cfg))

    def _stop_server(self):
        for c in self.clients:
            c.close()
        self.server.shutdown()
        self.server.server_close()

    def client(self):
        c = protocol.Client(self.home)
        self.clients.append(c)
        c.call("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        return c

    def validate_acp_frames(self, updates, prompt_response):
        if os.environ.get("REQUIRE_ACP_SCHEMA") == "1":
            self.assertIsNotNone(acp_schema, "acp.schema required when REQUIRE_ACP_SCHEMA=1")
        if acp_schema is None:
            return
        for frame in updates:
            if frame.get("method") == "session/update":
                acp_schema.SessionNotification.model_validate(frame["params"])
        acp_schema.PromptResponse.model_validate(prompt_response["result"])

    def test_unlimited_websocket_turn_runs_past_sixteen_calls_and_validates_acp_schema(self):
        self.server.mode = "openai_sweep"
        self.server.target_calls = 18
        self.server.requests = []
        c = self.client()
        sid = c.call("session/new", {"cwd": str(self.work), "mcpServers": []})["result"]["sessionId"]
        reply = c.call(
            "session/prompt",
            {"sessionId": sid, "prompt": [{"type": "text", "text": "Run 18 steps"}]},
        )
        self.validate_acp_frames(c.updates, reply)
        self.assertEqual(reply["result"]["stopReason"], "end_turn")
        meta = reply["result"]["_meta"][RUNTIME_META]
        self.assertEqual(meta["modelCalls"], 18)
        self.assertEqual(meta["toolCalls"], 17)
        self.assertEqual(meta["usage"]["outputTokens"], 18 * 25)
        self.assertEqual(meta["usage"]["cacheReadTokens"], 18 * 40)
        self.assertEqual(meta["usage"]["reasoningTokens"], 18 * 5)

        usage_updates = [
            u["params"]["update"]
            for u in c.updates
            if u.get("method") == "session/update"
            and u["params"]["update"].get("sessionUpdate") == "usage_update"
        ]
        self.assertEqual(len(usage_updates), 36)
        self.assertEqual(usage_updates[0]["_meta"][RUNTIME_META]["phase"], "running")
        self.assertEqual(usage_updates[1]["_meta"][RUNTIME_META]["phase"], "completed")
        self.assertEqual(usage_updates[-1]["_meta"][RUNTIME_META]["index"], 18)

    def test_gemini_usage_normalization_and_acp_validation(self):
        cfg = json.loads((self.home / "runtime.json").read_text())
        cfg["provider"].update(
            kind="gemini",
            model="gemini-4-hydrogen",
            endpoint=self.url + "/v1beta",
            auth="none",
            api_key_env="",
        )
        (self.home / "runtime.json").write_text(json.dumps(cfg))
        self.server.mode = "gemini"
        self.server.requests = []
        c = self.client()
        sid = c.call("session/new", {"cwd": str(self.work), "mcpServers": []})["result"]["sessionId"]
        reply = c.call(
            "session/prompt",
            {"sessionId": sid, "prompt": [{"type": "text", "text": "Check workspace"}]},
        )
        self.validate_acp_frames(c.updates, reply)
        meta = reply["result"]["_meta"][RUNTIME_META]
        self.assertEqual(meta["modelCalls"], 2)
        self.assertEqual(meta["toolCalls"], 1)
        self.assertEqual(
            meta["usage"],
            {
                "inputTokens": 720,
                "outputTokens": 100,
                "cacheReadTokens": 300,
                "reasoningTokens": 40,
                "totalTokens": 860,
            },
        )
        completed = [
            u["params"]["update"]
            for u in c.updates
            if u.get("method") == "session/update"
            and u["params"]["update"].get("sessionUpdate") == "usage_update"
            and u["params"]["update"]["_meta"][RUNTIME_META]["phase"] == "completed"
        ]
        self.assertEqual(len(completed), 2)
        self.assertEqual(completed[0]["size"], 1_048_576)
        self.assertEqual(completed[1]["size"], 1_048_576)
        self.assertEqual(completed[0]["_meta"][RUNTIME_META]["provider"], "gemini")
        self.assertEqual(completed[0]["_meta"][RUNTIME_META]["model"], "gemini-4-hydrogen")
        self.assertEqual(completed[0]["_meta"][RUNTIME_META]["usage"]["reasoningTokens"], 15)
        self.assertEqual(completed[1]["_meta"][RUNTIME_META]["usage"]["cacheReadTokens"], 180)

    def test_local_compaction_update_validates_against_acp_schema(self):
        cfg = json.loads((self.home / "runtime.json").read_text())
        cfg["limits"]["max_context_bytes"] = 20000
        cfg["context"]["retain_recent_turns"] = 1
        cfg["context"]["provider_compaction"] = False
        (self.home / "runtime.json").write_text(json.dumps(cfg))
        self.server.mode = "compact"
        self.server.requests = []
        c = self.client()
        sid = c.call("session/new", {"cwd": str(self.work), "mcpServers": []})["result"]["sessionId"]
        for i in range(6):
            c.updates = []
            reply = c.call(
                "session/prompt",
                {
                    "sessionId": sid,
                    "prompt": [{"type": "text", "text": f"turn {i}: " + ("archive detail " * 250)}],
                },
            )
            self.validate_acp_frames(c.updates, reply)
            compactions = [
                u["params"]["update"]
                for u in c.updates
                if u.get("method") == "session/update"
                and u["params"]["update"].get("sessionUpdate") == "compaction_update"
            ]
            if compactions:
                self.assertEqual(compactions[0]["status"], "completed")
                self.assertEqual(compactions[0]["summary"][0]["type"], "text")
                return
        self.fail("Expected at least one local compaction_update notification")


if __name__ == "__main__":
    unittest.main(verbosity=2)
