# russh 0.66.1 with consumption-driven window adjust

This is the unmodified `russh` 0.66.1 release from crates.io plus one small patch
(`NEKOTERM.patch`, a unified diff against the release, 4 files, about 65 added lines). The
workspace `Cargo.toml` selects it with `[patch.crates-io]`.

## Why

russh sends `CHANNEL_WINDOW_ADJUST` when data *arrives* (client/encrypted.rs, `CHANNEL_DATA` and
`CHANNEL_EXTENDED_DATA`) and then awaits `chan.send(..)` into a 100-slot per-channel mpsc inside the
single task that serves the whole connection. A consumer that stops reading therefore:

* never closes the window (the server is refilled as fast as it sends), and
* after 100 queued messages blocks that one task, which freezes every other channel, new channel
  opens, keystroke writes and keepalives of the connection.

Upstream (warp-tech/russh, latest release 0.66.1 as of this patch) has no option for this: the
window size is a connection-wide constant and the refill is unconditional. No open issue or
release note covers it (0.65.0 only fixed window *accounting*, #790).

## What the patch adds

* `client::Config::manual_window_adjust: bool` (default `false`, i.e. stock behaviour).
  When `true`, received data is only subtracted from the channel's receive window; no
  `WINDOW_ADJUST` is sent.
* `ChannelWriteHalf::window_consumed(bytes)` (and the internal `ChannelMsg::WindowConsumed`):
  the application reports bytes it has consumed; russh sends `WINDOW_ADJUST` for that many
  bytes (never above the configured window).

With the flag off nothing changes. NekoTerm turns it on and does the rest in
`crates/nekoterm-core/src/ssh/flow.rs`: a drain task per channel keeps russh's mpsc empty (so the
connection task is never blocked), queues the data (memory per channel is bounded by the window),
and reports bytes as consumed only when the real consumer took them.

## Rebasing on a new russh

1. Replace this directory with the new release (without `target/`).
2. `patch -p1 < NEKOTERM.patch` from inside it (the diff uses `a/` and `b/` prefixes).
3. If upstream gained a consumption-driven window option, delete this directory, the
   `[patch.crates-io] russh` line, and use it from `flow.rs` instead.
