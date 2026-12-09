# Security policy

Flow forwards keyboard and mouse input between computers, so a flaw can let someone type on your machine.

## Reporting a vulnerability

Do not open a public issue. Use GitHub's private reporting instead: **Security → Report a vulnerability** on this
repository. Include the Flow version and OS, steps to reproduce, and the impact. You should get an acknowledgement
within a few days.

## What to look at

Computers pair once with explicit consent and a verification code shown on both sides. After that they authenticate
each other with Ed25519 identity keys, and every connection runs inside a Noise session. The local control API is a
loopback WebSocket that requires a token; the desktop app uses no socket at all. Details are in
[`docs/architecture/channels.md`](docs/architecture/channels.md), and the code is in `daemon/src/security/`,
`daemon/src/channel/` and `daemon/src/ipc/`.

Reports are especially welcome about:

- pairing without consent, or trust that survives removing a device;
- handling of identity keys;
- input reaching a computer it was not meant for, or leaking to local apps while another screen is active;
- access to the local control API without the token.

The binding between the Noise session and the Ed25519 identity is this project's own construction and has not had an
independent review.
