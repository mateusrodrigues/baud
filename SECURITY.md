# Security policy

Baud keeps terminals alive on a server and lets other devices attach to them,
type into them and resume programs in them. A flaw can mean someone running
commands on your machines, so security reports are welcome and taken
seriously.

## Supported versions

Baud has not had a release yet. Until 1.0, only the `main` branch is
supported: fixes land on `main`, and there are no backports.

| Version | Supported |
|---|---|
| `main` | Yes |
| Anything else | No |

Baud has not had an independent security review yet.

## Reporting a vulnerability

**Don't open a public issue, pull request or discussion for a
vulnerability.**

> **While the repository is private:** GitHub offers private vulnerability
> reporting only on public repositories, so the steps below don't work yet.
> They will once the repository is public. Until then, report a
> vulnerability to the maintainer (@mateusrodrigues) directly, through a
> private channel you already share with them, rather than in an issue,
> pull request or discussion.

Once the repository is public, report it privately through GitHub's private vulnerability reporting:

1. Go to this repository's **Security** tab.
2. Choose **Report a vulnerability**
   (<https://github.com/mateusrodrigues/baud/security/advisories/new>).
3. Describe the problem, the affected component and commit, how to reproduce
   it, and the impact you expect.

The report is visible only to you and the maintainer. The maintainer will
acknowledge it, work on a fix with you in the private advisory, agree with you
on when to disclose, and credit you in the advisory unless you'd rather not be
named.

## Scope

In scope:

- **The server** (`crates/server`): the daemon, the PTY layer, session and
  program resume, and anything that listens on a socket.
- **Authentication and pairing** (`crates/auth`): device keys, the
  authorized device list, pairing, and access scopes (for example, a
  read-only or input-only device getting more than its scope allows).
- **The protocol** (`crates/proto`, `spec/`): the wire protocol and its
  encrypted channel, and the handling of OSC 7501 and OSC 7577 sequences.
- **The clients**: the shared client core (`crates/client-core`,
  `crates/ffi`, `crates/vt`), the `baud` CLI (`crates/cli`) and the native
  apps in `apps/`.

Out of scope:

- Problems that need an attacker who already runs code as your user on the
  server or client.
- Bugs in third-party dependencies with no Baud-specific impact. Report those
  upstream; tell us if Baud needs to react.
- Code in other repositories, including distro packages, unless the flaw
  comes from this repository.

## Security invariants

Baud holds to these rules. Anything that breaks one is a vulnerability, even
when no full exploit exists:

- **No network listener without key authentication.** The server never
  accepts a network connection from a client that hasn't authenticated with
  an enrolled device key.
- **Resume trust rules are default-deny.** A program is resumed only when a
  trust rule explicitly allows it.
- **Never resume a session as root.**
