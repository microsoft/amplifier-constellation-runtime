# The native execution boundary

For ACP clients, hosts, tools and provider integrations using Constellation Runtime.
The promise: this standalone engine carries supported interactions through its
model/tool loop and retains inspectable execution evidence. It can supply the
execution inside an [Agent Instance](https://github.com/microsoft/amplifier-constellation/blob/main/contracts/agent-instance.md);
the agent's outward boundary does not prescribe this loop or session layout.

**Example:** A client loads an existing session, adds a correction and receives
ordered response and tool events. A tool outcome retained before a disconnect
remains available on reload; replay displays the record rather than executing it.

## Local commitments

1. **Own the engine loop.** Runtime calls its configured provider directly and
   translates responses into ACP content, tool activity and terminals. Ordinary
   stdio ACP does not require Instance or another agent framework. Optional
   configuration, media, steering and helper behavior are advertised separately
   in the [ACP interface](../docs/acp-optional-capabilities.md).
2. **Keep one writer for a session.** A runtime home stores independent sessions.
   Session execution locks protect history and effects; supported independent
   sessions may run concurrently. Foreground execution belongs to its ACP
   connection. Saved history alone is not a background scheduler; see
   [execution and recovery](../docs/architecture.md#foreground-execution-and-recovery).
3. **Retain provider identity and evidence.** Session history records public
   messages, tool intents/results and private provider continuation separately.
   Model working windows and history queries use the supported
   [context interfaces](../docs/context.md). A model or provider change follows
   [provider identity](../docs/provider-identity.md) and the declared history
   restrictions; opaque state is not silently translated.
4. **Enforce the native tool boundary.** Workspace tools use their configured
   filesystem capability; commands use the selected platform isolation. MCP
   credentials and trust attach to exact configured endpoints. Trusted local
   client mode is a separate capability to start programs, not ordinary workspace
   permission. [Runtime boundaries](../docs/architecture.md) and
   [platforms](../docs/platforms.md) own the precise enforcement and limitations.
5. **Keep helpers independently usable.** Decision, assessment, watch and
   continuation commands expose their own typed inputs and outputs. They can be
   used without replacing an installation's chosen engine. Their advice does not
   create a second owner of domain execution.
6. **Keep provider transport and generation choices deliberate.** Select
   provider, model, account route and transport explicitly; validate declared
   capabilities per route rather than inferring support from names, and fail
   clearly instead of silently downgrading, switching credentials or billing
   routes, or falling back to a retired transport. Native OpenAI generation
   targets supported GPT-6-and-later models through Responses WebSockets,
   including native steering, to carry ordered input during ongoing work; older
   GPT generation execution and HTTP/SSE generation fallback remain retired from
   that path and are not revived (including under explicit unlisted-model
   opt-in). HTTP continues to serve setup, discovery, files and other
   non-generation operations. This policy neither retires specialized image,
   audio or decision models nor promises support for every future model,
   Azure/subscription route or compatible gateway; Azure deployments,
   subscriptions and compatible gateways require their own tested route records.
   Other providers use their supported transports and negotiated input fallback
   at the next legal model-call boundary. Preserve meaningful reasoning and
   cost/speed choices, and retire obsolete branches with explicit setup or
   migration actions while keeping historical sessions inspectable. Concrete
   catalogs, route rules and wire mechanics live in
   [provider documentation](../docs/providers.md) and the
   [steering design](../docs/steering-design.md).

The umbrella's [contract map](https://github.com/microsoft/amplifier-constellation/blob/main/contracts/README.md)
owns shared behavior, including the [Tool boundary](https://github.com/microsoft/amplifier-constellation/blob/main/contracts/tool.md)
for independent helpers. Its [engine compatibility](https://github.com/microsoft/amplifier-constellation/blob/main/contracts/engine-compatibility.md)
and applicable [ACP hosting profile](https://github.com/microsoft/amplifier-constellation/blob/main/contracts/profiles/acp-hosting.md)
remain authoritative for shared protocol, compatibility, selection and
hosted-session commitments. This agreement defines the native implementation's
local responsibilities, including its provider transport and generation policy.

**Check:** Run an actual ACP client through session load, model/tool execution,
correction and disconnect. Inspect retained history and actual tool effects.
Exercise competing session writers, denied workspace/MCP operations, retired or
unsupported provider/model/transport combinations (confirming clear migration
errors and inspectable historical sessions without silent fallback) and
unsupported history combinations. Qualify the exact configured route separately
from protocol fixtures using [validation](../docs/validation.md).

**Left open:** Models/providers within declared support, product UX and optional
host services. Runtime neither owns platform conversation membership nor accepts
a domain task merely because a prompt or helper command completed.
