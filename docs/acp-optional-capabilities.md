# Native ACP capabilities and authority

The production wire profile remains ACP v1. It supports load with replay, resume without replay, close, delete, list, permission modes/config options, embedded resource context and resource links. Prompt images/audio depend on the configured provider. Local stdio MCP requires explicit host-command trust; HTTP MCP is supported in the default restricted profile.

Resource links and embedded resources retain their original prompt blocks for
replay. References do not automatically fetch URLs or open files; supplied binary
resources are retained without claiming that a text model decoded them. The
runtime does not expose client filesystem or terminal callbacks; its file tools
operate inside the agent's granted workspace.

## Tool identity for permission decisions

Initialization advertises
`agentCapabilities._meta["com.microsoft.amplifier.tool"] = {"version":1}`.
For each live execution permission request, the engine supplies the same identity
on the preceding `session/update` tool-call announcement and on
`session/request_permission.params.toolCall`, under
`_meta["com.microsoft.amplifier.tool"]`:

```json
{"version":1,"kind":"builtin","name":"workspace_write"}
{"version":1,"kind":"mcp","name":"observe","server":"minecraft"}
```

`server` is present only for MCP. Identity comes from the resolved engine tool
registry, never from model arguments. The enclosing `sessionId` and `toolCallId`
bind it to that active call. The permission request also preserves the announced
title and raw input. Its ACP `kind` is `other`, as in earlier versions; the
announcement carries the call's kind. Native computer actions use builtin identity
`computer`; their configured MCP environment does not turn them into ordinary
MCP approvals. Their explicit approval and safety checks remain in effect.

A client using this capability validates its selected ACP peer, session and
active announcement. Missing, unsupported or conflicting identity is not a reason
to fall back to argument-based approval. Advertising metadata is not independent
proof of trust in an arbitrary peer. Replay and observational status cards do not
grant permission and need not carry this live-request identity.

The existing MCP `rawInput` envelope remains `{server,tool,arguments}`. Builtin
`rawInput` remains the supplied arguments; the engine validates them against the
offered builtin schema before requesting approval or performing effects. Invalid
arguments produce a failed tool result so the model can correct them within its
existing budgets. A request for a name the session does not list is answered the
same way, with no announcement and no permission request: the result names any
listed tool that differs only by its `mcp_<index>_` prefix, never the requested
name, and the engine does not resolve the name itself. Free-form data remains free where the schema allows it; this
does not impose Runtime's builtin schema restrictions on MCP tools. Session modes,
workspace boundaries and endpoint-specific MCP authorization are unchanged.

## Optional host-owned approval rules

An installed Agent Instance may negotiate `com.microsoft.amplifier.approval-policy`
version 1 in the initialize request's `_meta`:

```json
{"com.microsoft.amplifier.approval-policy":{"version":1,"owner":"instance","instanceId":"5c910f4d-8e18-4bb4-b55c-877a1bb36373"}}
```

Runtime replies in initialize result `_meta` with the same namespace and
`{"version":1,"owner":"instance","producer":"microsoft.amplifier-constellation-runtime","reusableRequests":true}`.
Absent, unsupported or malformed negotiation leaves the earlier wire behavior
unchanged. This is an agreement with the selected, authenticated installation
host; a UUID or a peer's advertised capability is not independent proof of trust.

For a supported live execution request, Runtime adds the same descriptor to
the tool announcement and permission request at `toolCall._meta` under that
namespace. The descriptor contains `version`, the negotiated `producer`, a
lowercase SHA-256 `key`, a bounded `description`, `allowOptionId:"allow_once"`
and `authorityLifetime:"request"`. Instance may offer its own revocable
“Always allow this” rule and answer each matching current request with that
request's existing Allow once option. Runtime never stores or reuses a grant.

For built-in workspace and computer tools, the matching scope is exact: the
resolved tool and input schema, exact arguments (including written content or
command arguments), working folder, current granted roots, permission mode and
execution limits. File aliases resolve through the existing resource path
resolver. Saving `artifact:"latest"` binds the actual saved artifact bytes, not
the word “latest”. Changing those bytes asks again. For MCP tools, a remembered
rule is tool-wide (`argumentScope:"any"`): it matches any call to that
registered MCP tool with any arguments, while still pinning the actual
configured connection (URL, effective headers, extra TLS trust and negotiated
MCP protocol, or stdio command, arguments, explicit environment and working
folder), the original MCP tool name, input schema, `readOnlyHint`, and current
workspace policy/mode. Server labels, registry aliases, tool descriptions and
display prose do not define authority, and remote server behavior changes are
not detectable from static metadata alone. Native computer requests additionally
bind their configured environment and exact actions and safety checks. To identify a rule when reviewing or revoking it, the
description includes only a bounded relative target path, command executable
basename or registered MCP tool name. It omits absolute workspace paths,
written content, command arguments, endpoints and credentials. Descriptions
are plain display text, never matching authority; the complete scope is bound
by its domain-separated digest.

