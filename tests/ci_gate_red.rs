//! Deliberately failing: confirms `CI gate` goes red. Never merged.

#[test]
fn ci_gate_goes_red() {
    assert_eq!(1, 2, "deliberate failure");
}
