# Changelog

## 0.1.14 - 2027-01-01

Security release: fixes all findings of an audit of 0.1.13. Upgrading is recommended for every installation.

**Please read before upgrading**

- After an acknowledged remote wipe the device stays **blocked**; use *Unblock* to let it sync again.
- Saving settings is refused when passwords would go to a backend on another host without TLS or without certificate
  verification. Existing installations keep running and log a warning; enable TLS or tick *Allow backends without
  TLS* (`security.allow_insecure_backends`).
- Panel sessions end 12 hours after the login (`panel.session_max_hours`).
- `smtp.sendmail_path` can no longer be changed in the panel, only with `active-push config apply`.
- Building needs Rust 1.94 or newer. The service gets memory and task limits (`MemoryMax=2G`).
- fail2ban users: replace the filter with the one in `docs/SECURITY.md`.

**Fixed - high**

- A crafted invitation (`text/calendar` part) in an incoming mail could block server threads for minutes; line
  unfolding is now linear and invitations above 1 MB are treated as attachments.
- WBXML string table references could expand a small request to gigabytes of memory; decoded text is now bounded.
- A changed password or disabled account kept working for as long as a device stayed active, because pooled IMAP
  connections were accepted as proof. Expired credentials are now always verified with a new IMAP login.
- The password guessing limit could be bypassed with parallel requests, by rotating IPv6 addresses and through
  Autodiscover. Attempts in progress now count, IPv6 is counted per /64, and Autodiscover uses the same counters and
  obeys `security.eas_allowed_networks`.

**Fixed - medium**

- Unauthenticated clients could forge log lines and make fail2ban ban other addresses.
- Anyone could lock a mailbox out with a few wrong passwords. Lockouts now apply per account *and* network; verified
  credentials and networks the user has logged in from are not affected by attempts from elsewhere.
- IMAP answers such as `NO [UNAVAILABLE]` were counted as wrong passwords; they now give HTTP 503.
- Remote wipe is enforced with provisioning switched off, an acknowledgement is only accepted after the wipe was sent,
  and a block or wipe applies to both login forms (`jan` and `jan@default-domain`).
- SMTP smuggling through bare LF/CR in messages (lettre RUSTSEC-2026-0561): lettre updated, line endings normalised.
- `smtp.enforce_from` could be bypassed with a second `From` header or address, or with `Sender`.
- Calendar items with absurd `DURATION` or non-ASCII `BYDAY` stopped the synchronisation of the whole calendar. A
  converter failure now skips only the affected item.
- HTML to text conversion took quadratic time for text with many `&`.
- Sync responses hold at most 64 MB of messages in memory; messages above `sync.max_mail_mb` (100) are sent as headers
  with a notice.

**Fixed - low**

- Failed panel logins no longer store arbitrary names; audit entries are limited in size; panel login body limit 8 KB.
- DAV: no credentials to another scheme/host, also after redirects; response size limit; `.` and `..` item ids refused.
- The client address is taken from the last of several `X-Forwarded-For` lines.
- Access lists, policies and lockouts treat `jan` and `jan@default-domain` as one account.
- Time limits for request bodies, connection limits, warning when ActiveSync listens without TLS on a public address.
- Blocking a mailbox ends its hanging Pings immediately. Log output is free of colour codes unless written to a terminal.

**New**

- Two-factor login (TOTP) for the panel; `active-push admin disable-totp --username NAME` for a lost phone.
- Mailboxes page: *Log out* makes all devices of a mailbox prove their password again.
- `build-release.sh` runs `cargo audit` and the security regression tests, and signs artifacts with `SIGN_KEY=...`.
- `tools/dev/seed-backends.py` creates the data the end-to-end test expects.

Dependencies: lettre 0.11.27, quick-xml 0.43, serde_json 1.0.158, url 2.5.9, sqlx 0.9 (SQLite 3.5x), rustls-pemfile removed.

## 0.1.13 - 2026-11-24

- Instant push: hanging Ping/Sync requests are woken by the IMAP server itself instead of waiting for the next
  poll. ActivePush keeps one shared watcher per user while any of the user's devices holds a Ping, using IMAP
  NOTIFY (RFC 5465) for all watched folders when the server offers it, otherwise IDLE (RFC 2177) per folder
  (INBOX first). Only standard IMAP is used. Measured against Dovecot: Ping answers ~0.5 s after delivery
  (previously up to `ping.check_interval_secs`). Hints are always verified with STATUS; polling remains as a
  fallback for uncovered folders, calendars, contacts and while a push connection reconnects (exponential backoff).
