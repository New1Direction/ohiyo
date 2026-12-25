# Security Policy

Ohiyo is an end-to-end-encrypted chat app, so we take security reports
seriously and we're grateful for them. Thank you for taking the time to help us
keep users safe.

## Reporting a vulnerability

**Please do not open a public issue, pull request, or discussion for a security
vulnerability.** Public reports tip off attackers before a fix is available.

Instead, report it privately through **GitHub Private Vulnerability Reporting**:

1. Go to the **Security** tab of this repository.
2. Click **Report a vulnerability**.
3. Fill in as much detail as you can.

This opens a private advisory visible only to you and the maintainers. If for
some reason you can't use the Security tab, open a minimal public issue that
says only "I'd like to report a security issue privately" — with no details — and
a maintainer will follow up with a private channel.

### What to include

A good report is much easier to act on. Where you can, include:

- A clear description of the issue and its impact.
- Steps to reproduce, or a small proof of concept.
- The affected component (`server/`, `client/`, the Tauri desktop shell, the
  plugin sandbox, the encryption layer, etc.) and version or commit.
- Any suggested fix or mitigation, if you have one in mind.

## Our commitment

This is an early, volunteer-run project, so we'll be honest about scope:

- We aim to **acknowledge your report within 5 business days**.
- We'll keep you updated as we investigate and work toward a fix, in good faith.
- We'll credit you in the advisory once a fix ships, unless you'd rather stay
  anonymous.
- We won't take legal action against good-faith research that respects user
  privacy and avoids data destruction, service disruption, and access to data
  that isn't yours.

Please give us a reasonable window to ship a fix before any public disclosure,
and let's coordinate timing together.

## Scope

In scope: the Ohiyo server, web/desktop client, plugin sandbox, encryption and
key-handling code, authentication, and the deploy configuration in this repo.

Out of scope: vulnerabilities in third-party dependencies (please report those
upstream, though a heads-up is welcome), issues that require a fully compromised
device or a malicious server operator, and findings against infrastructure you
don't own. Please do not test against the hosted service at ohiyo.gg — run your
own local or self-hosted instance for testing.

## Dependency checks

CI audits the client Bun lockfile (including build dependencies), the Node worker
npm lockfile, the server/desktop/standalone-vault Cargo lockfiles, and the Python
browser engine's complete resolved requirements. JavaScript audits block all
severity levels; Rust audits also block unsoundness advisories that would
otherwise be warnings. Python updates are also checked weekly by Dependabot.
The existing server-only exception for RUSTSEC-2023-0071
(`rsa`, no fixed release) remains; it is not a claim that the issue is fixed.
The browser engine has one for CVE-2026-137940 (`pillow`, no fixed release): the
flaw is in `ImageMath`, which neither the engine nor `crawl4ai` uses. Remove it
once a patched Pillow is released.

The desktop currently carries a narrowly scoped, MIT-licensed GLib security
backport because Tauri's GTK3 dependency cannot use the fixed release. Its
[provenance, optimized regression checks and scanner limitations](client/src-tauri/vendor/README.md)
must be reviewed when updating desktop dependencies: local-path crates are not
covered by cargo-audit. Updating the browser-engine requirements does not update
an already-installed sidecar; an operator must reprovision it through the normal
approved setup process. None of these checks authorize automatic production
installs or deployments.

## A note on the cryptography

Ohiyo builds on standard primitives rather than inventing ciphers, but parts of the
design are our own and none of it has had an external audit. One-to-one encryption
uses the **Signal Protocol** (X3DH + Double Ratchet) through
`@privacyresearch/libsignal-protocol-typescript`, a community TypeScript port, not
Signal's own libsignal. Group encryption (sender keys), the voice-key exchange, the
safety number, attachment encryption and the recovery backup are Ohiyo's own
constructions on WebCrypto (AES-256-GCM, ECDSA P-256, PBKDF2); the desktop vault is our
own Rust code (an AES-256-GCM sealed file whose key lives in the OS keychain). Reports
about how we *use* the protocol — key handling, session management, trust and
verification flows, metadata exposure, or sandbox escapes — are exactly the kind of
thing we want to hear about.

Two-factor sign-in is standard TOTP (RFC 6238: HMAC-SHA1, 6 digits, 30-second steps, one
step of clock drift either way, and a code is accepted once). The shared secret is stored
AES-256-GCM encrypted, bound to its account, under a key derived with HKDF-SHA256 from
`OHIYO_TOTP_KEY` (or `JWT_SECRET`). Recovery codes are 80 random bits, stored as SHA-256
hashes, and work once each. The code step is a 5-minute, single-use challenge that gives up
after 10 wrong codes. An account gets 5 code tries a minute and at most 20 wrong codes an
hour, counted across sign-ins and kept in the database, so a restart doesn't reset them. It guards signing in
with a password, changing the password and deleting the account; linking a new device with
a code shown on a device that's already signed in doesn't ask for it again.

Voice/video is encrypted media (LiveKit FrameCryptor when the SFU is on, DTLS-SRTP
on the peer-to-peer mesh), but the WebRTC **signaling** channel rides the gateway:
establishing a call assumes the server relays offers/answers honestly. A malicious
server operator could disrupt or man-in-the-middle *call setup* — consistent with
the out-of-scope note above — so the integrity guarantee for voice is "honest
server."

Message content has a narrower guarantee than Signal's today. Encryption is opt-in per
conversation. And a contact's new device gets your message before you are told: your
client encrypts to every device the directory lists, then says "They added a new
device" in the chat (loudly, if you had verified them). So a malicious server, or
someone holding a stolen session, could add a device and read the message that reveals
it, and any you send before you act. It cannot add a reader you are never told about:
the client encrypts only to devices the directory lists, under the keys it lists, and a
message from a device the directory never showed raises the same notice. Removing a
device gives every group chat its account is in new keys. Compare safety numbers out of
band for conversations that matter. The current limits are listed in the
[README](README.md#known-limits-of-the-encryption).
