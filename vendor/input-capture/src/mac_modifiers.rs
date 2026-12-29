// Match the key that actually changed. Comparing the numeric values of
// all flags misreads a key-up after a shortcut held across focus changes.
// The low, side-specific bits are from IOKit/hidsystem/IOLLEvent.h.
// Some event sources supply only the independent CoreGraphics flags.
pub(super) fn is_down(key: u16, flags: u64) -> bool {
    let (side, both, group) = match key {
        0x3b => (0x01, 0x2001, 18), // Control
        0x3e => (0x2000, 0x2001, 18),
        0x38 => (0x02, 0x06, 17), // Shift
        0x3c => (0x04, 0x06, 17),
        0x37 => (0x08, 0x18, 20), // Command
        0x36 => (0x10, 0x18, 20),
        0x3a => (0x20, 0x60, 19), // Option
        0x3d => (0x40, 0x60, 19),
        0x39 => return flags & (1 << 16) != 0, // Caps Lock
        0x3f => return flags & (1 << 23) != 0, // Fn
        _ => return false,
    };
    flags & (1 << group) != 0 && (flags & both == 0 || flags & side != 0)
}

#[cfg(test)]
mod tests {
    use super::is_down;

    #[test]
    fn unrelated_modifiers_cannot_turn_release_into_press() {
        let control = 1 << 18;
        let option = 1 << 19;
        assert!(!is_down(0x3a, control | 1));
        assert!(is_down(0x3a, control | option));
        assert!(!is_down(0x3a, option | 0x40));
        assert!(is_down(0x3d, option | 0x40));
        assert!(is_down(0x3b, control | 0x2001));
        assert!(!is_down(0x3b, control | 0x2000));
    }
}
