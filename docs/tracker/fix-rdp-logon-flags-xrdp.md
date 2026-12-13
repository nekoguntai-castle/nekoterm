# RDP: logon flags xrdp requires

- Session: Windows
- Branch: `fix/rdp-logon-flags-xrdp`
- State: in review
- Started: 2026-12-12
- Replaces: new
- Follows: none
- PR: 349

Found in the on-screen check before v0.2.0: RDP to xrdp (0.10, Alpine) got through TLS and
then the server closed the connection; xrdp logged "received wrong flags, likely decrypt not
working". xrdp refuses a Client Info PDU whose flags lack any bit of its `RDP_LOGON_NORMAL`
(INFO_MOUSE, INFO_DISABLECTRLALTDEL, INFO_UNICODE, INFO_MAXIMIZESHELL); NekoTerm did not send
INFO_DISABLECTRLALTDEL. `encode_client_info_pdu` now sends all four, as mstsc and FreeRDP do.

Test: `remote_desktop::rdp::tests::client_info_flags_carry_every_bit_xrdp_requires` (core, run
on Windows; it failed on the unfixed code with flags 0x271).

Not covered: no Windows RDP server was tried; only xrdp.

## Follow-ups

- Review: the flag meant as INFO_ENABLEWINDOWSKEY is sent as 0x200 (a CompressionTypeMask bit, ignored while INFO_COMPRESSION is off); the real value is 0x100. Not changed in this PR, so the bits sent stay the ones seen working against xrdp; the comments now say what each bit is.
