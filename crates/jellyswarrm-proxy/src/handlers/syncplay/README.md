# SyncPlay

SyncPlay coordinates group playback inside Jellyswarrm, allowing a group to
play media from different backends. `/SyncPlay/*` handlers update group state
and send commands to members through the shared client-session transport.

Group membership and synchronization live here. Client identity, WebSockets,
and delivery are shared with remote control in the
[sessions module](../../sessions/README.md).

## Only a queue change may date the queue

A client applies a play queue only when its `LastUpdate` is newer than the one
it holds, and applying one restarts playback. That timestamp is
`queue_updated_at`, moved by `touch_queue()` when the queue itself changes.
Everything else, including pings, readiness and seeks, uses `touch()`. Mixing
them up makes every reconnect look like a new playlist.

## "Ready" does not mean loaded

Jellyfin Media Player reports ready before it has loaded anything, so the group starts
without it. That report cannot be ignored, because JMP only loads, and reports again, once
told to play. Instead, a member's first report of really playing is compared with the
group (`member_started`). If it is over two seconds behind:

- and nobody else has started, the group clock moves back to it;
- and others have, it alone is paused and resumed at the group's position, at most twice
  per start so that a slow member can never loop.

JMP also reports positions a thousand times too small. Read every reported position through
`reported_position_ticks`, or one report can send the group back to the beginning.

## Liveness is the hub's to answer

A group resumes only once every member it is waiting on reports ready, so
anything that makes a member look present when it is not stops the group dead.
`GroupParticipant::is_connected` is a cache, and the socket task clears it on
its way out — which a cancelled task never reaches. Treat `ConnectionHub` as
the authority whenever the answer decides whether the group waits, and keep a
graceful disconnect distinguishable from a lost one: the first is owed its
reconnect grace, the second has to be reaped or it keeps the group alive and
listed forever.

Delivery is best effort in both directions of that relationship. A full
outbound queue drops the message and leaves the member registered, so a lost
`SyncPlayCommand` means the group records `Playing` for a client that never
heard it. Nothing here can re-deliver one; the least it can do is not fail
silently.