Keys do not include chat, call or Instance IDs, so the host can remember the
same scope across its agent's chats. The host must also bind rules to its
selected trusted engine, current caller/delegation and installation policy.
An engine's key is not portable authorization for another agent. The digest
describes the configured action, not a filesystem lease, remote server
immutability or a promise that a command's effect cannot change over time.
Unsupported or unresolved scopes offer the original one-time choices only.

Schema validation, read-only mode, workspace and OS boundaries, command-network
policy, tool/model budgets and cancellation remain enforced. The selected
engine still accepts only the current `allow_once`; a host-only Always option
must be translated, never forwarded as new engine authority. Later revocation
affects future requests and does not undo an already accepted action. All
official provider backends, including Copilot, use this same Rust permission
boundary; Copilot SDK tool hooks remain deny-only. These additions do not add
an engine policy store, an automatic-approval mode or a shared provisioning
service.

## Session model and reasoning choices

The standard `session/set_config_option` method accepts `model` (category
`model`) and, when configured, `reasoning_effort` (category `thought_level`).
New, load and resume return the current values in `configOptions`. A successful
change returns the full option list and emits `config_option_update`.
The existing `mode` option continues to govern tool permissions independently.

By default the only model choice is the installation's configured model. An
owner can add `model_options` to `runtime.json`, alongside `provider`:

```json
{
  "model_options": [
    {
      "model": "gpt-6.2-sol",
      "name": "Sol",
      "reasoning_effort": "medium",
      "reasoning_efforts": ["low", "medium", "high"]
    },
    {
      "model": "gpt-6-luna",
      "name": "Luna",
      "reasoning_effort": "low",
      "reasoning_efforts": ["low", "medium"]
    }
  ]
}
```

