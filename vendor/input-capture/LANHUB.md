# input-capture 0.5.0

Source from the published [Lan Mouse](https://github.com/feschber/lan-mouse/tree/v0.12.0/input-capture) crate, GPL-3.0-or-later. See LICENSE.

LANHub modifications on 2026-12-29 for the separate `lanhub-kvm` executable

- `src/lib.rs` adds manual capture selection for monitor hotkeys and clears pending events on release. `src/dummy.rs` supports the additional method without capturing input.
- `src/native_queue.rs` reserves queue capacity for key and button transitions. A saturated queue ends capture so the peer can release held keys and buttons. Replacing the queue on release keeps old input out of new sessions.
- `src/macos.rs` synchronizes direct selection, capture and release with the event tap. The tap avoids waiting on full event queues. Cursor hiding is optional and each successful hide is paired with a show on the same display. `src/mac_modifiers.rs` identifies the specific modifier released during a shortcut.
- `src/windows.rs` and `src/windows/event_thread.rs` wait for the hook thread to confirm ownership changes and detach the old queue.

The Linux capture backends retain their default implementations.
