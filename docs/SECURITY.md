# Security

## Model

- **Devices** authenticate with Basic Auth (required by the protocol) - always behind TLS (reverse proxy).
  The password is verified by a new IMAP login and passed on to SMTP/DAV. It is never written to disk. While a Ping
  hangs (and about 90 s after it) it stays in memory for the IMAP push connection. The login cache keeps only
  HMAC-SHA256(login, password) with a random key generated at process start, for `security.auth_cache_secs`
  (default 300): a changed password ends access after at most that time, or at once with **Mailboxes -> Log out**.
- **The IMAP pool** keeps authenticated connections keyed by the same HMAC - a connection is only reused for a
  request with identical credentials, and never accepted as proof of a password.
- **The panel** is a separate listener (loopback by default; another address requires explicit consent).
  Administrator passwords: argon2id. Session: random 256-bit token in an `HttpOnly; SameSite=Strict` cookie
  (`Secure` over HTTPS); only its SHA-256 is stored. Every modifying request needs the CSRF header. The first
  administrator can only be created with a one-time token from the CLI (valid 60 minutes). Sessions end after
  `panel.session_ttl_minutes` without activity and at the latest `panel.session_max_hours` after the login.
  Optional two-factor login (TOTP) on the Security page.
- **Panel headers:** strict CSP (`script-src 'self'`, no inline code), `X-Frame-Options: DENY`, `nosniff`,
  `Referrer-Policy: no-referrer`, COOP.

## Abuse protection

- Lockout after `auth_fail_max` failures per account and network, `3x` per network, within the window; HTTP 429 with
  `Retry-After`. A network is an IPv4 address or an IPv6 /64. Attempts that are still being verified count too.
- `10x` failures lock an account for all networks it has not logged in from before (distributed guessing). Verified
  credentials and known networks are exempt, so strangers cannot lock the owner out.
- Autodiscover shares these counters and `eas_allowed_networks`.
- fail2ban friendly log line:
  `authentication failed user=jan@example.com ip=203.0.113.7 service=activesync`
  ```ini
  # /etc/fail2ban/filter.d/active-push.conf
  [Definition]
  failregex = ^.*WARN authentication failed user=\S+ ip=<HOST> service=\S+$
  journalmatch = _SYSTEMD_UNIT=active-push.service
  ```
  Keep the `^` and `$`. Check with `fail2ban-regex systemd-journal active-push`.
- Panel: 5 failed logins in 10 minutes lock the network for 15 minutes; constant verification cost even for unknown
  accounts.
- Limits: request size (`sync.max_request_mb`), attachments, messages, WBXML depth and element count, IMAP
  response size, timeouts on every backend operation, HTTP header read timeout.
- Unknown ActiveSync command names are counted as `Unknown` (no unbounded metric labels).
- XML (Autodiscover, WebDAV) is parsed without DTD/entities (XXE, billion laughs).
- The DAV client never sends requests to another scheme, host or port, neither for `href`s nor redirects (SSRF).
- Backends on other hosts need TLS with certificate verification unless `security.allow_insecure_backends` is set.
- Logins, device ids and device types are validated; SQL parameters are always bound.
- `smtp.enforce_from` always writes a single `From` with the account address and drops `Sender`; `Bcc` is stripped from the transmitted copy.

## Device control

- Provisioning policies (password, encryption, camera, maximum mail age ...). Changing a policy invalidates
  keys - devices must accept the policy again.
- Remote wipe (confirmed by typing the device id), device block, approval of new devices, mailbox block,
  blocked device types/User-Agents.
- Remote wipe works without provisioning as well. An acknowledged wipe blocks the device until an administrator
  unblocks it. A thief who knows the password can still register a new device id: change the password, and enable
  `security.require_device_approval`.
- Every administrative action is written to the audit log (who, what, when, from where).

## systemd

The service runs as `active-push` without privileges or capabilities, with `ProtectSystem=strict`,
`ProtectHome`, `PrivateTmp`, `PrivateDevices`, `MemoryDenyWriteExecute`, a system call filter and write access
only to `/var/lib/active-push`. The database is `0600`, the directory `0700`, `UMask=0077`.

## Recommendations

1. TLS only at the reverse proxy, with HSTS; ActivePush on `127.0.0.1`.
2. Panel through an SSH tunnel or VPN. If exposed - TLS + `panel.allowed_networks`.
3. SMTP submission with `reject_sender_login_mismatch`.
4. Enable `security.require_device_approval` in company environments.
5. Set a Prometheus token only if you scrape metrics; the endpoint then lives on the panel port.
6. If Dovecot accepts logins with and without the domain, set `general.default_domain` or `login_format: full_email`,
   otherwise a block of one form does not cover the other.
7. Postfix: `smtpd_forbid_bare_newline = normalize`; loopback clients are exempt from it by default.
8. Run `cargo audit` regularly when you build the package yourself.
9. `logging.log_wbxml` contains message content - only for short diagnosis.