- New settings `ping.push_mode` (`auto`/`notify`/`idle`/`poll`), `ping.push_connections` (default 2) and
  `ping.idle_renew_secs` (default 1500). The default polling interval for new installations is now 10 s.
- New mail is reported immediately when UIDNEXT grows, without listing the whole folder first.
- Requests whose connection is closed before the answer (client gone or reverse proxy timeout) are no longer
  invisible: they are recorded as `499 aborted after Ns`, release their Live push slot and in-flight entry, and
  Pings cut off this way are logged with the heartbeat they asked for. Overview and Live show a warning when
  Pings are repeatedly cut off, pointing at proxy timeouts and HTTP/3.
- Live page: new column with the change detection method of every held Ping (NOTIFY / IDLE / POLL).
- Docs: reverse proxy requirements for long Pings (RustProxy response-header timeout, HTTP/3).

## 0.1.12 - 2026-11-09

- Autodiscover diagnostics now use an address in the tested domain instead of `diagnostics@invalid`, avoiding false `ErrorCode 600` responses when domain restrictions are enabled.
- Autodiscover diagnostics no longer treat HTTP 200 responses containing an Autodiscover `<ErrorCode>` as successful.

## 0.1.11 - 2026-11-09

- Protocol/state correctness: Provision phase 2 now requires the temporary key actually issued in phase 1; account-only
  wipe acknowledgements keep the correct state. Sync no longer removes state after a failed backend delete, masks Fetch
  backend failures as missing items, or treats malformed client values as wrapped `u8` values.
- IMAP safety: transient listing failures no longer look like an empty mailbox; non-UIDPLUS deletes avoid unsafe global
  `EXPUNGE`; MoveItems no longer guesses the newest destination UID under concurrent delivery and uses pre/post state plus
  exact-message matching when needed.
- ItemOperations and parsers: empty/ranged attachments and multipart offsets are bounds checked; backend attachment errors
  are distinguished from not-found; Unicode in skipped HTML/script content, malformed birthdays and date-only iCalendar
  values can no longer trigger byte-boundary panics.
- Folder operations now reject system-only folder types, invalid parents, cycles and duplicate sibling names. Unsupported
  legacy collection commands are no longer advertised to clients.
- Policies/configuration: policy names, references, assignments and numeric ranges are validated; invalid stored settings
  fail clearly at startup instead of allowing later request-time panics. Concurrent settings writes use revision checks and
  in-process application is serialized so an older save cannot overwrite a newer live configuration.
- Administration/database: password changes, session revocation, setup, device/state mutations and panel queries propagate
  SQLite failures instead of reporting false success/empty results. Setup/admin creation is transactional and settings saves
  detect stale browser sessions.
- Proxy/security: forwarded scheme/host values are trusted only from configured proxies; Autodiscover rechecks the resolved
  mailbox domain after authentication and records actual request/response sizes.
- Reliability: Ping retains the last known signature across transient backend errors; DAV response-body failures propagate;
  GAL and SmartReply/SmartForward no longer silently turn backend failures into empty/simplified operations.
- Metrics and limits use saturating/checked arithmetic where counters, retention windows or request sizes could overflow;
  hourly metric events are attributed to their actual hour and failed SQLite flushes are retained for retry.
- Panel navigation aborts stale requests from the previous page and periodic polling is single-flight, preventing late
  responses from mutating a newly opened view; logout reports server-side revocation failures instead of silently ignoring them.

## 0.1.10 - 2026-11-09

- Devices: on narrow phone screens, the dense desktop table now becomes a readable card-style list instead of
  squeezing columns until mailbox addresses wrap vertically. Mailbox buttons use the available width and keep
  device, OS, ActiveSync version, last-seen, IP, request count and state legible without horizontal scrolling.

## 0.1.9 - 2026-11-09

- Administration panel: mobile/Safari usability pass. Logs now wrap and remain readable, the top user controls and
  auto-refresh control use a stable mobile layout, and the session action is labelled Log out / Wyloguj.
- Periodic refreshes preserve document and horizontal table scroll positions; the Overview is no longer fully
  rebuilt on Safari resize events caused by browser chrome, and theme changes keep the current scroll position.
