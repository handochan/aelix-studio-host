# Studio manual approval v1

One manual card authorizes one decision. The three purposes are reselecting a changed recorded profile, creating the first project settings file, and changing one extension's override for the conversation. [Host trust decision](https://github.com/handochan/aelix-studio-host/issues/76#issuecomment-7176860013) · [D16 cards and recovery](https://github.com/handochan/aelix-studio/issues/7#issuecomment-7164048476) · [Extension overrides](https://github.com/handochan/aelix-acp/issues/80)

## Trust and negotiation

ACP trusts a client that explicitly advertises `aelix/manualApproval` v1 on this connection. The protected Studio host offers it only to the operator's enabled, standalone `builtin-aelix` catalog row launched with the validated descriptor and zero command or environment overrides. The peer acknowledges v1 alongside the existing H1 session relay. A missing offer or acknowledgment leaves D16 consent gated. Both sides discard negotiation on disconnect. The host removes the marker from the catalog copy of the handshake.

An inherited environment flag would also reach clients that auto-approve. A malicious client running as the same OS user could advertise v1 falsely and can already edit the settings files directly. That client is outside this trust model.

Initialize uses these request and response fragments.

```json
{"clientCapabilities":{"_meta":{"aelix/manualApproval":{"version":1}}}}
{"agentCapabilities":{"_meta":{"aelix/manualApproval":{"version":1}}}}
```

## Binding, card and reply

The H1 open request supplies a fresh binding ID. During `session/load`, ACP may ask about the requested session before returning its binding echo. Use `operation:"load"` and `purpose:"profile-reselection"`; no other purpose is accepted while a session opens. For a live request of the methods below, the host adds an opaque operation ID to the actual H1 call. Echo it with the matching purpose. New and fork sessions wait for the successful H1 binding echo.

| Live request | Purpose of its card |
| --- | --- |
| `_aelix/session/profiles/use` | `profile-reselection` |
| `_aelix/session/selections/set` | `project-file-create` |
| `_aelix/session/extensions/overrides/set` | `extension-override` |

```json
{"method":"session/load","params":{"sessionId":"s-42","_meta":{"aelix/sessionRelay":{"bindingId":"B"}}}}
{"method":"_aelix/session/selections/set","params":{"bindingId":"B","sessionId":"s-42","payload":{},"_meta":{"aelix/manualApproval":{"operation":"O"}}}}
{"jsonrpc":"2.0","id":"perm-02","method":"session/request_permission","params":{"sessionId":"s-42","_meta":{"aelix/manualApproval":{"bindingId":"B","operation":"O","purpose":"project-file-create","nonce":"N"}},"toolCall":{"toolCallId":"selection-create-02","title":"Create project settings?","rawInput":{"description":"Create .aelix/settings.json in this project."}},"options":[{"optionId":"allow-once","kind":"allow_once","name":"Create once"},{"optionId":"reject-once","kind":"reject_once","name":"Decline"}]}}
{"jsonrpc":"2.0","id":"perm-02","result":{"outcome":{"outcome":"selected","optionId":"allow-once"},"_meta":{"aelix/manualApproval":{"nonce":"N"}}}}
```

The examples elide the D16 write payload. B and O stand for host-generated UUIDs. N stands for a fresh 32-byte card nonce encoded as 64 lowercase hex digits. ACP binds the nonce to the immutable candidate or native confirm ID, session, operation, purpose and binding generation before sending. Use a fresh nonempty string RPC ID of at most 128 UTF-8 bytes. The card frame limit is 64 KiB. The description carries the human-readable diff or first-file consequence. Supply exactly the two one-shot options shown above.

Studio reserves the `studio-manual-` UI ID prefix across host launches. A manual response requires an explicit one-shot selection on the protected conversation route. The host checks the operator, conversation ownership, task and live or opening generation, including browser session and CSRF where applicable. A stale click fails closed even if a different peer reuses the UI ID. A scoped replacement withdraws the previous RPC or tool-call ID before the host validates the new card. Cards enter through the host's inbound admission ([ACP errors](acp-errors.md)). A card is published only from a request with a valid JSON-RPC 2.0 envelope and typed params. No card reaches the SDK, and the host does not answer a refused card. A line that admission cannot read, for example one with duplicate top-level members, has no scope and withdraws nothing.

