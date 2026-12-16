# Security Policy

## Credential & Runtime Handling

Lyra handles sensitive Apple Music session tokens and downloads third-party Android
libraries at runtime:

- **Credentials:** Library tokens are stored in your system credential store (Secret Service
  keyring), falling back to `~/.config/lyra/credentials.json` with owner-only (`0600`)
  permissions. Credentials are redacted from logs.
- **FairPlay libraries:** Downloaded directly from HTTPS sources pinned to exact commits in
  [`android/fairplay-libs.lock`](android/fairplay-libs.lock). Every file is verified against
  its pinned SHA-256 checksum before being moved into place.
- **Sign-in:** Lyra has one sign-in, the in-process Apple ID sign-in. The password goes only
  to Apple, is dropped from memory once the request is made, and is never saved.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Instead, report vulnerabilities privately through
[GitHub Security Advisories](https://github.com/vekhyat/lyra/security/advisories/new) with:

- A description of the issue and its potential impact
- Steps to reproduce or a proof of concept
- Your Lyra version / commit hash and Linux environment

You can expect an initial response within a few days and coordinated disclosure once a fix
is ready.
