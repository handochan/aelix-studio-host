# Studio bound manual approval v1

The two D16 cards authorize different effects. A changed recorded profile can be reselected during load or an explicit profile change. A first project settings file can be created during a selection write. Each card needs one explicit operator decision. [D16 examples and recovery outcomes](https://github.com/handochan/aelix-studio/issues/7#issuecomment-7164048476)

## Trust and negotiation

The protected Studio supervisor and host share a fresh launch credential through host stdin. Both can derive an Ed25519 seed as SHA-256 of the ASCII string `aelix/manualApproval/1 signing key`, one NUL byte, and the **64 ASCII lowercase hexadecimal characters** of that credential. The private key stays with the host and supervisor. The ACP verifier needs the 32-byte public verification key pinned for this Studio launch through an **independently authenticated supervisor channel**. Authenticating that pin is a prerequisite for adapter enablement. ACP must ignore pins, paths and endpoints nominated by its ACP peer, environment or workspace. A client that starts its own ACP process can copy all the advertised metadata. It cannot sign that process's fresh challenge with the genuine supervisor's key. In the absence of an authenticated pin, return D16 recovery or unanswered consent before applying or saving.

Only the descriptor-launched, enabled, standalone `builtin-aelix` row for the protected operator receives the offer. Command or environment overrides, team tasks and connection probes have no offer. Both sides also negotiate H1 with agent name `aelix-acp`. JSON fragments below use `C` and `N` for independently generated 32-byte random values encoded as 64 lowercase hex digits, `B` for the host's fresh binding UUID, and `P` for a 64-byte Ed25519 signature in lowercase hex.

```json
{"clientCapabilities":{"_meta":{"aelix/manualApproval":{"version":1}}}}
{"agentCapabilities":{"_meta":{"aelix/manualApproval":{"version":1,"challenge":"C"}}}}
{"method":"session/load","params":{"sessionId":"s-42","_meta":{"aelix/sessionRelay":{"bindingId":"B"},"aelix/manualApproval":{"conversationId":"c-17","proof":"P"}}}}
```

Sign `["open", C, conversationId, B, loadSessionId]`. For new/fork the last field is the empty string and cards wait for a successful H1 binding echo. For load, ACP verifies the proof against the actual requested session ID before issuing a card. The signature input starts with ASCII `aelix/manualApproval/1` and a NUL byte, followed by each listed field as a four-byte unsigned big-endian **UTF-8 byte length** and its UTF-8 bytes. No JSON serialization enters the signature.

For an interoperability test only, a launch credential of 64 ASCII `0` characters yields public key `1be8a6e0289684a794afa149f835b91b5c79d804eedb48c8f4c6d570c21cf9f6`. With the challenge `aa` repeated 32 times, the signature for `["open", C, "c-17", "b-21", "s-42"]` is `56cd9749fa6e104f962d9526cb42e474f6908ef77f58af965fe36948eefa39542753b320ed4104a38d9107ebba33586c138db940cf124f58d5d004bd0cac7f0f`.

## Card and reply

During opening load, use `operation:"load"` and `purpose:"profile-reselection"`. On a live binding, the host inserts a fresh opaque operation UUID into the authenticated H1 call's `params._meta["aelix/manualApproval"].operation`. Echo it from the corresponding pending call. `_aelix/session/profiles/use` takes `profile-reselection` and `_aelix/session/selections/set` takes `project-file-create`.

```json
{"method":"_aelix/session/selections/set","params":{"sessionId":"s-42","bindingId":"B","payload":{},"_meta":{"aelix/manualApproval":{"operation":"O"}}}}
{"jsonrpc":"2.0","id":"perm-02","method":"session/request_permission","params":{"sessionId":"s-42","_meta":{"aelix/manualApproval":{"bindingId":"B","operation":"O","purpose":"project-file-create","nonce":"N"}},"toolCall":{"toolCallId":"selection-create-02","title":"Create project settings?","rawInput":{"description":"Create .aelix/settings.json in this project."}},"options":[{"optionId":"allow-once","name":"Create once","kind":"allow_once"},{"optionId":"reject-once","name":"Decline","kind":"reject_once"}]}}
{"jsonrpc":"2.0","id":"perm-02","result":{"outcome":{"outcome":"selected","optionId":"allow-once"},"_meta":{"aelix/manualApproval":{"proof":"P"}}}}
```

The example elides the D16 write payload. Put the human-readable diff or first-file consequence in `rawInput.description`. Use a fresh nonempty JSON-RPC string ID of at most 128 UTF-8 bytes, a unique card nonce, both one-shot options, and a frame of at most 64 KiB. ACP associates the nonce with the immutable candidate or native confirm ID, worker and operation before sending. Verify the reply ID, LF-terminated frame, current binding, outstanding nonce and signature over `["answer", C, conversationId, B, sessionId, operation, purpose, N, optionId]`. Consume the nonce once. Recheck the candidate and operation lifetime at native application/commit. A decline, missing/invalid proof, timeout, partial frame or transport loss follows the D16 refusal/recovery path.

The host mints a fresh UI call ID for each card. The protected confirmation route checks operator, DB ownership, current task and browser session/CSRF. The writer repeats the relevant lifetime and authorization checks under the locks for each physical pipe write through the final newline. Retirement after a partial write closes the transport. The receiver must discard an unterminated EOF tail even if it parses as JSON. Replacement, failed or abandoned open, Stop, `$/cancel_request {"requestId":"perm-02"}`, operation completion and disconnect withdraw affected cards. Cards expire after at most 45 seconds. A live Stop revokes outstanding operation tokens. A subsequent write on the surviving binding gets a fresh token. An idle Stop can use the existing conversation cancel route with `{"turn_id":""}`. A stale nonempty turn ID keeps its previous behavior.

**Acceptance boundary.** The host can authenticate an explicit submission through the operator session. An authorized client holding that session has the operator's authority. Adapter enablement and packaged verification-key provisioning are tracked in [ACP #72](https://github.com/handochan/aelix-acp/issues/72). Studio acceptance also needs idle Stop delivery from the renderer. ACP main at `38ea4a81` still returns recovery for changed profiles. [ACP verification gate](https://github.com/handochan/aelix-acp/blob/38ea4a816acfb163db2114c0253cce18d5e58407/src/aelix_acp/runtime/profile_reselection.py#L126-L141)
