use super::*;

#[test]
fn pipe_props_follow_the_telnet_binary_option() {
    assert_eq!(PipeProps::for_telnet(true, true), PipeProps::CLEAN);
    for (rx, tx) in [(false, false), (true, false), (false, true)] {
        assert_eq!(
            PipeProps::for_telnet(rx, tx),
            PipeProps::CAUTIOUS,
            "{rx} {tx}"
        );
    }
    let c = PipeProps::CAUTIOUS;
    assert_eq!((c.escape_ctl, c.eight_bit), (true, false));
}
