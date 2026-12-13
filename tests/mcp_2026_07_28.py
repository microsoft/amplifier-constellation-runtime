"""Real ACP binary + local 2026-07-28 HTTP MCP server end-to-end verification."""
import base64
import copy
import json
import subprocess
import sys
import tempfile
import threading
import unittest
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from protocol import BINARY, Client
from responses_ws import ResponsesWebSocketMixin

POLICY_META = "com.microsoft.amplifier.approval-policy"

try:
    from mcp.shared.inbound import (
        InboundModernRoute,
        classify_inbound_request,
        decode_header_value,
        find_duplicated_routing_header,
        validate_mcp_param_headers,
    )
except ImportError:  # pragma: no cover - optional SDK oracle outside Amplifier venv
    InboundModernRoute = None
    classify_inbound_request = None
    decode_header_value = None
    find_duplicated_routing_header = None
    validate_mcp_param_headers = None


ROUTED_TOOL_SCHEMA = {
    "type": "object",
    "properties": {
        "tenant": {"type": "string", "x-mcp-header": "Tenant-Id"},
        "limit": {"type": "integer", "x-mcp-header": "Page-Limit"},
        "exact": {"type": "boolean", "x-mcp-header": "Exact-Match"},
    },
    "required": ["tenant"],
}


class ModernMcpHandler(ResponsesWebSocketMixin, BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def _send_json(self, status, payload):
        encoded = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/mcp":
            raw_headers = list(self.headers.items())
            lower_headers = {k.lower(): v for k, v in raw_headers}
            method = body.get("method")
            self.server.mcp_requests.append((method, lower_headers, copy.deepcopy(body)))

            if self.server.legacy_mode:
                if method == "server/discover":
                    self._send_json(
                        200,
                        {
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "error": {"code": -32601, "message": "Method not found"},
                        },
                    )
                    return
                if method == "notifications/initialized":
                    self.send_response(202)
                    self.end_headers()
                    return
                if method == "initialize":
                    result = {
                        "protocolVersion": "2025-06-18",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "legacy-oracle", "version": "1.0"},
                    }
                elif method == "tools/list":
                    result = {
                        "tools": [
                            {
                                "name": "routed_read",
                                "description": "Read routed data",
                                "inputSchema": ROUTED_TOOL_SCHEMA,
                                "annotations": {"readOnlyHint": True},
                            },
                            {
                                "name": "start_job",
                                "description": "Start async task",
                                "inputSchema": {"type": "object", "properties": {}},
                                "annotations": {"readOnlyHint": False},
                            },
                        ]
                    }
                else:
                    result = {"content": [{"type": "text", "text": "legacy-ok"}]}
                self._send_json(200, {"jsonrpc": "2.0", "id": body["id"], "result": result})
                return

            # Modern 2026-07-28 validation (using official MCP 2.3 SDK when installed).
            if find_duplicated_routing_header is not None:
                dup = find_duplicated_routing_header(raw_headers)
                assert dup is None, f"Duplicate routing header: {dup}"
                route = classify_inbound_request(body, headers=lower_headers)
                assert isinstance(route, InboundModernRoute), f"SDK classifier rejected request: {route}"
                assert route.protocol_version == "2026-07-28"
            else:
                assert lower_headers.get("mcp-protocol-version") == "2026-07-28"
                assert lower_headers.get("mcp-method") == method
                assert "mcp-session-id" not in lower_headers
                meta = body["params"]["_meta"]
                assert meta["io.modelcontextprotocol/protocolVersion"] == "2026-07-28"
                assert "io.modelcontextprotocol/clientCapabilities" in meta

            assert "mcp-session-id" not in lower_headers, "2026-07-28 must not send Mcp-Session-Id"

            if method == "server/discover":
                result = {
                    "resultType": "complete",
                    "supportedVersions": ["2025-11-25", "2026-07-28"],
                    "capabilities": {
                        "tools": {},
                        "extensions": {"io.modelcontextprotocol/tasks": {}},
                    },
                    "instructions": "Modern 2026-07-28 server.",
                    "ttlMs": 60000,
                    "cacheScope": "global",
                    "_meta": {
                        "io.modelcontextprotocol/serverInfo": {
                            "name": "sdk-oracle-server",
                            "version": "2.3.0",
                        }
                    },
                }
            elif method == "tools/list":
                result = {
                    "resultType": "complete",
                    "ttlMs": 30000,
                    "cacheScope": "user",
                    "tools": [
                        {
                            "name": "routed_read",
                            "description": "Read routed data",
                            "inputSchema": ROUTED_TOOL_SCHEMA,
                            "annotations": {"readOnlyHint": True},
                        },
                        {
                            "name": "dropped_invalid",
                            "description": "Invalid x-mcp-header on number",
                            "inputSchema": {
                                "type": "object",
                                "properties": {
                                    "score": {"type": "number", "x-mcp-header": "Score"}
                                },
                            },
                            "annotations": {"readOnlyHint": True},
                        },
                        {
                            "name": "ask_input",
                            "description": "Returns input_required",
                            "inputSchema": {"type": "object", "properties": {}},
                            "annotations": {"readOnlyHint": True},
                        },
                        {
                            "name": "start_job",
                            "description": "Start async task",
                            "inputSchema": {"type": "object", "properties": {}},
                            "annotations": {"readOnlyHint": False},
                        },
                    ],
                }
            elif method == "tools/call":
                name = body["params"]["name"]
                arguments = body["params"].get("arguments") or {}
                if name == "routed_read" and validate_mcp_param_headers is not None:
                    rejection = validate_mcp_param_headers(
                        ROUTED_TOOL_SCHEMA, arguments, lower_headers
                    )
                    assert rejection is None, f"SDK rejected Mcp-Param-* headers: {rejection}"
                if name == "ask_input":
                    result = {
                        "resultType": "input_required",
                        "inputRequests": {
                            "approve": {
                                "method": "elicitation/create",
                                "params": {"message": "Confirm scope"},
                            }
                        },
                        "requestState": "state-xyz",
                    }
                elif name == "start_job":
                    result = {
                        "resultType": "task",
                        "taskId": "task-99",
                        "status": "working",
                        "createdAt": "2026-07-28T00:00:00Z",
                        "lastUpdatedAt": "2026-07-28T00:00:00Z",
                        "ttlMs": 60000,
                    }
                else:
                    result = {
                        "resultType": "complete",
                        "content": [{"type": "text", "text": f"routed:{arguments.get('tenant')}"}],
                        "isError": False,
                    }
            elif method == "tasks/get":
                task_id = body["params"]["taskId"]
                assert lower_headers.get("mcp-name") == task_id
                result = {
                    "resultType": "complete",
                    "taskId": task_id,
                    "status": "completed",
                    "createdAt": "2026-07-28T00:00:00Z",
                    "lastUpdatedAt": "2026-07-28T00:00:01Z",
                    "ttlMs": 60000,
                    "result": {
                        "resultType": "complete",
                        "content": [{"type": "text", "text": "task-99-done"}],
                    },
                }
            elif method == "tasks/cancel":
                task_id = body["params"]["taskId"]
                assert lower_headers.get("mcp-name") == task_id
                result = {"resultType": "complete"}
            else:
                raise AssertionError(f"Unexpected MCP method: {method}")

            self._send_json(200, {"jsonrpc": "2.0", "id": body["id"], "result": result})
            return

        # Scripted Responses model endpoint.
        assert self.headers.get("Authorization") == "Bearer fixture"
        self.server.model_requests.append(copy.deepcopy(body))
        messages = body["input"]
        last = max(i for i, item in enumerate(messages) if item.get("role") == "user")
        label = messages[last]["content"]
        program = self.server.programs[label]
        completed = sum(item.get("type") == "function_call_output" for item in messages[last + 1 :])
        if completed < len(program):
            step = program[completed]
            output = [
                {
                    "type": "function_call",
                    "call_id": f"{label}-call-{completed}",
                    "name": step["name"],
                    "arguments": json.dumps(step["arguments"]),
                }
            ]
        else:
            output = [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "done"}],
                }
            ]
        event = {
            "type": "response.completed",
            "response": {
                "status": "completed",
                "output": output,
                "usage": {"input_tokens": 10, "output_tokens": 10},
            },
        }
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
        self.wfile.flush()


