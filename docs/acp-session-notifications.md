# ACP session notifications

How the protected Studio listener relays agent notifications to the sockets that subscribed to one conversation. This is the Host side (H2) of the frozen S3 contract, on top of the [H1 request relay](host-32/README.md). [Contract](https://github.com/handochan/aelix-acp/blob/2fca8d21b7b02635164274da3bb7e0aa159dc5cc/docs/studio-93-s3-contract.md) · [Issue](https://github.com/handochan/aelix-studio-host/issues/73)

## Negotiation

The Host offers `"aelix/sessionRelay":{"version":1,"notifications":true}` to the standalone built-in Aelix task of a conversation on the protected listener. A team member keeps the H1 offer (`notifications:false`), because it has no conversation of its own to deliver to.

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

The stream frames of an ACP conversation (`message.stream`) go to every socket of the owner as before. They now also name the live `bindingId`, so a client notices a session that it has not discovered yet. Questions from the ordinary permission router do not carry it.

## What the Host reads

A relayed line is `{"jsonrpc":"2.0","method":…,"params":{"sessionId","bindingId","payload"}}` with exactly these members. The payload crosses unread. Lines are at most 262,144 bytes as ACP wrote them, without the line feed, and at most 32 levels deep. Integers stay within the range that JavaScript represents exactly.

- A line for another session or binding is dropped without a trace.
- A line of the live binding that cannot be relayed whole, unreadable input, and a frame over the rate are gaps. Every subscriber gets one `EXT_RESYNC_REQUIRED` and loses its subscription. The binding stays, and a client recovers by discovering and subscribing again.

## Limits and pressure

| Limit | Value |
| --- | --- |
| Discovery, calls and subscription changes per principal | 10 per second, burst 20. A release is never refused. |
| Relayed notifications per binding | 30 per second, burst 60 |
| Subscriptions per socket | 8 |
| Waiting frames per socket, over all its subscriptions | 32 frames or 512 KiB |

These frames wait in a queue of their own, apart from the ordinary channel of the socket. On a slow link the two take turns. When a frame does not fit, the Host removes the waiting frames of that subscription, queues one `EXT_RESYNC_REQUIRED` and ends the subscription. Other sockets keep receiving. A socket that has not even taken its previous notice cannot be told, so the Host closes it.

## Revocation

| Event | Scope |
| --- | --- |
| Unsubscribe, disconnect | The subscriptions of that socket |
| Logout, session expiry, a newer session generation | The sockets of that login |
| Restart, replacement, deletion, another open request, loss of the agent | The binding |

Each of these withdraws the frames that still wait. The send loop hands a frame to the socket under the lock of its queue and, for a browser, under the token issuer's revocation fence. A revocation therefore comes before the hand-off, and the frame is never sent, or after it.

The writes to the socket run under the fence too, and a socket whose session has ended is closed. A session that changed in the database is checked about once a second. After an unsubscribe or a retired binding, one frame that was already being written can still arrive. It names its own binding, so a client discards it.

Logs carry conversation, connection, phase and, for a lost subscription, one of a few fixed reasons. They never carry a payload, a method name from a peer or a rejected value.

## Tests

`crates/aionui-app/tests/studio_auth_e2e/s3` replays the contract's examples through the protected router, real sockets and a real agent process whose stdio the test controls. The fixture is a byte-for-byte copy, and the test pins its SHA-256.
