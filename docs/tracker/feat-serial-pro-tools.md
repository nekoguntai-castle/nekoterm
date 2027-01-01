# Serial Pro Tools (Hex/ASCII Split View, Per-Line Timestamps, TX/RX Counters, Send-Hex & Saved Macros, Paced Raw File Send)

- Session: Linux
- Branch: `feat/serial-pro-tools`
- State: in progress
- Started: 2027-01-01
- Replaces: new
- Follows: none
- PR: pending

Implements Phase D / PR #15 Serial Pro Tools with zero new external crates:

1. **Shared Raw TX Lane (`TAG_RAW`)** in `nekoterm-core` (`stream/engine.rs`, `serial/mod.rs`) bypassing `tx_eol` and `local_echo` for binary sends while staying FIFO-ordered on `WriteQueue`.
2. **TX/RX Wire Byte Counters, Rate & Reset** (`serial/mod.rs`, `streams/pro.rs`, `streams/view.rs`, `status_bar.rs`) with monotonic wire accounting, 250 ms repaint throttle, single one-shot 1.2 s idle rate decay timer, clickable reset pill in `stream-bar`, and optional mirror in bottom `StatusBar`.
3. **Serial Hex / ASCII Split View** (`serial/tap.rs`, `streams/hex_view.rs`) backed by a bounded in-RAM 32,768-row zero-per-row-allocation ring buffer, strictly printable ASCII column, vertical `Split` / `HexOnly` modes virtualized with `uniform_list`, direction filters (`All` / `RX` / `TX`), sticky `Follow`, `Copy hex`, and `Clear`.
4. **Inline Per-Line Timestamps** (`clock.rs`, `terminal.rs`, `view.rs`) as a non-destructive left gutter (`Off` / `WallClock` / `Delta`), tracked retroactively on Serial tabs with zero overhead on non-serial tabs, reflow-safe via `LineAnchors`, and automatically hidden on alternate screen.
5. **Send-Hex & Saved Serial Macros** (`serial/hex.rs`, `nekoterm-store/src/serial_macros.rs` SQLite migration v14, `streams/send_panel.rs`) with pure hex parser, framing/checksum suffixes (`CR`, `LF`, `CRLF`, `CRC-16/MODBUS`, `XOR8`), 32-entry in-memory history, Private-tab save guard, Observe-mode guard, and `Debug` payload redaction.
6. **Paced Raw File Send** (`serial/file_send.rs`, `streams/file_send_ui.rs`) streaming off the UI thread via `open_regular_nofollow` / `is_unc_or_device_path` (16 MiB cap), configurable inter-byte/inter-line delays and EOL mode, `< 5 ms` interruptible cancellation via `park_timeout`, immediate abort on `Link::Down`, and lifecycle cleanup on `on_end`/`start`/`Drop`.

## Follow-ups

- Hardware verification of DTR/RTS/BREAK, physical baud changes, and USB replug timing on real UART adapters.
