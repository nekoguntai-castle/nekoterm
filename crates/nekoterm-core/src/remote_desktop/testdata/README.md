# Test certificates

`vnc-a` and `vnc-b` (certificate and PKCS#8 private key, DER) are throwaway self-signed P-256 keys made
only for the VNC TLS tests in `../vnc.rs`. Their private keys are public by design: they protect nothing
and must never be used outside the tests. Regenerate with `openssl ecparam`, `openssl pkcs8 -topk8` and
`openssl req -x509` if one is ever needed.