Stop covers idle ensure and restart from admission, including workspace preparation and the interval between old-slot removal and replacement. A later independent ensure gets a fresh opening generation. For a matching turn, Stop marks the turn before checking readiness. The marker survives preflight, retries and continuations. The turn gate orders Stop with backend admission. ACP registers the SDK request under the gate. The in-process engine registers its cancellation waiter before running. Session adapters finish preflight and check the turn while owning the writer or process slot that orders Send with Cancel. Stop before admission suppresses the prompt. After admission, Cancel targets that submission through the backend, even while Send awaits its receipt. The host releases the turn gate before any asynchronous write, spawn or receipt wait. Replacement, failed open, retirement, `$/cancel_request` with the matching `requestId`, operation completion, disconnect and expiry withdraw pending cards. The deadline is at most 45 seconds. A live Stop allows later independent operations to obtain fresh tokens. An idle Stop uses the existing cancel route with `{"turn_id":""}`.

### Idle Stop on a live binding

An authenticated idle Stop snapshots the outstanding manual-capable H1 writes of the current live binding and withdraws their cards and operation tokens. The host revokes writes that have not reached the pipe; each answers 409 `EXT_UNAVAILABLE`. If any captured write has started, the host sends one correlated cancel on that binding's connection, including when ACP has not yet published its card.

```json
{"jsonrpc":"2.0","id":"studio-idle-stop-<uuid>","method":"session/cancel","params":{"sessionId":"s-42"}}
{"jsonrpc":"2.0","id":"studio-idle-stop-<uuid>","result":{}}
```

The binding generation is a host-side write fence. The host drops the cancel if its binding retires before the first byte, so it cannot reach a replacement binding. The wire parameters carry only the captured session ID. An admitted H1 frame finishes through LF before the cancel frame. Idle Stop and subsequent profile, selection, tool and extension override writes on that binding wait for **both** the cancel reply and terminal replies to the captured H1 requests. The cancel reply counts only after the host has written its LF, and only with a valid JSON-RPC 2.0 envelope. A wrong-version reply is rejected and leaves the cancel pending. A result or an agent error settles a captured request. A new prompt on the session waits before `session/prompt` is written. After confirmation it proceeds, and if its own turn was stopped meanwhile it sends nothing. Duplicate Stops share the receipt, which survives an HTTP requester disconnect. A retired binding or disconnected transport fails its waiters.

An error reply to the cancel, a nonempty result or a transport failure of a captured request leaves the outcome unconfirmed. Stop then answers 409 `CONFLICT`. Profile, selection, tool and extension override writes on that binding answer 409 `EXT_UNAVAILABLE` without reaching ACP, and the runtime summary stops advertising Send. A prompt is refused before `session/prompt` as a host refusal: code `AIONUI_STATE_INCONSISTENT`, ownership `aionui`, resolution `reconnect_agent`. Like any terminal turn error, the refusal recycles the runtime. Restart, or any other replacement of the binding, also clears the state. The 120-second relay deadline fails Stop and held waiters the same way, and a second Stop returns that expired receipt. A captured write that reaches its own request deadline is retired as unknown, which also fails the Stop. Once every captured write has settled, a late `{}` reply still settles the receipt and admits writes and prompts again. ACP keeps its 45-second card fallback. [ACP contract](https://github.com/handochan/aelix-acp/blob/7855aacf63dbfed9436ced7af42e09ec5b132402/docs/studio-integration.md#L436-L443) · [ID-bearing Stop replies](https://github.com/handochan/aelix-acp/blob/7855aacf63dbfed9436ced7af42e09ec5b132402/docs/architecture.md#L72-L76)

### Stop during opening

If Stop withdraws a visible load card, the factory interrupts warmup and tears down that provisional manager before the stopped restart settles. The opening slot retains a per-conversation reap receipt even when the requesting ensure or restart is aborted. A successor waits for a successful kill and an observed exit before opening the saved session. A failed kill or missing exit status leaves that conversation blocked with an explicit unconfirmed-exit error for the lifetime of the host.

The writer serializes authorization and generation checks with each physical pipe write through the terminating LF. Revocation after a partial write closes the transport. **ACP must discard an unterminated EOF tail even when the bytes form valid JSON.** Accept only a matching outstanding RPC ID, echoed nonce and offered choice in a complete frame. Consume the nonce once, recheck the worker, operation and candidate through native commit, and apply D16 refusal or recovery on decline, cancellation, expiry or mismatch. [ACP enablement](https://github.com/handochan/aelix-acp/issues/72)

### Blocked Send

A runtime summary with `state: "idle"` and `can_send_message: false` carries `send_blocked_reason`; the field is absent otherwise. The only value today is `stop_unconfirmed`: an idle Stop on this binding was not confirmed, and a restart clears it. Another cause gets its own value, so a client can offer the right way out for each. HTTP responses and the `runtime` member of `turn.completed` carry the same summary.