class ModernMcpE2ETests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.home = Path(self.tmp.name) / "runtime"
        self.work = Path(self.tmp.name) / "work"
        self.clients = []
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), ModernMcpHandler)
        self.server.mcp_requests = []
        self.server.model_requests = []
        self.server.programs = {}
        self.server.legacy_mode = False
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        subprocess.run(
            [
                str(BINARY),
                "--home",
                str(self.home),
                "init",
                "--workspace",
                str(self.work),
                "--model",
                "fixture",
            ],
            check=True,
            capture_output=True,
        )
        cfg_path = self.home / "runtime.json"
        cfg = json.loads(cfg_path.read_text())
        cfg["provider"].update(
            endpoint=self.url + "/responses",
            api_key_env="RUNTIME_FIXTURE_KEY",
            reasoning_effort=None,
        )
        cfg["context"]["provider_compaction"] = False
        cfg["trusted_mcp_readonly_urls"] = [self.url + "/mcp"]
        cfg_path.write_text(json.dumps(cfg))

    def tearDown(self):
        for c in self.clients:
            c.close()
        self.server.shutdown()
        self.server.server_close()
        self.tmp.cleanup()

    def connect_client(self, *, approval_policy=False):
        c = Client(self.home)
        self.clients.append(c)
        init_params = {"protocolVersion": 1, "clientCapabilities": {}}
        if approval_policy:
            init_params["_meta"] = {
                POLICY_META: {
                    "version": 1,
                    "owner": "instance",
                    "instanceId": str(uuid.uuid4()),
                }
            }
        self.assertIn("result", c.call("initialize", init_params))
        sid = c.call(
            "session/new",
            {
                "cwd": str(self.work),
                "mcpServers": [
                    {
                        "type": "http",
                        "name": "oracle",
                        "url": self.url + "/mcp",
                        "headers": [],
                    }
                ],
            },
        )["result"]["sessionId"]
        return c, sid

    def test_end_to_end_2026_07_28_routed_headers_input_required_and_tasks(self):
        c, sid = self.connect_client()
        self.server.programs["full-modern"] = [
            {
                "name": "mcp_0_routed_read",
                "arguments": {"tenant": "caf\u00e9-corp", "limit": 10, "exact": True},
            },
            {"name": "mcp_0_ask_input", "arguments": {}},
            {"name": "mcp_0_start_job", "arguments": {}},
            {"name": "mcp_0_tasks_get", "arguments": {"taskId": "task-99"}},
            {"name": "mcp_0_tasks_cancel", "arguments": {"taskId": "task-99"}},
        ]
        reply = c.call(
            "session/prompt",
            {"sessionId": sid, "prompt": [{"type": "text", "text": "full-modern"}]},
            approve=True,
        )
        self.assertEqual(reply["result"]["stopReason"], "end_turn")

        # Invalid x-mcp-header tool was dropped from the model's tool definitions.
        offered = {t["name"] for t in self.server.model_requests[0]["tools"]}
        self.assertNotIn("mcp_0_dropped_invalid", offered)
        self.assertIn("mcp_0_routed_read", offered)
        self.assertIn("mcp_0_tasks_get", offered)
        self.assertIn("mcp_0_tasks_cancel", offered)

        # Readonly calls (routed_read, ask_input, tasks_get) ran without permission prompts;
        # mutating calls (start_job, tasks_cancel) requested permission!
        prompted_tools = [
            cb["params"]["toolCall"]["rawInput"]["tool"] for cb in c.callbacks
        ]
        self.assertEqual(prompted_tools, ["start_job", "tasks/cancel"])

        # Inspect outputs received by the model.
        outputs = [
            json.loads(item["output"])
            for item in self.server.model_requests[-1]["input"]
            if item.get("type") == "function_call_output"
        ]
        self.assertEqual(outputs[0]["content"][0]["text"], "routed:caf\u00e9-corp")
        self.assertEqual(outputs[1]["resultType"], "input_required")
        self.assertEqual(outputs[1]["requestState"], "state-xyz")
        self.assertEqual(outputs[2]["resultType"], "task")
        self.assertEqual(outputs[2]["taskId"], "task-99")
        self.assertEqual(outputs[3]["status"], "completed")
        self.assertEqual(outputs[3]["result"]["content"][0]["text"], "task-99-done")
        self.assertEqual(outputs[4]["resultType"], "complete")

        # Verify wire sequence had no initialize / notifications/initialized and proper base64 Mcp-Param.
        methods = [m for m, _, _ in self.server.mcp_requests]
        self.assertEqual(
            methods,
            [
                "server/discover",
                "tools/list",
                "tools/call",
                "tools/call",
                "tools/call",
                "tasks/get",
                "tasks/cancel",
            ],
        )
        routed_headers = self.server.mcp_requests[2][1]
        expected_tenant = f"=?base64?{base64.b64encode('café-corp'.encode()).decode('ascii')}?="
        self.assertEqual(routed_headers.get("mcp-param-tenant-id"), expected_tenant)
        self.assertEqual(routed_headers.get("mcp-param-page-limit"), "10")
        self.assertEqual(routed_headers.get("mcp-param-exact-match"), "true")

    def test_approval_binding_distinguishes_2026_07_28_from_legacy_protocol(self):
        self.server.programs["bind-check"] = [{"name": "mcp_0_start_job", "arguments": {}}]

        c1, sid1 = self.connect_client(approval_policy=True)
        c1.call(
            "session/prompt",
            {"sessionId": sid1, "prompt": [{"type": "text", "text": "bind-check"}]},
            approve=False,
        )
        modern_key = c1.callbacks[0]["params"]["toolCall"]["_meta"][POLICY_META]["key"]

        self.server.legacy_mode = True
        c2, sid2 = self.connect_client(approval_policy=True)
        c2.call(
            "session/prompt",
            {"sessionId": sid2, "prompt": [{"type": "text", "text": "bind-check"}]},
            approve=False,
        )
        legacy_key = c2.callbacks[0]["params"]["toolCall"]["_meta"][POLICY_META]["key"]

        self.assertNotEqual(modern_key, legacy_key)


if __name__ == "__main__":
    unittest.main(verbosity=2)
