# Security policy

MeshRMM's server can control every computer it manages, so a flaw in it, the
Agent or the viewer can be serious. Thank you for reporting one privately.

## Report a vulnerability

Use GitHub's private reporting: open
[**Report a vulnerability**](https://github.com/gccody/MeshRMM/security/advisories/new)
on this repository's **Security** tab. Only the maintainers can see it. Please
don't open a public issue or pull request, which would show the flaw to
everyone before there is a fix.

Say, as far as you know:

- what an attacker needs to begin with (nothing, a user account and its
  permissions, a managed computer, a place on the network) and what they gain;
- the steps to reproduce it, or a proof of concept;
- the MeshRMM version, and the operating system of the computer it affects;
- whether anyone else knows of it, or you plan to publish it.

Remove passwords, tokens and customers' data from logs and screenshots first.

The maintainers answer in the report itself, work on the fix there, and
publish an advisory with the release that has it. They credit you in it unless
you ask them not to.

## Supported versions

Only the [latest release](https://github.com/gccody/MeshRMM/releases/latest)
gets security fixes. Upgrading the server also updates its Agents and viewers;
see [upgrades](docs/self-hosting.md#upgrades).

## Testing

Test on a server and computers of your own, or with their owner's permission.
MeshRMM is self-hosted: the maintainers run no server for other people and
can't allow you to test someone else's.

## What to look at

How MeshRMM protects itself is written down, so that you can check it:

- [Transport security](docs/transport-security.md): TLS, signaling and media
- [Users and roles](docs/users-and-roles.md): what each permission allows, and
  roles limited to some companies
- [Quick Support's threat model](docs/quick-support.md#threat-model)
- [Release signatures](docs/releases.md#release-signatures): which updates an
  Agent or viewer accepts

A flaw in a library MeshRMM uses is best reported to that library, unless the
way MeshRMM uses it is what makes it exploitable. In that case report it here
too.
