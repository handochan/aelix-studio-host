# ACP session notifications, questions and notice turns

How the protected Studio listener relays agent notifications to the sockets that subscribed to one conversation, how it asks the operator the questions of a parent and its children, and where output goes that belongs to no user turn. This is the Host side (H2) of the frozen S3 contract, on top of the [H1 request relay](host-32/README.md). [Contract](https://github.com/handochan/aelix-acp/blob/2fca8d21b7b02635164274da3bb7e0aa159dc5cc/docs/studio-93-s3-contract.md) · [Issue](https://github.com/handochan/aelix-studio-host/issues/73)

## Negotiation

The Host offers `"aelix/sessionRelay":{"version":1,"notifications":true}`, `"aelix/childApprovals":true`, `"aelix/nestedToolCalls":true` and `"aelix/notices":true` to the standalone built-in Aelix task of a conversation on the protected listener. A team member keeps the H1 offer (`notifications:false`), because it has no conversation of its own to deliver to.

The lists in the initialize response are upper bounds by direction. Every `session/new`, `session/load` and `session/fork` reply narrows them again for its own session:

- A peer that advertised notifications echoes the nonce and both lists. The Host keeps the names that are in both lists of the same direction.
- A peer without notifications may echo the nonce alone and keeps its H1 requests.
- A foreign nonce, a missing or malformed list, a repeated name or a name in both directions leaves the relay unavailable on that connection. Discovery then answers 409 `EXT_UNAVAILABLE`.

The Host applies the echo while it reads the reply, before the next line of stdout. A notification that follows the reply immediately therefore belongs to the new binding. A reply that arrives after its caller has gone binds nothing.

`GET /api/conversations/{id}/acp-extensions` returns the effective lists. A name outside `requests` is refused with 403 `EXT_METHOD_DENIED` before ACP sees it, including the names of notifications.

## Subscription

| WebSocket frame | Data |
| --- | --- |
| → `conversation.subscribeAcpExtensions` | `{conversationId, bindingId}` |
| ← `conversation.acpExtensionsSubscribed` | `{conversationId, bindingId, relaySeq}` |
| ← `conversation.acpExtension` | `{conversationId, bindingId, relaySeq, method, payload}` |
| ← `conversation.acpExtensionError` | `{conversationId, bindingId, code}` |
| → `conversation.unsubscribeAcpExtensions` | `{conversationId, bindingId}`, without an answer |

The socket's authenticated user is the only principal. An upgrade that carries the desktop credential and a helper or runtime header is refused, as on the HTTP routes. The Host checks the owner in the database and the live binding, and only then registers the socket. `relaySeq` counts the frames that the binding has relayed, whether or not anyone was subscribed. The ACK carries its current value, and the next frame has the next number. Subscribing again on the same socket gives another ACK and no second copy.

An unprotected listener does not know these names and answers `REALTIME_UNSUPPORTED_MESSAGE`. Malformed data answers `REALTIME_INVALID_MESSAGE`. A refused subscription answers its own socket with one of these codes:

| Code | Meaning |
| --- | --- |
| `CONVERSATION_NOT_FOUND` | The conversation is missing or belongs to someone else. |
| `EXT_NO_LIVE_TASK` | No agent runs. Subscribing never starts one. |
| `EXT_UNAVAILABLE` | This binding relays no notifications. |
| `EXT_STALE_BINDING` | The binding is not the live one. Discover again. |
| `EXT_RATE_LIMITED` | The budget is used up, or the socket holds eight other subscriptions. |

The stream frames of an ACP conversation (`message.stream`) go to every socket of the owner as before. They now also name the live `bindingId`, so a client notices a session that it has not discovered yet. Questions from the ordinary permission router do not carry it. A `bindingId` on a question means that its answer takes the path below.

## What the Host reads

A relayed line is `{"jsonrpc":"2.0","method":…,"params":{"sessionId","bindingId","payload"}}` with exactly these members. The payload crosses as it is. The Host reads only `children/activity`, to know which children run. Lines are at most 262,144 bytes as ACP wrote them, without the line feed, and at most 32 levels deep. Integers stay within the range that JavaScript represents exactly.

- A line for another session or binding is dropped without a trace.
- A line of the live binding that cannot be relayed whole, unreadable input, and a frame over the rate are gaps. Every subscriber gets one `EXT_RESYNC_REQUIRED` and loses its subscription. The binding stays, and a client recovers by discovering and subscribing again.

## Questions

Every `session/request_permission` of a binding that relays notifications enters one table, the parent's and the children's alike. The ordinary call-ID router and the automatic approval for team tools never see it. The manual cards of [manual approval](acp-manual-approval.md) keep their own path.

A question is one opaque instance. The Host shows it to subscribed sockets only:

| Surface | Shape |
| --- | --- |
| `message.stream` with `type:"acp_permission"` | `{user_id, conversation_id, bindingId, msg_id, turn_id, hidden:false, data:{session_id, tool_call, options}}` |
| `GET /api/conversations/{id}/confirmations` | An ordinary row plus `bindingId` and `tool_call`, in the order of arrival |
| `POST /api/conversations/{id}/confirmations/{callId}/confirm` | `{msg_id, data}` with the instance and one offered `option_id` |
| `confirmation.remove` | `{conversation_id, bindingId, id}` |

`msg_id` and the row's `id` are the instance. `turn_id` is the running prompt's host turn, or that of a notice turn (below). It is empty for a background child and while no prompt runs, also when ACP does not name the notice turn that asks. Only a question of the user's prompt sets the runtime to `waiting_confirmation`. The others count in `pending_confirmations`, but the conversation stays idle and the operator can send the next message.

- **Answer.** The confirmation needs the protected admission, and a browser also needs its double-submit token (403 `CSRF_INVALID`). It does not use up the budget for extension calls. The Host checks the owner, instance, call, offered option and live binding, and writes the reply under the same lock that retires the question. The first answer wins across all tabs. If the reply cannot be written, for example after a logout, the question waits again.
- **End.** `$/cancel_request` ends the named question. The reply to a prompt ends the questions that its turn asked, because ACP can give up on them without a word. The end of a notice turn does the same. Stop ends all questions of the session, and a retired binding takes its own along. ACP gets `cancelled` for each of them exactly once. A late, repeated or unknown answer gets 400 `Pending permission expired`, even if a new question about the same call waits in the ordinary router.
- **No scope.** A question before the open reply is cancelled at once. The parent of a binding without notifications keeps the ordinary router, and a child's question there is cancelled, because nobody could subscribe to it.
- **Bounds.** A binding holds at most 128 questions and 32 MiB of their requests. A further one is cancelled. A question that does not fit into a socket's queue ends the subscription with `EXT_RESYNC_REQUIRED` and is recovered by reading the confirmations.

Losing a socket does not end a question. A new subscription does not repeat it either: a client reads the confirmations after each ACK.

## Output outside a user turn

The output of a user turn goes to every socket of the owner, as before. The rest belongs to the subscribers of the binding. Without a binding that relays notifications, it takes the old route or none.

| Output | Shown to | Stored |
| --- | --- | --- |
| A child's own tool call (`_meta.parentToolCallId`) | Subscribers. Dropped if there can be none. | No. It is a live record of the child. |
| An update of a card between turns | Subscribers, with an empty `turn_id` | In the card's row |
| The card of a child without a launching call (`aelix-child:<id>`) | As the turn it arrives in, or subscribers between turns | In a row of its own |
| A turn that an extension request started | Subscribers, under a host turn of its own | As assistant messages and tool rows, without a user message |

ACP marks each update of such a notice turn with the JSON-RPC ID of the request that started it, in the outer `_meta["aelix/noticeTurn"].requestId`. The Host reserves the ID of every dispatched extension request, without looking at its method. The first marked update gives the request a host turn. Marked output never reaches the stream of a user turn. Output that names an unknown or answered request, or one of a retired binding, is dropped.

- **End.** The reply to the request ends the turn. The HTTP answer follows once the rows are stored, so a client that reads the messages afterwards finds them. Subscribers get one `finish`, unless a user turn is running.
- **HTTP deadline.** After 120 seconds the HTTP request answers 504. The ID stays reserved until ACP replies or the binding retires, so late output still has its turn.
- **Loss.** If the binding retires first, the stored rows keep their last confirmed state, and no `finish` follows.
- **Stop.** `POST /api/conversations/{id}/cancel` accepts the notice turn's `turn_id`, or an empty one, since the turn has no name before its first frame. The Host sends one `session/cancel` and cancels the questions of the session. While a user turn is running, only the Stop of that turn has an effect. It ends both.
- **Next message.** ACP refuses a prompt while a notice turn runs. The Host therefore holds a message that the user sends meanwhile, for at most ten minutes, and sends it again if a wake was faster. The conversation has a running user turn during that time, and its Stop withdraws the message. ACP refuses a selection just as well, so the model that a message expects and the mode of a schedule wait with it. The ten minutes count for each of these steps, so behind several notice turns a message can wait longer. A fork of the conversation is refused with 409 `FORK_TURN_IN_FLIGHT` meanwhile. An agent that is busy for another reason refuses with `USER_AGENT_BUSY`. That never ends the agent or marks it as unavailable.
- **Pace.** The writer slows down for a socket that falls behind, for at most two seconds per turn. The reader of the agent's output pauses while half a queue waits, so that the sockets get to send during a burst of children's calls. The pauses take at most a tenth of a second at once and a tenth of the time, so a slow socket does not hold up the others. After that the limits below decide.

## Lifetime of the session

A session stays open while work goes on in it, even if no window shows the conversation. Work means a running child, an open question or a notice turn. The release of the conversation waits for its end, and the idle scan leaves the agent alone. Meanwhile no other process, such as the terminal, can open the session.

- **Running children.** The Host takes them from `_meta["aelix/child"]` (`id`, `epoch`, `end`) on the cards and from the rows of `children/activity`. A new epoch or a retired binding ends all former ones. While a release waits for children alone, the Host asks ACP every 30 seconds for the complete `children/list`, so a lost end does not hold the session.
- **Close.** The binding ends when ACP has accepted `session/close`. A refusal changes nothing.
- **Failed turn.** An error reply ends the agent process as before, but not while children still run at a connected agent.
- **Restart and deletion** end the process with its children. When the next load starts a new worker, the Host closes the cards of the children that still ran (`end:"stopped"`, `closedBy:"adapter"`).

## Limits and pressure

| Limit | Value |
| --- | --- |
| Discovery, calls and subscription changes per principal | 10 per second, burst 20. A release is never refused, and answers do not count. |
| Relayed notifications per binding | 30 per second, burst 60 |
| Subscriptions per socket | 8 |
| Reserved extension requests per binding | 256 |
| Waiting frames per socket, over all its subscriptions | 32 frames or 512 KiB |

These frames wait in a queue of their own, apart from the ordinary channel of the socket. On a slow link the two take turns. When a frame does not fit, the Host removes the waiting frames of that subscription, queues one `EXT_RESYNC_REQUIRED` and ends the subscription. Other sockets keep receiving. A socket that has not even taken its previous notice cannot be told, so the Host closes it.

## Revocation

| Event | Scope |
| --- | --- |
| Unsubscribe, disconnect | The subscriptions of that socket |
| Logout, session expiry, a newer session generation | The sockets of that login |
| Restart, replacement, deletion, another open request, loss of the agent | The binding with its questions and notice turns |

Each of these withdraws the frames that still wait. The send loop hands a frame to the socket under the lock of its queue and, for a browser, under the token issuer's revocation fence. A revocation therefore comes before the hand-off, and the frame is never sent, or after it.

The writes to the socket run under the fence too, and a socket whose session has ended is closed. A session that changed in the database is checked about once a second. After an unsubscribe or a retired binding, one frame that was already being written can still arrive. It names its own binding, so a client discards it.

Logs carry conversation, connection, phase and, for a lost subscription, one of a few fixed reasons. They never carry a payload, a method name from a peer or a rejected value.

## Tests

`crates/aionui-app/tests/studio_auth_e2e/s3` replays the contract's examples through the protected router, real sockets and a real agent process whose stdio the test controls. The fixture is a byte-for-byte copy, and the test pins its SHA-256.

One example differs on purpose. `new-worker-saved-history` expects the stored card to take the state that a load without transcript v1 replays. The Host leaves stored messages as they are in that case ([transcript synchronization](acp-transcript.md)), so the card keeps its last confirmed state.
