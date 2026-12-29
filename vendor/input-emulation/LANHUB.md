# input-emulation 0.5.0

Source from the published [Lan Mouse input-emulation crate](https://github.com/feschber/lan-mouse/tree/77d6a2070d3406a340766c52ff53865719e9dff2/input-emulation), GPL-3.0-or-later. See LICENSE. The vendored package omits the examples and their manifest entries.

LANHub modifications on 2026-12-29 for the separate `lanhub-kvm` executable

- `src/windows.rs` submits each event to SendInput once and returns an error when Windows blocks it. A failed key repeat stops immediately and reports an error on the next input. Teardown cancels any pending repeat.
- `src/macos.rs` cancels repeats even before their first poll. Each physical key release or disconnect generates its own key-up, including when another key took over the repeat task. Tests cover cancellation and the Control+Option+1/2 event mapping.
- `src/lib.rs` tracks successful transitions and attempts all remaining releases at teardown, including a final attempt for a blocked key-up or button-up.
