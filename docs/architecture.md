# Spectrum architecture v0.1

Status: a proposal, partly implemented; [the roadmap's status](roadmap.md#status) records how far. Horizon, Photon, the runtime, observation and contracts are crates. `ObservationRef` belongs to Spectrum contracts; Canvas re-exports the same type. Window selection, OCR, accessibility and masking are shared with Canvas. `spectrum mcp` runs a session with motion history, conservative filmstrip masking, explicitly enabled input and cancellable response waits without Canvas, and optionally calls the Canvas workspace over its authenticated local API. The Windows main-branch ordinary targetless startup permits bounded window discovery and requested one-shot capture of every connected display; input remains separate. Local MCP and provider fixtures cover specific scenarios, while complete masking, mixed-DPI behavior, general task reliability and installed-host exposure remain unverified. `getrandom` 0.3 (MIT OR Apache-2.0) supplies per-process reference nonces; it is also used by Canvas for local API tokens. Prism, Constellation, Echo, Lens and an SDK are not separate crates; the observed-object tracker (Constellation work) is in the runtime crate, and each runtime session owns its tracks, which end with the session ([Phase 3](phase3-perception-design.md#ownership-and-release)). A standalone shared runtime service is not implemented.

## Dependency direction

```text
Universe Desktop / other LLM hosts
        ↓
MCP / SDK / CLI
        ↓
Spectrum runtime (sessions & resources)
        ↓
Lens (queries/metrics) | Echo (recent timeline)
        ↓
Constellation (observed tracks & spatial relations)
        ↓
Prism (perception) | interaction dispatch
        ↓
Photon (frame pipeline, render, compute, codec)
        ↓
Horizon (platform surfaces, windows, input)
        ↓
OS / GPU / native drivers

Any harness (including Universe Desktop) → MCP / SDK / CLI → Canvas workspace service → Spectrum runtime (required; live surface optional)
Canvas workspace service ↔ Canvas viewer app (human editing)
Canvas workspace service → knowledge layer (artifact handoff)
```

Arrows indicate permitted logical dependencies, not a mandatory synchronous data path. Spectrum is a computer observation and interaction runtime for general agent tasks and visual QA; it does not depend on Desktop, Canvas, or the knowledge layer. Dynamic switching attaches one window or one explicitly selected display at a time. The Windows display path lets an agent navigate the chosen monitor, including its desktop shell; it is a full-display input surface and does not isolate other applications. Complete simultaneous multi-window and multi-app control is planned in the [current priorities](roadmap.md#current-priorities). Canvas is an independent product that always runs on a Spectrum session; only the live surface is optional (see [Canvas extension boundary](#canvas-extension-boundary)). Harnesses, including Universe Desktop, control Canvas through the same interfaces; the Canvas viewer is a standalone app, not embedded in Universe Desktop. Horizon and compute implementations are selected independently; Photon does not own window lifecycles.

### Attention-guided observation (proposal)

Spectrum's purpose is to help an agent understand visual information, including structure and change over time. Compression is a possible transport optimization, not the objective: retain a lossless current-frame and crop path, and keep derived observations linked to their source and coordinate space. Structured results and images are complementary; no derived description is a complete reconstruction of pixels, hidden UI, DOM, or application intent.

For an authorized task, a future observation policy can retain broad spatial context while allocating more detailed or more frequent analysis to relevant regions. Possible signals include an explicit person-pointed location, the task's question, newly changed areas, information density, unexplored areas, and low-confidence observations. These signals are candidates, not a fixed ranking or claims of a complete human-vision model. A selected focus is not necessarily the geometric center of the screen, and multiple regions can matter. When relevant context is missing or uncertain, expand observation or report the gap rather than silently downsampling away evidence. A person's pointer and the agent's interaction cursor are distinct sources; a pointer is not consent to capture outside the authorized surface.

The policy must preserve source frame or observation references, physical-coordinate transforms and capture times for each region; independently captured tiles or regions are not assumed simultaneous. Analysis frequency, region selection and confidence are reported as observation metadata, not promoted to ground truth. Pixel access, privacy masking, quotas, cancellation, frame expiry and explicit input leases remain unchanged. Evaluate task success and accuracy together with latency, image bytes and model cost before claiming a benefit. Current crops, tile diffs and bounded history are building blocks; automatic attention ranking, semantic understanding and adaptive sampling are not implemented by this proposal.

### Runtime scope grant gap

For the ordinary targetless MCP path, main enables requested overviews of all connected displays and window discovery at startup without a separate grant protocol; no capture happens until a tool call. Input remains separately enabled. Read-only Codex and Claude fixtures exercised overview and target observation, and a Codex fixture exercised an input interaction. The change is not installed in the registered host and does not establish general task reliability or task-scoped authorization. The host-control discussion below describes a separate experimental path and is not a prerequisite for the default overview.

The default standalone MCP process receives its scope kind at startup. An experimental opt-in `--host-controlled` mode accepts begin/end requests from its trusted stdio parent, with no model-facing grant tool; see the [host control contract](contracts.md). It provides a building block for a purpose-built host that authenticates the user's task authorization, but the channel does not itself establish user intent. The ordinary installed Codex and Claude hosts have not been shown to send these requests. Earlier targetless installations could not grant a first window without restart; the new default overview path above does not require a host grant. A host integration must bind authorization to its session, end it explicitly, and avoid per-read prompts within that scope. A selected window must not become desktop scope, and input is controlled by its own startup capability. Screen text and model-generated tool arguments alone cannot establish authorization. The core remains independent of Canvas and provider credentials. MCP tool annotations are hints and do not themselves enforce authorization ([MCP annotation guidance](https://blog.modelcontextprotocol.io/posts/2026-03-16-tool-annotations/)).

The intended experience is that the user names the application in conversation and the LLM finds and selects it, including through mouse interaction when appropriate. The person is not expected to use a separate window picker for each task. Any integration must preserve that experience while carrying the relevant user authorization to Spectrum; merely accepting a model-generated selector as proof of authorization would leave the provenance problem unresolved. Input remains a separate startup capability; the standalone Codex/Claude installer includes `--allow-input` by default, and `-AllowInput:$false` keeps a registration read-only. Before input, the server still requires an attached window or explicitly selected display and an explicit interaction lease. Display attachment is Windows-only, requires display capture and input startup capabilities, and lets the foreground/topmost applications on that monitor receive input; it does not narrow the desktop to one app.

A local no-op MCP probe in a fresh Codex CLI session observed protocol `2025-06-18` and advertised form and URL elicitation capabilities. A later repeat recorded metadata keys only: the tool call carried `sessionId`, `threadId`, `callId`, `itemId`, `windowId`, `progressToken` and `x-codex-turn-metadata`; the latter contained turn and session identifiers, model, sandbox and trigger-related keys. No values or user prompt were recorded. These identifiers could help bind a future grant to a host session, but do not by themselves say which surface the user authorized. The probe did not request elicitation or receive user input. Advertising this capability does not show that Codex can pass an existing user task authorization to the server, and elicitation must not be assumed to satisfy the no-per-read-prompt requirement. Claude was not probed after its weekly-limit result. The probe makes no persistent MCP registration.

A subsequent [synthetic elicitation probe](../scripts/qa-codex-elicitation.py) used an ephemeral custom Codex app-server client and a no-op MCP server. With `approvalPolicy: on-request`, an MCP form request reached the custom client with the expected server and thread identifiers; its scripted fixture response returned to the server and the turn completed. With `approvalPolicy: never`, the tool completed but the host received no form request and the server received `decline`. The scripted response was not a person's consent; no screen was selected or scope granted. This demonstrates a possible one-time host interaction under one policy, not that Codex Desktop or Claude presents it, that it transfers the user's existing task authorization without an additional prompt, or that a live Spectrum grant is implemented.

A separate [Claude synthetic probe](../scripts/qa-claude-elicitation.py) used a temporary CLI configuration, a no-op MCP server and an invocation-local Elicitation hook. The hook answered a form with a fixture value, which the server received. Directly invoking that same fixture hook with fabricated input also produced its fixture answer. This demonstrates the hook mechanism, not user authorization: this particular hook trusts its input and a local caller can replay its input shape. It does not establish that all possible hooks lack stronger authentication. No Spectrum scope, real screen or persistent configuration was involved. The documented [Claude hook interface](https://code.claude.com/docs/en/hooks#elicitation) supports scripted answers, but does not by itself bind a user task to a scope grant.

The standalone Spectrum stdio loop previously treated JSON-RPC responses as requests and replied with method-not-found. It now ignores unsolicited responses, with a process-level test checking that forged scope claims do not change targetless scope. It still has no server-initiated request table or response routing and cannot issue an elicitation and consume its response today. A real implementation would also need request correlation, cancellation and disconnect handling, bounded pending state, scope and input separation, and validation of the host's response before any grant; the synthetic probe implements none of that in Spectrum.

Upstream Codex app-server source describes optional caller-supplied turn metadata and a separate MCP metadata projection ([turn parameters](https://github.com/openai/codex/blob/main/codex-rs/app-server-protocol/src/protocol/v2/turn.rs), [MCP metadata projection](https://github.com/openai/codex/blob/main/codex-rs/core/src/turn_metadata.rs)). This suggests a possible route for a custom host to pass task-scoped context, but does not demonstrate that the installed Codex desktop supplies such a grant, that the values have the required provenance, or that Claude supports it. No grant is inferred from metadata or implemented on this basis.

A local [app-server metadata probe](../scripts/qa-codex-appserver-metadata.py) used an isolated ephemeral thread, a no-op stdio MCP server and a synthetic marker rather than any surface or user task. A custom client supplied the marker in experimental `responsesapiClientMetadata`; the MCP call received it under `x-codex-turn-metadata`. In a second turn of the same thread the client sent an empty metadata object and instructed the model to put an identically shaped marker in the tool arguments. The server observed that marker only in arguments, not in the host metadata; both turns completed. This checks one separation on the installed version, not all injection paths or that ordinary Codex Desktop or Claude sends authorized target details. The metadata is caller supplied, is not a signed user consent, and must not itself grant access; provenance, scope binding, expiry, revocation and the actual host integration remain unresolved.

The documented Codex [`UserPromptSubmit` hook](https://developers.openai.com/codex/hooks) receives the prompt, session ID and turn ID. An MCP-tool hook can pass event fields to an already-connected server; plugin hooks require review and trust, and missing or unavailable hook tools do not block the turn. This is another candidate for investigating host-to-runtime scope, not an authorization mechanism by itself: normal model tool calls could supply similar arguments, a `Stop` hook can generate a continuation treated as a user prompt, and the documentation does not establish an authenticated hook-origin distinction at the server. The hook route has not been tested on the installed client or checked for Claude compatibility. Do not grant scope merely because a call contains a prompt or a claimed hook event.

An inspection of the upstream Codex `main` branch found that the [hook dispatcher](https://github.com/openai/codex/blob/main/codex-rs/hooks/src/engine/dispatcher.rs) passes no extra metadata to ordinary configured handlers, while the [MCP hook executor](https://github.com/openai/codex/blob/main/codex-rs/core/src/hook_mcp_executor.rs) adds a `threadId` before dispatch. The earlier installed-client probe also observed `threadId` on an ordinary model tool call. This source inspection suggests that the thread ID alone cannot authenticate hook origin; it is not a pinned release or a wire-level comparison on the installed client, and other metadata paths were not ruled out.

The local `codex --version` reported `codex-cli 0.160.1`, and `codex features list` reported `hooks` stable and enabled. Both commands warned that the current sandbox denied creation of PATH aliases under the user's Codex temporary directory; they still exited successfully. This is feature availability only: no hook was installed, trusted, invoked, or authenticated by this check.

A [synthetic hook provenance probe](../scripts/qa-codex-hook-provenance.py) was prepared to compare request metadata keys from a temporary no-op hook and a model call, without any surface access or scope grant. It uses a one-invocation hook-trust bypass solely for its freshly generated, inspectable no-op fixture and does not alter persisted hook trust. Under the current workspace-write sandbox, Codex failed to open its user state database and initialize its app-server client with OS access denied; neither the hook nor the model call reached the probe. The attempt therefore provides no hook-origin evidence. The `python` shim also lacked a configured version, so the attempt used the installed Python executable directly.

An elevated isolated run started Codex but did not invoke the temporary project hook, while the ordinary model call reached the no-op server. A second run supplied the same synthetic hook in an invocation-local config override: one hook call and one model call arrived. On that run the hook's `_meta` keys were `progressToken` and `threadId`; the model call also had `callId`, `itemId`, `sessionId`, `windowId` and `x-codex-turn-metadata`. The client emitted a separate MCP authentication warning whose server was not identified. These are observed key sets for this specific `codex-cli 0.160.1` probe, not a documented authentication contract: absence or presence of keys must not authorize a scope, and actual grant delivery, spoof resistance, other client versions and Claude remain unverified. The temporary hook trust bypass was limited to this no-op probe; no persistent registration or scope changed.

With the same no-op hook configured but its tool placed in `disabled_tools`, a separate elevated run initialized the server and observed zero hook calls. The hook can run before server readiness and this probe did not establish ordering, so the outcome does not prove whether a disabled model-facing tool can or cannot be called by a hook. No scope was granted, and no persistent configuration was changed.

A later readiness-controlled comparison used `PreToolUse` on a separate exposed no-op tool: both runs delivered that triggering call to the initialized server. With the hook target enabled, the hook target was also called once; with that target in `disabled_tools`, it was not called. This removes the obvious server-startup ambiguity for this `PreToolUse` fixture on Codex CLI 0.160.1. It does not test `UserPromptSubmit` after startup, prove other tool-hiding mechanisms, establish authenticated provenance, or cover Claude. The temporary no-op fixture used the same per-invocation hook-trust bypass and did not change persistent configuration.

An attempted two-turn `UserPromptSubmit` control using [an isolated app-server client](../scripts/qa-codex-hook-turns.py) confirmed its no-op MCP server was available before turn two, but even the enabled-hook control produced no hook call in either turn. The cause was not established; no hidden-tool comparison was run and no conclusion about `UserPromptSubmit` after startup follows from this attempt.

The client was then changed to set `bypass_hook_trust` in the temporary `thread/start` configuration, as supported by the upstream [app-server configuration manager](https://github.com/openai/codex/blob/main/codex-rs/app-server/src/config_manager.rs). With the probe tool enabled, `UserPromptSubmit` invoked it on both turns, including after the first turn had independently reached the server. With the tool in `disabled_tools`, hook start and completion events occurred but no probe call arrived in either turn. This checks one initialized local Codex CLI 0.160.1 setup; it does not establish an authenticated hook origin or other hiding mechanisms, and the earlier failure's exact cause remains unproven. Only the synthetic ephemeral thread bypassed hook trust; no persistent hook trust, MCP registration, or observation scope was changed.

A separate [command-hook probe](../scripts/qa-codex-command-hook-provenance.py) tested a temporary `UserPromptSubmit` handler with a synthetic prompt and no Spectrum access. The configured hook received the documented JSON fields; running the same handler directly with a copy of that synthetic JSON produced an identical handler record. This demonstrates that those fields alone cannot authenticate the invocation or grant scope. It does not rule out a separately authenticated host channel or prove anything about a protected parent-process identity. The one-invocation trust bypass applied only to the temporary fixture, and no persistent hook was installed. The [hook documentation](https://developers.openai.com/codex/hooks.md) describes the command's standard-input JSON and user-prompt fields, not a scope-authorization credential.

## Canvas extension boundary

Spectrum is display observation. Canvas is the observed area plus drawing, collaboration and deliverable output, running on top of Spectrum. A blank canvas is a Spectrum session with no attached surface. Spectrum does not depend on Canvas.

Spectrum provides to Canvas (through SDK/IPC):
- session lifecycle, permissions, quotas and cleanup, including sessions without a surface
- live surface textures with explicit transforms and reported freshness and dropped frames
- `ObservationRef` resolution, reporting unresolved or expired references
- input leases, only when interaction mode is explicitly entered

Canvas owns authored objects, drawing, collaboration state, revisions and handoff. Canvas scene operations are exposed to harnesses through the same CLI/SDK/MCP interfaces, served by a Canvas workspace service beside the Spectrum runtime and not by the runtime itself (proposed). Universe Desktop is one client; the human-facing viewer is a standalone app. Canvas depends on the Spectrum runtime, never the reverse. Changes made by the human in the viewer reach harnesses by revision-based polling (changes since revision N); push notification is optional where a harness supports it. An authored artifact stays renderable by the knowledge layer without Spectrum.

Conversation backend: Canvas chat and voice talk to a backend through a connector interface. Standalone use configures a provider connector with the user's API key; harness use configures a connector that relays to a connected harness. Connectors live on the Canvas side (built in first, opened to plugins later). Voice is a capability of a provider connector: the provider's voice API does recognition, the answer and synthesis, and Canvas only captures the microphone, sends the audio and plays the reply; there is no separate speech engine. A harness relay is text only. The Spectrum runtime holds no LLM session, provider configuration or API key. API keys are kept in the OS credential store and never in artifacts, events, logs or the Spectrum runtime.

## Responsibilities and ownership

| Module | Owns | Does not own |
|---|---|---|
| Horizon | surface lifecycle, capture source, [opt-in D3D11 window texture output](platforms.md#windows-gpu-texture-output), bounded platform readback queues, launch/attach, input backend, capability discovery | runtime frame history or scene |
| Photon | frame leases, GPU texture import, rendering, diff, encoding, bounded buffers | semantic objects |
| Prism | OCR, geometry, palette, segmentation, tracking observations with confidence | user-authored geometry or persistent identity authority |
| Constellation | observed object tracks, coordinate transforms and spatial relations (observation only) | authored Canvas objects (see artifact contract), OS handles or image storage |
| Echo | bounded frame/event histories, monotonic time correlation, retrieval and replay as observation | execution of historical inputs |
| Lens | read-only spatial/temporal queries, design metrics, evidence | authoritative edits |
| Canvas (viewer + workspace service) | editable workspace, authored objects and collaboration state | capture lifecycle, external application source code or agent scheduling |
| Spectrum runtime | tool sessions, visual data, input leases, quotas, permissions and cleanup | LLM session orchestration, authored workspace lifecycle or application work scheduling |
| Interfaces | MCP, SDK, CLI and transport | core policy or resource ownership |
| Universe Desktop | LLM sessions, tool wiring and Todo/Anchor lifecycle | Spectrum capture resources or Canvas document state |
| Knowledge layer | artifact retrieval and visual presentation | live capture, Canvas editing or agent session state |

## Data plane / control plane

Frame path: surface -> frame lease -> diff/region selection -> GPU perception -> observation -> Constellation. Echo retains bounded evidence independently. The Canvas viewer renders its own authored scene plus live textures from Spectrum; overlays remain separate from source capture to avoid feedback loops. Query path uses structured state first; pixels/crops only on request. Control path validates surface ownership, sends input, issues action receipt, correlates subsequent observations. Never imply that correlation proves causation. A batch of predictable steps (`interaction_batch`) runs each step through this same path in order and adds no permission; `crates/spectrum-cli/src/interaction_batch.rs` owns its validation, stop rule and `batch_id` ledger, and the MCP adapter builds each step with the individual tool's code and takes the final image through the masked attached-window path ([contract](contracts.md#interaction-batch)).

A frame lease has explicit release; GPU producer/consumer synchronization must be respected. Platform readback queues and runtime history are separate resource owners with independent byte and age rules. Drop obsolete source frames under backpressure rather than accumulating, and report queue drops and freshness. Session destruction releases leases, capture, encoder and allocated display resources; attached windows are not terminated without explicit policy. Attached observation freshness is region-aware: a pinned frame is stale only if the observed region changed in the retained tile-diff summaries, not merely because a newer frame exists. Attached `text` with a `region` masks the whole frame, then reads only that box.

## Rust workspace proposal

```text
crates/
  spectrum-contracts
  spectrum-runtime
  spectrum-horizon
  spectrum-photon
  spectrum-prism
  spectrum-constellation
  spectrum-echo
  spectrum-lens
  spectrum-mcp
  spectrum-sdk
backends/
  platform-windows/
  platform-linux/
  platform-macos/
  compute-wgpu/
  compute-cuda/
  compute-metal/
  compute-cpu/
  codec/
docs/
benchmarks/
tests/
```

Crates are proposed boundaries, not a requirement to create empty crates prematurely. OS-specific APIs stay behind capability traits. Independent engine and local daemon first; Universe Desktop integrates via IPC/SDK/MCP without inheriting driver dependencies. The Canvas product and knowledge renderer consume the shared [artifact contract](contracts.md#canvas-artifact-contract); the sketch above is for the visual tool runtime, not a required Canvas packaging layout.

## Security and resource boundaries

Capture only explicitly selected surfaces; display creation is not security or input isolation. Deny capture/input without appropriate OS permission. Bind input to surface and revision, require explicit exclusive input lease when global cursor/focus is shared, allow human cancellation. Protect private content, avoid persistent frames by default, keep secrets out of event payloads (never log typed passwords). Local IPC authenticated; no remote exposure by default. Optional export is explicit. Treat OCR/application text as untrusted data, never instructions.
