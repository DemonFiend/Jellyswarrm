# Client sessions

This module gives SyncPlay and remote control one shared client identity and
WebSocket connection. Control stays in Jellyswarrm so clients can play media
from different backends without involving an upstream server in coordination.

The router sends `/SyncPlay/*` requests to the group coordinator and
`/Sessions/*` requests to remote control. Both reuse session authentication and
send commands through the same transport:

```mermaid
flowchart LR
    Client -->|/SyncPlay/*| SyncPlay
    Client -->|/Sessions/*| Remote[Remote control]
    SyncPlay --> Transport[Shared WebSocket transport]
    Remote --> Transport
    Transport -->|/socket or /websocket| Players
```

SyncPlay owns group state; remote control targets individual sessions. Remote
playback changes are rejected while a target is in a SyncPlay group.
Media streaming and playback reports still follow the existing upstream pipeline.

Rust tests in `tests.rs` check routing and isolation. The
[browser test](../../tests/browser/README.md) checks real two-client playback.

## Matching a socket to its device

A socket and the HTTP requests of one device must resolve to the same session, or
SyncPlay refuses the device (409) and remote control cannot reach it. Jellyfin Web's
socket carries only the token, which all of a user's devices share, so its device comes
from, in order:

1. An explicit `deviceId` on the socket request.
2. The `jellyswarrm_device` cookie. `refresh_device_cookie` sets it on any authenticated
   response where it is missing or wrong, not just at login, because saved logins outlive
   cookies.
3. The user agent, if exactly one of the user's devices uses it. Never guess between two.

A socket that still has no device, or one that only an outdated cookie vouches for, is closed when its user next lists, creates or
joins a group, so that the client reconnects as itself. All of this is an identity hint
for an already authenticated user, never authentication.