- iPhone/iPad form controls use a mobile-safe font size to prevent Safari focus zoom; touch targets, card headers,
  policy actions, live feeds, dialogs, toasts, tables and long diagnostic/code content adapt better to narrow screens.
- Live, Devices, Mailboxes and Audit refreshes avoid unnecessary DOM replacement and preserve table position;
  chart values can also be inspected by tapping.

## 0.1.8 - 2026-11-08

- Port 8081 landing page reduced to the flat application logo centred on the page (no gradients, shadows, text
  or status indicator).

## 0.1.7 - 2026-11-08

- Port 8081: `/` serves a small landing page with the application logo (self-contained, no scripts, CSP pinned by
  hash, light and dark theme) instead of plain text; `/favicon.svg` added. `/healthz` and every other path unchanged.

## 0.1.6 - 2026-11-08

- Autodiscover: the panel page lists the last 30 requests as received (headers without credentials, login as typed,
  request and response bodies) to debug phones that still ask for the server. A 200 response carrying an
  Autodiscover error (e.g. unsupported schema) is labelled "invalid request" in Live instead of "ok".

## 0.1.5 - 2026-11-08

- Autodiscover: iOS sends the same password twice, with `user@domain` and with the bare `user`; IMAP servers that
  only know the full address refused the second attempt and the phone treated the whole Autodiscover as failed
  (manual "Server" field). When the bare name is the local part of the requested address, the full address is now
  tried first, then the name as given.

## 0.1.4 - 2026-11-07

- Autodiscover: several domains, each optionally with its own ActiveSync URL - one line per domain, e.g.
  `example.org https://mail.example.org/Microsoft-Server-ActiveSync`. Without a URL the global Public ActiveSync URL
  applies; an empty list serves every domain. Diagnostics use the per-domain URL.

## 0.1.3 - 2026-11-07

- New panel page **Autodiscover**: list of served e-mail domains, public ActiveSync URL and per-domain diagnostics
  (DNS A/AAAA/SRV, endpoint probes with certificate/redirect detection, ActiveSync URL, verdict, recommended DNS
  records and nginx block). When a domain list is set, other domains are refused.
- Built-in minimal DNS client (no new dependencies). Responses carry an `X-ActivePush` marker so the diagnostics can
  tell ActivePush from another application behind the proxy.

## 0.1.2 - 2026-11-07

- Autodiscover: every attempt (including the unauthenticated first request iOS sends, wrong host, backend errors)
  is now logged (`active_push::autodiscover`) and shown in Live with the host it arrived on; a request without
  `AcceptableResponseSchema` is treated as MobileSync. See docs/TROUBLESHOOTING.md ("iPhone asks for the server").

## 0.1.1 - 2026-11-05

- Fix: devices migrated from Z-Push looping on unknown collection ids (`collection ... not found`) - such ids are
  now removed from the device with a FolderHierarchy Delete on the next FolderSync.
- Counting: devices are physical phones (DeviceId); mailboxes are counted separately; partnerships shown too.
  Devices page groups all mailboxes of one phone in one row; Users page renamed to Mailboxes with
  "same device as" column.
- Panel: English by default, spacing between cards, styled select dropdowns, non-overlapping live stream
  columns, chart axis labels no longer clipped, database size on Overview.
- Port 8081: plain text on `/`, plain 404 elsewhere, `/healthz` also checks the database.
- Retention: hourly WAL checkpoint/truncate, incremental auto-vacuum, pruning of id maps and very old states,
  inactive devices removed after 180 days by default, bounded in-memory caches, unknown command names
  normalised.
- `probe`: `--device-id`, `--device-type`, `--model`.
- Documentation in English with screenshots (`docs/PANEL.md`), new `LOGS.md` and `TROUBLESHOOTING.md`.

## 0.1.0 - 2026-11-05

First release: complete rewrite of Z-Push (combined backend: IMAP/SMTP + CalDAV + CardDAV) in Rust.

- ActiveSync 2.5-14.1, every command used by iOS, Android and Outlook.
- Push (Ping, hanging Sync) with cheap change detection.
- Administration panel: overview, live traffic, devices (remote wipe, blocks, approval), mailboxes, backends with
  connection tests, ActiveSync settings, policies, security, logs and audit.
- Login lockouts, access lists, audit, Prometheus.
- .deb package, sandboxed systemd unit, Z-Push config importer, `admin/config/device/probe` CLI.
