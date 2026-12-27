# ACP errors and tool metadata

The host exposes four application error codes for Studio locale entries:

| Host code | Original ACP code | Structured reason |
| --- | --- | --- |
| `USER_AGENT_SESSION_LOCKED` | `-33001` | `data.kind = session_locked`, `sessionId`, `lockedBy`, `holder`, `retryable` |
| `USER_AGENT_TURN_FAILED_AFTER_DISPATCH` | `-33002` | `data.kind = turn_failed_after_dispatch`, `retryable`, optional `cause` |
| `USER_AGENT_BUSY` | `-32000` | Busy or session limit; `data` may be absent |
| `USER_AGENT_OPERATION_REFUSED` | `-32004` | Inspect `data.kind`, including `restrictions_unenforceable`, `profile_unavailable`, `extension_owned_by_launch` |

Verified adapter contract: [aelix-acp `16d6555`, Studio integration](https://github.com/handochan/aelix-acp/blob/16d6555b08825d1d63c3b082de2b10a1152562c0/docs/studio-integration.md),
[src/aelix_acp/server.py](https://github.com/handochan/aelix-acp/blob/16d6555b08825d1d63c3b082de2b10a1152562c0/src/aelix_acp/server.py),
and [src/aelix_acp/wire/errors.py](https://github.com/handochan/aelix-acp/blob/16d6555b08825d1d63c3b082de2b10a1152562c0/src/aelix_acp/wire/errors.py).

The public error payload includes `code` (host locale code), `protocol_code`
(original numeric code), optional `data` (structured ACP data), and
`retryable: false`. For peers without negotiated `aelix/hostBytes`, the
existing application error responses preserve keys such as `lockedBy`,
`sessionId`, and an explicit `holder: null` when present. Negotiated private-peer
handling filters `data` to approved diagnostics. The host reads these reasons
from structured fields.

- HTTP runtime/config errors retain status 502, expose the host code at the
  top level, and carry the public error payload in `details`.
- A streamed error carries the payload in `data` of the conversation stream
  event. Saved error tips carry it in `content.error` when read as messages.
- All four codes are non-retryable and do not trigger automatic turn replay.
  `USER_AGENT_PROMPT_OUTCOME_UNKNOWN` remains the distinct non-retryable
  transport-loss outcome from host #6.

For `-33002` with `data.kind = "turn_failed_after_dispatch"`, both protected
and legacy connections use `detail: "ACP request failed"`. The host retains
`data.cause` only when the wire object contains exactly `kind` and
`retryable: false`. Accepted kinds are `provider_auth`, `provider_rate_limit`,
`provider_unavailable`, `provider_bad_request`, `provider_network`, and
`unknown`. A missing or invalid cause leaves the generic turn-failure data.
[ACP provider failure contract](https://github.com/handochan/aelix-acp/blob/e87954b86393f2d6503fd6bed518973ddba6d588/docs/studio-integration.md#native-provider-failures-acp-64-host-71)

Standard ACP reserves `-32000` for authentication (verified:
`agent-client-protocol-schema-1.5.0/src/v1/error.rs`). These application interpretations
apply only after initialization identifies `agentInfo.name` as `aelix-acp`.
Other agents keep the existing authentication and generic protocol error behavior.

## Session-open refusals for Studio #7

The inventory below comes from ACP main `319284971d5d0320bfd5a4cb79faa99e8221736c`.
Session open reaches the same startup checks through `session/load` and
`session/new`. Saved profile and tool restoration requires a saved session.
A new session names a profile only for [an assistant that has one](#assistants-with-an-aelix-profile).
[Session dispatch](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/server.py#L687-L754) ·
[Startup checks](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/session.py#L468-L524) ·
[D16 v1 fixture](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/tests/fixtures/studio-7-d16-v1.json)

| ACP `-32004` kind | Exact ACP data beyond `kind` | Host before #86 with `aelix/hostBytes` | Studio-facing data |
| --- | --- | --- | --- |
| `profile_unavailable` | `profile`, saved profile name string | Fixed label `saved session profile` | `{"kind":"profile_unavailable","profile":"quiet"}` |
| `profile_reselection_required` | `reason`, one of the seven strings below, optional `detail:"undisplayable-change"` with `reason:"unanswered"` only, and `recovery`, object with `action:"restore-original-and-reopen"` and `original` (ProfileRef or null) | Omitted | Example below |
| `restrictions_unenforceable` | `methods`, array of unique strings from `agents/use`, `tools/set_active`, `permissions/set` | Filtered the array and could keep a partial or empty list | `{"kind":"restrictions_unenforceable","methods":["agents/use","tools/set_active"]}` |
| `runtime_control_required` | `required`, integer `1` | Kind only | `{"kind":"runtime_control_required","required":1}` |
| `managed_extension_conflict` | No other fields | Omitted | `{"kind":"managed_extension_conflict"}` |
| `managed_extension_not_applied` | `extensionId`, 1–256 ASCII characters matching `[A-Za-z0-9][A-Za-z0-9_.:-]*`, and `reason:"unexpectedly_loaded"` | Omitted | `{"kind":"managed_extension_not_applied","reason":"unexpectedly_loaded"}` |
| No kind | No data for generic startup refusals, including a missing MCP capability or an unconfirmed selector restore | Omitted | Omit `data` |

The seven reselection reasons are `declined`, `cancelled`, `unanswered`,
`changed-again`, `invalid-record`, `guard-unavailable` and `outcome-unknown`.
`detail:"undisplayable-change"` means that ACP sent no card, because its fields
cannot describe the change or it exceeds a size limit. It comes only with
`unanswered`, and the Host forwards it. With any other value or reason the Host
drops the whole `data` member.
[Refusal fields](https://github.com/handochan/aelix-acp/blob/2fca8d21b7b02635164274da3bb7e0aa159dc5cc/src/aelix_acp/runtime/manual_approval.py#L39-L43)
The original is required and is nullable for `invalid-record`. ProfileRef has
exactly `name`, `scope` (`bundled|user|project`) and `revision` (`sha256:`
followed by 64 lowercase hexadecimal characters). Both the original ref name
and `profile_unavailable.profile` use D16 name validation, including a limit of
256 Unicode scalars, trimmed whitespace, and rejection of reserved names,
path delimiters, non-displayable characters and credential markers. The host requires
one to three distinct restriction methods. Standard new/load only reaches
`unexpectedly_loaded` for this managed extension refusal.
The host omits `extensionId` and all peer messages.
[Reselection error construction](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/runtime/profile_reselection.py#L94-L117) ·
[Restore reasons](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/runtime/studio_resources.py#L673-L706) ·
[D16 profile name validation](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/runtime/profile_refs.py#L141-L150) ·
[Unavailable profile construction](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/session.py#L495-L504) ·
[Managed extension checks](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/runtime/managed_extensions.py#L205-L214)

The host correlates startup refusals with a pending session-open request to an
initialized Aelix peer and projects the raw reply before the SDK receives it.
Invalid data, unknown kinds, duplicate members, extra fields and members named
with serde_json's private `$serde_json::private::` prefix omit `data` while
retaining the error code. The same startup projection reaches legacy and
protected connections. A generic open refusal uses a live `tips` frame.
Unrelated error codes retain their numeric classification. The existing
`model_selection_required` diagnostic applies to model input, while
`extension_owned_by_launch`, `studio_extension_management_required` and
`client_action_required` apply to extension management or slash actions.
[Prompt model precondition](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/wire/errors.py#L67-L80) ·
[Extension management refusals](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/runtime/extensions.py#L53-L86)

A version-invalid Aelix reply with an unambiguous `-32004` error object and a
pending session-open request ID completes the request with a host-authored
`-32004` and omits `data`. The peer bytes never reach the SDK, and the request
settles even when the peer sends no replacement reply.

The Host admits each stdout line of an Aelix peer at one boundary, before the
SDK, transcript handling or dialect logging receives any of it. The builtin
launch is an Aelix peer from spawn. A generic connection holds a bounded
prelude until its correlated initialize result. An `aelix-acp` result, or a
result the Host cannot read, discards the prelude and makes the connection an
Aelix peer. A result for another agent releases the prelude and the reply
unchanged to the existing decoder, so other agents keep their established
handling. An initialize error names no peer, so under the
[implementation policy](https://github.com/handochan/aelix-studio-host/issues/86#issuecomment-7685163658)
it is default-deny on every launch: it exposes a host-authored error with only
the original numeric code, and startup still reports a failed handshake. The
startup failure log keeps the error kind and that code.

The Host's log subscriber drops every span and event of the SDK and its schema
crate, whatever the log filter. The connection future alone does not cover
them: the Host also decodes other agents' replies outside it, and the schema
crate then warns with the serde error of each list entry it skips, which can
quote the peer's value. The Host's own events keep their usual routing.

For an Aelix peer, the boundary checks a reply's envelope, including the error
object's code and message, before it looks up the pending request. A reply
that fails this check, an unknown ID and a late reply are discarded. Every
other reply settles its live request once and never waits for a deadline. The
Host rebuilds a result from its schema type with the SDK's own decoding:
unknown members are dropped, integral numbers fill floating-point fields, an
unknown tool kind reads as `other`, configuration options of a new kind are
skipped, members that the schema resets on a decoding error are omitted, and
capabilities of features this build does not compile are ignored. A result
that cannot be typed, such as an unknown stop reason, a missing required
member, or duplicate or private member names, settles with a host-authored
`-32700` that has no `data`. A protected resource result that cannot be read
settles with an unknown outcome. Errors keep the public projection above.

Notifications and peer requests are rebuilt from their typed params in the
same way. A rejected peer request with a readable ID receives one host-built
reply without peer data: invalid params for a method the Host handles and
method-not-found otherwise. A rejected session update marks a staged
transcript replay incomplete. Legacy batch members are admitted in order. The
protected resource relay keeps its own reply-size limit and opaque JSON result
contract. Each rejection or parse-error replacement logs one `warn` with a
reason, the frame kind, a Host-known method or `other`, and any Host reply
code. It names no peer bytes, member names or IDs, and each reason warns only
on its 1st, 2nd, 4th, 8th and later powers-of-two occurrence per connection.

The transport's 32 MiB line limit applies to both Aelix transports.
Unanswered standard session opens expire after 120 seconds. Configuration
calls retain their 10-second caller timeout, and a pending prompt has a
one-hour outer deadline. A timed-out prompt has an unknown outcome, and the
Host sends `session/cancel` for its session. An explicit session Stop allows
at most 120 seconds to drain the final reply. The Host retires request-ID
cancellations immediately and drops later replies.

For the six structured startup kinds, use the following envelope at
`message.stream` `data.data`, history `tips` `content.error`, and HTTP 502
`details`. The examples in the table replace the entire `data` member.

```json
{
  "message": "The Agent cannot perform this operation",
  "protocol_code": -32004,
  "data": {
    "kind": "profile_reselection_required",
    "reason": "unanswered",
    "recovery": {
      "action": "restore-original-and-reopen",
      "original": {
        "name": "quiet",
        "scope": "user",
        "revision": "sha256:1db1f5963ef9139b31457b3d0d9ca7cf56ccda47688c029724745b86195f0c2a"
      }
    }
  },
  "code": "USER_AGENT_OPERATION_REFUSED",
  "ownership": "user_agent",
  "detail": "ACP request failed",
  "retryable": false,
  "feedback_recommended": false
}
```

Studio unit G passes `{code: body.protocol_code, data: body.data}` to the load-recovery
parser after selecting the live error body, history `content.error`, or HTTP
`details`. The top-level string `code` selects the Host locale entry.
[Studio load-recovery parser](https://github.com/handochan/aelix-studio/blob/1a03b6b113cdbf5e2e50f12b728ef1c3389270a3/packages/desktop/src/renderer/services/runtime/NativeResources/parse.ts#L577-L597)

Other session-open application diagnostics retain their existing mappings.
ACP `-33001` carries `kind:"session_locked"`, string `sessionId`,
`lockedBy:"native"|"acp"`, `holder:"cli"|"studio"|null` and
`retryable:false`. The protected body omits `sessionId`. ACP `-33004`
carries `kind:"socket_path_too_long"`, integer `limitBytes` (104 or 108),
and `retryable:false`. Its HTTP mapping is shown below. ACP `-32000`
can signal a busy session or session limit without data. Standard errors
and other startup diagnostics such as `-32007` with
`{kind:"timeout",command:<string>}` and `-32602` with
`{kind:"unsupported_saved_mode",mode:<string capped at 64 scalars>,supported:["default","yolo"]}`
fall outside the profile recovery contract.
[ACP error definitions](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/wire/errors.py) ·
[Saved mode validation](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/session.py#L290-L299)

### Assistants with an Aelix profile

`aelix_profile` of an assistant is a ProfileRef or `null`. The assistant list and
detail always contain it. `POST` and `PUT /api/assistants` accept it for user
assistants that run `builtin-aelix`. An update without the field keeps the stored
profile, `null` clears it, and so does a change to another agent.

A new conversation gets a copy as `extra.aelix_profile`, whichever way it is
created. Only the Host writes that field; values in requests are ignored. Every
`session/new` of the conversation carries it, also when it replaces a session
that the agent lost:

```json
{"_meta":{"aelix/sessionProfile":{"version":1,"profile":{"name":"quiet","scope":"user","revision":"sha256:1db1f5963ef9139b31457b3d0d9ca7cf56ccda47688c029724745b86195f0c2a"}}}}
```

ACP applies the profile before it answers, or refuses the session with
`profile_unavailable` or `profile_reselection_required`. `session/load` and
`session/fork` do not name it, because ACP records the profile of each session.
The Host sends no `session/new` when the agent does not advertise
`aelix/sessionProfile` v1, or when the conversation would run on an agent that is
not an ACP peer. It then answers in the envelope above with
`{"kind":"restrictions_unenforceable","methods":["agents/use"]}`.

The profile can bring its own model and reasoning level. `auto` therefore does not
fall back to the last used ones for such an assistant. A fixed default and a
choice for the conversation still apply.

A refused start says nothing about the agent, so the Host does not mark it
unavailable. Its other assistants keep working.

A profile with a `tools:` list gives the session only those tools. It leaves out
MCP tools, and with them the Team tools: such an assistant can work in a Team, but
it cannot message members, spawn one or use the task list. A profile without a
`tools:` list keeps them.
[Studio #146](https://github.com/handochan/aelix-studio/issues/146) ·
[ACP contract](https://github.com/handochan/aelix-acp/blob/main/docs/studio-integration.md#session-profile-at-start-studio-146)

### Profile, tool and selection relay

The protected `/api/conversations/{id}/acp-extensions` endpoint already
passes profile and selection refusals such as `profile-changed` and
`consent-required` as HTTP 200 `data.result` with `accepted:false`.
ACP omits `error.data` on resource relay RPC errors. The host already exposes
`-33102` (scope or binding refusal), `-32601`, `-32602`, `-32603` and
other definite RPC failures, including a code-only `-32004`, as HTTP 422
`EXT_AGENT_ERROR` with `details:{"rpcCode":-33102}` (use the actual code).
ACP `-33100` reaches HTTP 502 `EXT_OUTCOME_UNKNOWN` with
`details:{"retryable":false}`.
[ACP resource write errors](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/runtime/session_relay.py#L109-L114) ·
[ACP resource error envelope](https://github.com/handochan/aelix-acp/blob/319284971d5d0320bfd5a4cb79faa99e8221736c/src/aelix_acp/server.py#L998-L1005) ·
[Studio relay consumer](https://github.com/handochan/aelix-studio/blob/1a03b6b113cdbf5e2e50f12b728ef1c3389270a3/packages/desktop/src/renderer/services/runtime/NativeResources/recovery.ts#L58-L62)

## Expected model of a turn

`POST /api/conversations/{id}/messages` accepts an optional `expected_model`:
the value of the `model` option that the user sees when sending. It applies to
the turn that the message opens, on an ACP agent.

Once the worker of the turn is open, the Host compares the expected model with
the one this process reported. An automatic resend repeats the check on its new
worker. If the process offers the expected model but runs another one, the Host
selects it and waits until the process reports it. A stored, cached or desired
model does not count as confirmed.

If the model is not confirmed, the turn ends before `session/prompt`. The Host
answers in the form that ACP uses for a prompt without a model:
`USER_AGENT_OPERATION_REFUSED`, `protocol_code: -32004` and
`{"kind":"model_selection_required","configId":"model","availableModels":2,"retryable":false}`.
`availableModels` counts the models that this process offers. The worker stays
open, so the user can choose a model and send the message again. If the process
offers the model but refuses the selection because something else holds the
session, the turn ends with `USER_AGENT_BUSY` instead.

Without the field, the Host expects the model in the conversation's
`extra.studio_initial_model`. Studio records the pick for an outstanding first
prompt there and clears it after the Host accepts a prompt.
[Studio first-prompt model](https://github.com/handochan/aelix-studio/blob/f8d7b68d64d19e1a61c76aeecb80061af9f88edd/packages/desktop/src/renderer/services/runtime/aelixInitialModel.ts)
A blank `expected_model` returns 400. Agents that do not use ACP cannot confirm
a model, so a turn that names one ends with `USER_AGENT_UNSUPPORTED_METHOD`.

## HTTP startup diagnostics

| Endpoint | HTTP status | Top-level `code` for ACP `-33004` |
| --- | --- | --- |
| `POST /api/conversations/{id}/runtime/ensure` | 502 | `BAD_GATEWAY` |
| `POST /api/agents/custom` and `PUT /api/agents/custom/{id}` registration probe | 400 | `BAD_REQUEST` |

For an allowlisted ACP application failure, the existing HTTP error envelope
includes `details.kind`. The first allowed kind is `socket_path_too_long`,
which Aelix ACP returns with code `-33004`. The Host includes `details.limitBytes`
when ACP supplies a positive integer up to 65535. Startup diagnostics contain
only these approved fields. Unknown kinds, peer messages, paths, credentials,
stderr, and other ACP data are omitted. True upstream unavailability retains
the generic `BAD_GATEWAY` response without startup details. For an allowlisted
kind, runtime ensure and registration put a Host-authored remedy in the
top-level `error` string. Registration retains the `acp_init_failed:` prefix.
The manual probe at `POST /api/agents/custom/try-connect` returns the same remedy
in `data.error` with `data.step = "fail_acp"` in its HTTP 200 response.

Example runtime ensure response

```json
{
  "success": false,
  "error": "ACP could not start: the temporary directory path is too long. Set a shorter TMPDIR.",
  "code": "BAD_GATEWAY",
  "details": {
    "kind": "socket_path_too_long",
    "limitBytes": 104
  }
}
```

Studio reads `details.kind` to select the localized shorter, writable
`TMPDIR` hint. Sources for the wire error and Studio lookup are
[ACP's session implementation](https://github.com/handochan/aelix-acp/blob/7a2ca0e8e7edcc5fe41e15359e9e20a0fa9cc576/src/aelix_acp/session.py)
and [Studio PR #150](https://github.com/handochan/aelix-studio/pull/150).

## Tool metadata

Tool-call `_meta` is stored in the message content alongside `update`, with
opaque keys and values. SQLite JSON merge-patch preserves omitted fields,
removes keys patched with null, and replaces arrays with the newest array.
Statusless metadata updates retain terminal tool status, including after a turn
ends; the background watcher updates existing cards without creating a turn. History
previews compact large tool output without truncating `_meta`.

The application error codes and tool metadata cover host #4 scopes 2 and 3.
Scope 1 waits for aelix-ai #655 and aelix-acp #22.