The default model entry and effort must match `provider.model` and
`provider.reasoning_effort`. These are explicitly configured choices, not model
discovery or a claim of account entitlement. All choices use the same configured
endpoint, account selector, provider capabilities and permission policy. No
client can provide a new endpoint or credential. Include `default` in a model's
`reasoning_efforts` only to allow omitting the provider reasoning parameter; this
differs from the explicit effort `none`. An empty list exposes no reasoning
control. Invalid, duplicate or unsupported configuration is rejected at startup.
Each choice passes the same [model policy](providers.md#a-model-the-catalog-does-not-list-yet)
as the default model, including the owner's `allow_unverified_model` opt-in.

An explicit choice is saved per session and survives close, process restart and
load/resume. A new session still uses installation defaults. Other connections
resolve the latest durable choice when admitting their next turn. Changes during
an active turn are rejected, including across processes. Unknown values leave
the choice and permissions unchanged. Model changes select the new model's
configured default effort; reasoning changes affect only the current model.

Model changes accept empty, plain-text, settled tool-call/output, and non-signed
same-provider assistant histories. Opaque or signed reasoning, compaction items,
foreign provider continuation, unpaired tool calls, user media, active
(uncompacted) tool images, or unknown item shapes refuse a model change with a
remedy to keep the model or explicitly start a new session. Saved history in
SQLite is never rewritten or deleted; on chat-completions-compatible routes,
plain-text `reasoning`/`reasoning_content`/`thinking` fields produced by an
earlier model are omitted from outbound wire requests to the new model. Saved
input uncertainty and original observations are retained. Reasoning changes keep
the same model binding.
If an owner removes a saved option or changes its provider route/account
configuration, that session fails visibly rather than silently falling back.
Restore the option/configuration to continue it. Older runtimes do not understand
the saved choice and their provider binding check refuses a different model;
downgrading is not a model migration.

Tests use real ACP subprocesses with a deterministic local provider. They cover
durability, current-call exclusion, connection isolation, unchanged configuration,
text retention and refusal of opaque history. Real provider acceptance remains
specific to the configured model/account.

## Workspace roots

`sessionCapabilities.additionalDirectories: {}` is advertised. A session's effective filesystem roots are its `cwd` plus the explicitly requested `additionalDirectories`. Relative paths always start at `cwd`.

The installation owner can configure `additional_workspaces` as an allowlist of existing absolute directories. A client can request additional roots inside the primary configured workspace or this allowlist. The runtime rejects roots outside that allowlist, runtime/credential exposure, relative paths and redirected grants. Merely adding a directory to the configuration does not give every session access to it.

New, load and resume construct fresh, connection-local grants. Omitting the field or sending `[]` activates no additional directories. Stored messages, persona text and previous session grants cannot re-enable access. Separate clients connected to the same saved conversation may have different current root grants.

File operations use directory capabilities and preserve symlink/hard-link checks. Linux commands bind only granted roots into bubblewrap; macOS Seatbelt rules use that root list; native Windows grants a fresh AppContainer SID to those roots and removes its ACL entries during cleanup. System executable/read paths remain available to the command executor, without host home, credentials or networking. The primary configured workspace is an installation limit, not an implicit grant to its sibling projects when the session `cwd` selects a subfolder.

## Structured input

The runtime reads `clientCapabilities.elicitation.form` during initialization. Only an explicit non-null capability object enables its `user_input` model tool. That tool supports small forms containing text, choices, numbers and booleans, delivered with standard `elicitation/create`, a session ID and a tool call ID.

Replies are validated against the generated schema. Decline/cancel values are discarded; an accepted answer with missing required fields, wrong types or unoffered choices is rejected. Requests belong to the receiving ACP connection and use its request cancellation mechanism. Answers provide task information, never permission to perform an operation. Clients without form support continue through ordinary conversation. URL-based authentication elicitation is not implemented; forms must not request credentials.

## Optional client system instructions

`allow_client_system_prompt` defaults to `false`. The installation owner must enable it explicitly for a client allowed to append system-level instructions. When enabled, the runtime advertises the preview `sessionCapabilities.systemPrompt` marker and accepts only `{"mode":"append","content":[{"type":"text","text":"..."}]}`. Override mode and non-text blocks are rejected before creating or loading a session. The runtime's own instructions remain present.

The appended instructions are connection-local. Reconnects must send them again; omission uses the installation's default instructions. They are not stored as user conversation messages. This option is separate from persona files, ordinary context blocks, local MCP process authority and filesystem root grants. A remotely reachable ACP service should leave it disabled unless every client using that runtime connection has the required authority.

## Completed public commentary

Clients may opt in to `com.microsoft.amplifier.message.completion` version 1 through ACP capability metadata. For OpenAI Responses streams, a completed assistant output item emits a bounded text-completion receipt. This lets a conversation adapter post a whole public contribution while later work continues. Private reasoning is never included. The receipt is emitted only when the provider’s completed snapshot matches the streamed text; it does not claim task completion.

Ordinary ACP clients continue to receive the same text chunks and final prompt result. Other providers retain their existing output behavior; adapters must not infer completion from pauses or partial text. See the [conversation delivery contract](https://github.com/microsoft/amplifier-constellation/blob/main/crates/acp-connection/docs/public-speech.md).

## Protocol version and transport

The production handler implements [ACP v1](https://agentclientprotocol.com/protocol/v1/session-setup). A v2 initialization request receives the supported v1 response; a client can continue if it supports v1, or reconnect with a v1 initialization to negotiate v1-specific capabilities. No v2 support is advertised.

Adding v2 requires a separate negotiated handler, not a changed version number. The documented differences include acceptance-only prompt replies, foreground state notifications and failures after acceptance, IDs/upsert semantics for messages/tool calls, a changed permission envelope, new initialization capability shape, resume-with-replay replacing load, config options replacing modes, and removal of client filesystem/terminal callbacks. The existing engine's completed-turn result cannot be relabeled as a v2 prompt-acceptance result. A v2 implementation would need its own handler and conformance checks.

The native executable uses standard ACP stdio. Agent Instance's authenticated WebSocket tunnel remains the explicitly named `agent-instance.wss/1` transport with a standard stdio attach bridge. The upstream [Streamable HTTP/WebSocket transport RFD](https://agentclientprotocol.com/rfds/streamable-http-websocket-transport) is separate from this runtime's stdio transport contract. The RFD's HTTP/2, connection/session header routing, connection/session SSE streams and termination behavior are not implemented by this runtime. The existing tunnel must not be described as that RFD's complete implementation.

## Validation

The local protocol suite covers actual granted-root reads, another session's denial, revoke-on-resume, rejected roots, optional system instruction delivery/removal, explicit form capability negotiation and answer validation. Rust boundary and command tests exercise additional roots and denial outside the current root set. Windows has a native child-process test for access, revocation, and exact ACL restoration across multiple roots.

The `--trusted-local-client` profile permits the client-provided stdio MCP
programs required by the upstream v1 TCK. The restricted default intentionally
disallows those programs, so it is a policy-limited profile rather than a claim
of full v1 conformance. Protocol fixture results do not establish actual provider
quality. Use [validation](validation.md) and the source's applicable CI checks
for reproducible verification; old release test counts are not a current verdict.
