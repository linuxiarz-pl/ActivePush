//! Runtime settings. Persisted as JSON in SQLite, editable from the admin panel and hot-applied.
//! Defaults mirror Z-Push `config.php`, `backend/*/config.php` and `policies.ini`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum TlsMode {
    None,
    #[default]
    StartTls,
    Tls,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum LoginFormat {
    /// Use the login exactly as the device sent it (after stripping a Windows `DOMAIN\`).
    #[default]
    AsGiven,
    /// Use only the local part (`user` from `user@example.com`) - Z-Push USE_FULLEMAIL_FOR_LOGIN=false.
    LocalPart,
    /// Always use a full address; append `default_domain` when missing.
    FullEmail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct Settings {
    pub general: General,
    pub imap: ImapSettings,
    pub smtp: SmtpSettings,
    pub caldav: DavSettings,
    pub carddav: CardDavSettings,
    pub sync: SyncSettings,
    pub ping: PingSettings,
    pub provisioning: Provisioning,
    pub autodiscover: Autodiscover,
    pub security: Security,
    pub logging: Logging,
    pub panel: Panel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    /// Shown in the panel and used for autodiscover display name.
    pub server_name: String,
    /// IANA zone used for all-day events and recurring items when the device gives no zone.
    pub default_timezone: String,
    pub login_format: LoginFormat,
    /// Domain appended for FullEmail login and used for `{domain}` in templates.
    pub default_domain: String,
    /// If non-empty, only these domains may log in (lowercase).
    pub allowed_domains: Vec<String>,
    /// Template for the user's primary e-mail address. Placeholders: {login} {local} {domain}.
    pub email_template: String,
    /// Highest ActiveSync protocol version announced to devices.
    pub max_protocol: String,
}

impl Default for General {
    fn default() -> Self {
        General {
            server_name: "ActivePush".into(),
            default_timezone: "Europe/Warsaw".into(),
            login_format: LoginFormat::AsGiven,
            default_domain: String::new(),
            allowed_domains: vec![],
            email_template: "{login}".into(),
            max_protocol: "14.1".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ImapSettings {
    pub host: String,
    pub port: u16,
    pub security: TlsMode,
    pub verify_tls: bool,
    /// Optional namespace prefix (e.g. "INBOX.") - Z-Push IMAP_FOLDER_PREFIX.
    pub folder_prefix: String,
    pub folder_inbox: String,
    pub folder_sent: String,
    pub folder_drafts: String,
    pub folder_trash: String,
    pub folder_spam: String,
    pub folder_archive: String,
    /// Prefer RFC 6154 SPECIAL-USE flags over the names above.
    pub use_special_use: bool,
    /// Folders hidden from devices (exact names or `prefix*`).
    pub excluded_folders: Vec<String>,
    /// Mark messages \Seen before moving them to Trash - IMAP_AUTOSEEN_ON_DELETE.
    pub autoseen_on_delete: bool,
    /// Inline (true) or attached (false) forward body - IMAP_INLINE_FORWARD.
    pub inline_forward: bool,
    pub timeout_secs: u64,
    /// Keep authenticated connections for reuse between requests of the same user.
    pub pool_idle_secs: u64,
    pub pool_max_per_user: usize,
}

impl Default for ImapSettings {
    fn default() -> Self {
        ImapSettings {
            host: "127.0.0.1".into(),
            port: 143,
            security: TlsMode::None,
            verify_tls: true,
            folder_prefix: String::new(),
            folder_inbox: "INBOX".into(),
            folder_sent: "Sent".into(),
            folder_drafts: "Drafts".into(),
            folder_trash: "Trash".into(),
            folder_spam: "Junk".into(),
            folder_archive: "Archive".into(),
            use_special_use: true,
            excluded_folders: vec![],
            autoseen_on_delete: false,
            inline_forward: true,
            timeout_secs: 60,
            pool_idle_secs: 90,
            pool_max_per_user: 4,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SendMethod {
    #[default]
    Smtp,
    Sendmail,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SmtpAuth {
    None,
    /// Authenticate with the device user's own credentials (recommended with submission port).
    #[default]
    UserCredentials,
    /// Authenticate with a fixed relay account.
    Static,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SmtpSettings {
    pub method: SendMethod,
    pub host: String,
    pub port: u16,
    pub security: TlsMode,
    pub verify_tls: bool,
    pub auth: SmtpAuth,
    pub username: String,
    /// Secret - never returned by the API.
    pub password: String,
    pub sendmail_path: String,
    pub timeout_secs: u64,
    /// Store a copy of sent mail in the Sent folder when the device asks for it.
    pub save_in_sent: bool,
    /// Reject messages whose From is not one of the user's addresses (anti-spoofing).
    pub enforce_from: bool,
    pub max_message_mb: u64,
}

impl Default for SmtpSettings {
    fn default() -> Self {
        SmtpSettings {
            method: SendMethod::Smtp,
            host: "127.0.0.1".into(),
            port: 587,
            security: TlsMode::StartTls,
            verify_tls: false,
            auth: SmtpAuth::UserCredentials,
            username: String::new(),
            password: String::new(),
            sendmail_path: "/usr/sbin/sendmail".into(),
            timeout_secs: 60,
            save_in_sent: true,
            enforce_from: true,
            max_message_mb: 50,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DavSettings {
    pub enabled: bool,
    /// Base URL of the server, e.g. `https://dav.example.com`.
    pub base_url: String,
    /// Path to the user's calendar home. Placeholders: %u login, %l local part, %d domain.
    pub path: String,
    pub verify_tls: bool,
    /// Only collections whose path matches this regex (empty = all).
    pub include_regex: String,
    pub exclude_regex: String,
    pub timeout_secs: u64,
    /// Name of the default calendar (path segment); empty = first found.
    pub default_collection: String,
}

impl Default for DavSettings {
    fn default() -> Self {
        DavSettings {
            enabled: false,
            base_url: "https://127.0.0.1".into(),
            path: "/dav/calendars/%u/".into(),
            verify_tls: true,
            include_regex: String::new(),
            exclude_regex: String::new(),
            timeout_secs: 60,
            default_collection: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CardDavSettings {
    pub enabled: bool,
    pub base_url: String,
    pub path: String,
    pub verify_tls: bool,
    pub include_regex: String,
    pub exclude_regex: String,
    pub timeout_secs: u64,
    pub default_collection: String,
    /// Global address list collection (GAL search); empty = search the user's books.
    pub gal_path: String,
    pub gal_min_length: usize,
    pub max_picture_kb: usize,
}

impl Default for CardDavSettings {
    fn default() -> Self {
        CardDavSettings {
            enabled: false,
            base_url: "https://127.0.0.1".into(),
            path: "/dav/addressbooks/%u/".into(),
            verify_tls: true,
            include_regex: String::new(),
            exclude_regex: String::new(),
            timeout_secs: 60,
            default_collection: String::new(),
            gal_path: String::new(),
            gal_min_length: 3,
            max_picture_kb: 5120,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncSettings {
    /// SYNC_MAX_ITEMS - upper bound for WindowSize.
    pub max_items: u32,
    /// SYNC_FILTERTIME_MAX - 0 = no limit, otherwise EAS filter type 1..7.
    pub filter_time_max: u8,
    /// SYNC_CONFLICT_DEFAULT: true = server wins (overwrite PIM), false = client wins.
    pub server_wins: bool,
    pub max_attachment_mb: u64,
    /// Larger messages are synchronised as headers with a short notice.
    pub max_mail_mb: u64,
    pub max_request_mb: u64,
    /// Hanging Sync (Wait / HeartbeatInterval) bounds in seconds.
    pub heartbeat_min: u64,
    pub heartbeat_max: u64,
    /// Detect a device retrying the same SyncKey and shrink its window (loop detection).
    pub loop_detection: bool,
    /// Max seconds a Search waits - SEARCH_WAIT.
    pub search_wait_secs: u64,
    /// SEARCH_MAXRESULTS
    pub search_max_results: u32,
    /// Retry-After for 503 responses - RETRY_AFTER_DELAY.
    pub retry_after_secs: u64,
}

impl Default for SyncSettings {
    fn default() -> Self {
        SyncSettings {
            max_items: 512,
            filter_time_max: 0,
            server_wins: true,
            max_attachment_mb: 50,
            max_mail_mb: 100,
            max_request_mb: 60,
            heartbeat_min: 60,
            heartbeat_max: 3540,
            loop_detection: true,
            search_wait_secs: 10,
            search_max_results: 50,
            retry_after_secs: 300,
        }
    }
}

/// How Ping learns about mailbox changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PushMode {
    /// NOTIFY when the IMAP server offers it, otherwise IDLE, plus polling as fallback.
    #[default]
    Auto,
    /// Prefer NOTIFY (falls back to IDLE when the server does not offer it).
    Notify,
    /// IDLE only (one connection per watched mailbox).
    Idle,
    /// Polling only (Z-Push PING_INTERVAL behaviour).
    Poll,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PingSettings {
    /// PING_INTERVAL - how often backend changes are polled while a Ping hangs, for folders
    /// that are not watched by IMAP NOTIFY/IDLE (and for calendars/contacts).
    pub check_interval_secs: u64,
    /// PING_LOWER_BOUND_LIFETIME / PING_HIGHER_BOUND_LIFETIME.
    pub lifetime_min: u64,
    pub lifetime_max: u64,
    pub max_folders: usize,
    /// Change detection for mail folders.
    pub push_mode: PushMode,
    /// Extra IMAP connections per user used for NOTIFY/IDLE (shared by all devices of the
    /// user, open only while one of them has a Ping). 0 = polling only.
    pub push_connections: usize,
    /// Restart IDLE after this many seconds (RFC 2177 recommends < 29 minutes).
    pub idle_renew_secs: u64,
}

impl Default for PingSettings {
    fn default() -> Self {
        PingSettings {
            check_interval_secs: 10,
            lifetime_min: 60,
            lifetime_max: 3540,
            max_folders: 300,
            push_mode: PushMode::Auto,
            push_connections: 2,
            idle_renew_secs: 1500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Provisioning {
    pub enabled: bool,
    /// LOOSE_PROVISIONING - allow devices that never provision.
    pub loose: bool,
    pub default_policy: String,
    pub policies: Vec<Policy>,
    /// Per-user policy assignment: (username, policy name).
    pub user_policies: Vec<UserPolicy>,
}

impl Default for Provisioning {
    fn default() -> Self {
        Provisioning {
            enabled: true,
            loose: false,
            default_policy: "default".into(),
            policies: vec![Policy::default()],
            user_policies: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UserPolicy {
    pub username: String,
    pub policy: String,
}

/// All fields from Z-Push `policies.ini`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Policy {
    pub name: String,
    pub devpwenabled: bool,
    pub alphanumpwreq: bool,
    pub devencenabled: bool,
    pub attenabled: bool,
    pub mindevpwlenngth: u32,
    pub maxinacttimedevlock: u32,
    pub maxdevpwfailedattempts: u32,
    /// -1 = unlimited
    pub maxattsize: i64,
    pub allowsimpledevpw: bool,
    pub devpwexpiration: u32,
    pub devpwhistory: u32,
    pub allowstoragecard: bool,
    pub allowcam: bool,
    pub reqdevenc: bool,
    pub allowunsignedapps: bool,
    pub allowunsignedinstallationpackages: bool,
    pub mindevcomplexchars: u32,
    pub allowwifi: bool,
    pub allowtextmessaging: bool,
    pub allowpopimapemail: bool,
    /// 0 disabled, 1 handsfree only, 2 allowed
    pub allowbluetooth: u32,
    pub allowirda: bool,
    pub reqmansyncroam: bool,
    pub allowdesktopsync: bool,
    pub maxcalagefilter: u32,
    pub allowhtmlemail: bool,
    pub maxemailagefilter: u32,
    pub maxemailbodytruncsize: i64,
    pub maxemailhtmlbodytruncsize: i64,
    pub reqsignedsmimemessages: bool,
    pub reqencsmimemessages: bool,
    pub reqsignedsmimealgorithm: u32,
    pub reqencsmimealgorithm: u32,
    pub allowsmimeencalgneg: u32,
    pub allowsmimesoftcerts: bool,
    pub allowbrowser: bool,
    pub allowconsumeremail: bool,
    pub allowremotedesktop: bool,
    pub allowinternetsharing: bool,
    pub pwrecoveryenabled: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            name: "default".into(),
            devpwenabled: false,
            alphanumpwreq: false,
            devencenabled: false,
            attenabled: true,
            mindevpwlenngth: 4,
            maxinacttimedevlock: 900,
            maxdevpwfailedattempts: 8,
            maxattsize: -1,
            allowsimpledevpw: true,
            devpwexpiration: 0,
            devpwhistory: 0,
            allowstoragecard: true,
            allowcam: true,
            reqdevenc: false,
            allowunsignedapps: true,
            allowunsignedinstallationpackages: true,
            mindevcomplexchars: 3,
            allowwifi: true,
            allowtextmessaging: true,
            allowpopimapemail: true,
            allowbluetooth: 2,
            allowirda: true,
            reqmansyncroam: false,
            allowdesktopsync: true,
            maxcalagefilter: 0,
            allowhtmlemail: true,
            maxemailagefilter: 0,
            maxemailbodytruncsize: -1,
            maxemailhtmlbodytruncsize: -1,
            reqsignedsmimemessages: false,
            reqencsmimemessages: false,
            reqsignedsmimealgorithm: 0,
            reqencsmimealgorithm: 0,
            allowsmimeencalgneg: 2,
            allowsmimesoftcerts: true,
            allowbrowser: true,
            allowconsumeremail: true,
            allowremotedesktop: true,
            allowinternetsharing: true,
            pwrecoveryenabled: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Autodiscover {
    pub enabled: bool,
    /// Public ActiveSync URL handed to devices; empty = derived from the request Host.
    pub server_url: String,
    /// Validate credentials against IMAP before answering (recommended).
    pub require_auth: bool,
    /// E-mail domains Autodiscover is published for, optionally `domain https://host/Microsoft-Server-ActiveSync`. Used by the DNS/endpoint diagnostics in the
    /// panel; when non-empty, requests for addresses of other domains are refused.
    pub domains: Vec<String>,
}

impl Autodiscover {
    /// A list entry is `domain` or `domain <ActiveSync URL>` (whitespace or `=` separated).
    pub fn split_entry(e: &str) -> (String, Option<String>) {
        let e = e.trim();
        match e.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((d, u)) => {
                let u = u
                    .trim_start_matches(|c: char| c.is_whitespace() || c == '=')
                    .trim();
                (
                    crate::autodiag::normalize_domain(d),
                    (!u.is_empty()).then(|| u.to_string()),
                )
            }
            None => (crate::autodiag::normalize_domain(e), None),
        }
    }

    /// Served domains without their optional URLs.
    pub fn domain_names(&self) -> Vec<String> {
        self.domains
            .iter()
            .map(|e| Self::split_entry(e).0)
            .filter(|d| !d.is_empty())
            .collect()
    }

    pub fn serves(&self, domain: &str) -> bool {
        let d = crate::autodiag::normalize_domain(domain);
        self.domain_names().contains(&d)
    }

    /// ActiveSync URL for a domain: its own override, else the global setting (empty = derive from Host).
    pub fn url_for(&self, domain: &str) -> String {
        let d = crate::autodiag::normalize_domain(domain);
        self.domains
            .iter()
            .map(|e| Self::split_entry(e))
            .find(|(n, _)| *n == d)
            .and_then(|(_, u)| u)
            .unwrap_or_else(|| self.server_url.trim().to_string())
    }
}

impl Default for Autodiscover {
    fn default() -> Self {
        Autodiscover {
            enabled: true,
            server_url: String::new(),
            require_auth: true,
            domains: vec![],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Security {
    /// Failed logins per IP / per user before lockout.
    pub auth_fail_max: u32,
    pub auth_fail_window_secs: u64,
    pub lockout_secs: u64,
    /// Proxies whose forwarded-for header is trusted (CIDR). Default: loopback.
    pub trusted_proxies: Vec<String>,
    pub real_ip_header: String,
    /// If non-empty, only these client networks may use ActiveSync (CIDR).
    pub eas_allowed_networks: Vec<String>,
    /// Users that may never sync (lowercase logins).
    pub blocked_users: Vec<String>,
    /// If non-empty, only these users may sync.
    pub allowed_users: Vec<String>,
    /// New devices need administrator approval before they can sync.
    pub require_device_approval: bool,
    /// Device types (case-insensitive substring of DeviceType or User-Agent) that are refused.
    pub blocked_device_types: Vec<String>,
    /// LOGAUTHFAIL - log failed logins (fail2ban friendly line).
    pub log_auth_failures: bool,
    /// Successful credentials are cached (HMAC only, never plaintext) for this many seconds.
    pub auth_cache_secs: u64,
    /// Accept backends on other hosts without TLS or certificate verification.
    pub allow_insecure_backends: bool,
}

impl Default for Security {
    fn default() -> Self {
        Security {
            auth_fail_max: 8,
            auth_fail_window_secs: 600,
            lockout_secs: 900,
            trusted_proxies: vec!["127.0.0.1/32".into(), "::1/128".into()],
            real_ip_header: "X-Forwarded-For".into(),
            eas_allowed_networks: vec![],
            blocked_users: vec![],
            allowed_users: vec![],
            require_device_approval: false,
            blocked_device_types: vec![],
            log_auth_failures: true,
            auth_cache_secs: 300,
            allow_insecure_backends: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Logging {
    /// Log decoded WBXML of requests and responses (debug only; contains mail data!).
    pub log_wbxml: bool,
    /// Users with verbose (WBXML) logging regardless of global setting - LOGUSERLEVEL.
    pub debug_users: Vec<String>,
    /// Lines kept in memory for the panel log viewer.
    pub ring_size: usize,
    /// Days of hourly statistics kept in the database.
    pub stats_retention_days: u32,
    /// Days of audit log kept.
    pub audit_retention_days: u32,
}

impl Default for Logging {
    fn default() -> Self {
        Logging {
            log_wbxml: false,
            debug_users: vec![],
            ring_size: 2000,
            stats_retention_days: 90,
            audit_retention_days: 365,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Panel {
    /// A session ends after this many minutes without activity ...
    pub session_ttl_minutes: u64,
    /// ... and at the latest this many hours after the login.
    pub session_max_hours: u64,
    /// Bearer token for /metrics (Prometheus). Empty = metrics endpoint disabled. Secret.
    pub prometheus_token: String,
    /// Remove devices not seen for this many days (0 = never) - like `z-push-admin -a fixstates`.
    pub device_inactive_days: u32,
    /// If non-empty, the panel only answers these client networks (CIDR).
    pub allowed_networks: Vec<String>,
}

impl Default for Panel {
    fn default() -> Self {
        Panel {
            session_ttl_minutes: 480,
            session_max_hours: 12,
            prometheus_token: String::new(),
            device_inactive_days: 180,
            allowed_networks: vec![],
        }
    }
}

/// JSON pointers of secret values. They are blanked on read and kept when an update sends "".
pub const SECRET_FIELDS: &[&str] = &["/smtp/password", "/panel/prometheus_token"];

impl Settings {
    pub fn validate(&self) -> Result<(), String> {
        if self.autodiscover.domains.len() > 50 {
            return Err("at most 50 Autodiscover domains".into());
        }
        for e in &self.autodiscover.domains {
            let (d, url) = Autodiscover::split_entry(e);
            if !crate::autodiag::valid_domain(&d) {
                return Err(format!("invalid Autodiscover domain: {e}"));
            }
            if let Some(u) = url {
                let ok = url::Url::parse(&u)
                    .map(|p| p.scheme() == "https" && p.host_str().is_some())
                    .unwrap_or(false);
                if !ok {
                    return Err(format!(
                        "invalid ActiveSync URL for {d} (needs https://...): {u}"
                    ));
                }
            }
        }
        if self.imap.host.trim().is_empty() {
            return Err("IMAP host is required".into());
        }
        if self.imap.port == 0 {
            return Err("IMAP port is invalid".into());
        }
        if self
            .general
            .default_timezone
            .parse::<chrono_tz::Tz>()
            .is_err()
        {
            return Err(format!(
                "Unknown time zone '{}'",
                self.general.default_timezone
            ));
        }
        if !["2.5", "12.0", "12.1", "14.0", "14.1"].contains(&self.general.max_protocol.as_str()) {
            return Err("max_protocol must be one of 2.5, 12.0, 12.1, 14.0, 14.1".into());
        }
        for (name, d) in [
            ("CalDAV", &self.caldav.base_url),
            ("CardDAV", &self.carddav.base_url),
        ] {
            if !d.is_empty() && url::Url::parse(d).is_err() {
                return Err(format!("{name} base URL is invalid"));
            }
        }
        for r in [
            &self.caldav.include_regex,
            &self.caldav.exclude_regex,
            &self.carddav.include_regex,
            &self.carddav.exclude_regex,
        ] {
            if !r.is_empty() && regex::Regex::new(r).is_err() {
                return Err(format!("Invalid regular expression: {r}"));
            }
        }
        for n in self
            .security
            .trusted_proxies
            .iter()
            .chain(self.security.eas_allowed_networks.iter())
            .chain(self.panel.allowed_networks.iter())
        {
            if crate::util::Cidr::parse(n).is_none() {
                return Err(format!(
                    "Invalid network '{n}' (expected CIDR, e.g. 10.0.0.0/8)"
                ));
            }
        }
        if self.provisioning.policies.is_empty() {
            return Err("At least one policy is required".into());
        }
        let mut policy_names = std::collections::HashSet::new();
        for p in &self.provisioning.policies {
            let name = p.name.trim();
            if name.is_empty() {
                return Err("Policy name cannot be empty".into());
            }
            if name != p.name {
                return Err(format!(
                    "Policy name cannot have leading/trailing whitespace: '{}'",
                    p.name
                ));
            }
            if !policy_names.insert(name) {
                return Err(format!("Duplicate policy name: {name}"));
            }
            if p.maxattsize < -1 || p.maxemailbodytruncsize < -1 || p.maxemailhtmlbodytruncsize < -1
            {
                return Err(format!("Policy '{name}' has a byte limit below -1"));
            }
            if p.allowbluetooth > 2 {
                return Err(format!("Policy '{name}': allowbluetooth must be 0..2"));
            }
            if p.allowsmimeencalgneg > 2 {
                return Err(format!("Policy '{name}': allowsmimeencalgneg must be 0..2"));
            }
            if p.maxemailagefilter > 5 {
                return Err(format!("Policy '{name}': maxemailagefilter must be 0..5"));
            }
            if p.maxcalagefilter != 0 && !(4..=7).contains(&p.maxcalagefilter) {
                return Err(format!(
                    "Policy '{name}': maxcalagefilter must be 0 or 4..7"
                ));
            }
        }
        if self.provisioning.default_policy.trim() != self.provisioning.default_policy {
            return Err("Default policy name cannot have leading/trailing whitespace".into());
        }
        if !policy_names.contains(self.provisioning.default_policy.as_str()) {
            return Err("Default policy does not exist".into());
        }
        let mut assigned_users = std::collections::HashSet::new();
        for a in &self.provisioning.user_policies {
            let user = a.username.trim();
            if user.is_empty() {
                return Err("Policy assignment username cannot be empty".into());
            }
            if user != a.username {
                return Err(format!(
                    "Policy assignment username has leading/trailing whitespace: '{}'",
                    a.username
                ));
            }
            if a.policy.trim() != a.policy {
                return Err(format!(
                    "Policy assignment for '{user}' has whitespace around the policy name"
                ));
            }
            if !assigned_users.insert(user.to_ascii_lowercase()) {
                return Err(format!("Duplicate policy assignment for user: {user}"));
            }
            if !policy_names.contains(a.policy.as_str()) {
                return Err(format!(
                    "Policy assignment for '{user}' references unknown policy '{}'",
                    a.policy
                ));
            }
        }
        if self.sync.max_items == 0 || self.sync.max_items > 2000 {
            return Err("sync.max_items must be 1..2000".into());
        }
        if !(1..=200).contains(&self.sync.max_mail_mb) {
            return Err("sync.max_mail_mb must be 1..200".into());
        }
        if !(1..=720).contains(&self.panel.session_max_hours) {
            return Err("panel.session_max_hours must be 1..720".into());
        }
        if self.sync.filter_time_max > 7 {
            return Err("sync.filter_time_max must be 0..7".into());
        }
        if self.sync.heartbeat_min > self.sync.heartbeat_max {
            return Err("sync heartbeat min > max".into());
        }
        if self.ping.check_interval_secs < 5 {
            return Err("ping.check_interval_secs must be >= 5".into());
        }
        if self.ping.lifetime_min > self.ping.lifetime_max {
            return Err("ping lifetime min > max".into());
        }
        if self.ping.push_connections > 20 {
            return Err("ping.push_connections must be 0..20".into());
        }
        if !(60..=1740).contains(&self.ping.idle_renew_secs) {
            return Err("ping.idle_renew_secs must be 60..1740".into());
        }
        if self.smtp.method == SendMethod::Sendmail
            && !std::path::Path::new(&self.smtp.sendmail_path).is_absolute()
        {
            return Err("sendmail_path must be absolute".into());
        }
        Ok(())
    }

    /// Full form of a login: many IMAP servers accept both `jan` and `jan@example.com` for one
    /// mailbox, so access lists, policies and lockouts must treat them as the same account.
    pub fn canonical_login(&self, login: &str) -> String {
        let l = login.to_lowercase();
        let d = self.general.default_domain.trim();
        if l.contains('@') || d.is_empty() {
            l
        } else {
            format!("{l}@{}", d.to_lowercase())
        }
    }

    /// The other form a device could use for the same mailbox, if there is one.
    pub fn login_alias(&self, login: &str) -> Option<String> {
        let d = self.general.default_domain.trim().to_lowercase();
        if d.is_empty() || self.general.login_format != LoginFormat::AsGiven {
            return None;
        }
        match login.rsplit_once('@') {
            Some((l, dom)) => dom.eq_ignore_ascii_case(&d).then(|| l.to_string()),
            None => Some(format!("{login}@{d}")),
        }
    }

    /// Backends on other hosts that would receive passwords without an authenticated TLS
    /// connection.
    pub fn insecure_backends(&self) -> Vec<String> {
        let mut v = Vec::new();
        let mut check = |name: &str, host: &str, tls: TlsMode, verify: bool| {
            if is_loopback_host(host) {
                return;
            }
            if tls == TlsMode::None {
                v.push(format!("{name} ({host}) without encryption"));
            } else if !verify {
                v.push(format!("{name} ({host}) without certificate verification"));
            }
        };
        check(
            "IMAP",
            &self.imap.host,
            self.imap.security,
            self.imap.verify_tls,
        );
        if self.smtp.method == SendMethod::Smtp && self.smtp.auth != SmtpAuth::None {
            check(
                "SMTP",
                &self.smtp.host,
                self.smtp.security,
                self.smtp.verify_tls,
            );
        }
        for (name, on, url, verify) in [
            (
                "CalDAV",
                self.caldav.enabled,
                &self.caldav.base_url,
                self.caldav.verify_tls,
            ),
            (
                "CardDAV",
                self.carddav.enabled,
                &self.carddav.base_url,
                self.carddav.verify_tls,
            ),
        ] {
            if let (true, Ok(u)) = (on, url::Url::parse(url)) {
                let tls = if u.scheme() == "https" {
                    TlsMode::Tls
                } else {
                    TlsMode::None
                };
                check(name, u.host_str().unwrap_or(""), tls, verify);
            }
        }
        v
    }

    pub fn policy_for(&self, user: &str) -> &Policy {
        let name = self
            .provisioning
            .user_policies
            .iter()
            .find(|u| {
                self.canonical_login(&u.username)
                    .eq_ignore_ascii_case(&self.canonical_login(user))
            })
            .map(|u| u.policy.as_str())
            .unwrap_or(&self.provisioning.default_policy);
        self.provisioning
            .policies
            .iter()
            .find(|p| p.name == name)
            .or_else(|| self.provisioning.policies.first())
            .expect("validated: at least one policy")
    }

    pub fn timezone(&self) -> chrono_tz::Tz {
        self.general
            .default_timezone
            .parse()
            .unwrap_or(chrono_tz::Europe::Warsaw)
    }

    /// Remove secrets for display.
    pub fn redacted(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        for p in SECRET_FIELDS {
            if let Some(x) = v.pointer_mut(p) {
                let set = x.as_str().map(|s| !s.is_empty()).unwrap_or(false);
                *x = serde_json::Value::String(if set { "__SET__".into() } else { String::new() });
            }
        }
        v
    }

    /// Merge an update from the panel: secret fields that are "__SET__" or missing keep the old value.
    pub fn merge_update(&self, incoming: serde_json::Value) -> Result<Settings, String> {
        let old = serde_json::to_value(self).map_err(|e| e.to_string())?;
        // deep-merge: a partial document only changes the keys it contains
        let mut incoming = {
            let mut base = old.clone();
            json_merge(&mut base, incoming);
            base
        };
        for p in SECRET_FIELDS {
            let keep = match incoming.pointer(p) {
                None => true,
                Some(v) => v.as_str() == Some("__SET__"),
            };
            if keep {
                if let (Some(dst), Some(src)) = (incoming.pointer_mut(p), old.pointer(p)) {
                    *dst = src.clone();
                }
            }
        }
        let s: Settings =
            serde_json::from_value(incoming).map_err(|e| format!("Invalid settings: {e}"))?;
        s.validate()?;
        // Checked when settings are saved, not when they are loaded: an existing installation
        // must still start after an upgrade (it logs a warning instead).
        let insecure = s.insecure_backends();
        if !insecure.is_empty() && !s.security.allow_insecure_backends {
            return Err(format!(
                "Passwords would be sent unprotected: {}. Enable TLS with certificate verification, or set security.allow_insecure_backends if the network is trusted",
                insecure.join(", ")
            ));
        }
        Ok(s)
    }
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().trim_matches(['[', ']']);
    h.eq_ignore_ascii_case("localhost")
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| crate::util::normalize(ip).is_loopback())
}

fn json_merge(base: &mut serde_json::Value, patch: serde_json::Value) {
    match (base, patch) {
        (serde_json::Value::Object(b), serde_json::Value::Object(p)) => {
            for (k, v) in p {
                json_merge(b.entry(k).or_insert(serde_json::Value::Null), v);
            }
        }
        (b, p) => *b = p,
    }
}

pub fn expand_user_template(tpl: &str, login: &str, default_domain: &str) -> String {
    let (local, domain) = match login.split_once('@') {
        Some((l, d)) => (l.to_string(), d.to_string()),
        None => (login.to_string(), default_domain.to_string()),
    };
    tpl.replace("%u", login)
        .replace("%l", &local)
        .replace("%d", &domain)
        .replace("{login}", login)
        .replace("{local}", &local)
        .replace("{domain}", &domain)
}

#[cfg(test)]
mod tests {
    #[test]
    fn autodiscover_domain_entries() {
        let mut a = Autodiscover {
            server_url: "https://mail.a.pl/Microsoft-Server-ActiveSync".into(),
            domains: vec![
                "A.pl".into(),
                "b.pl https://mail.b.pl/Microsoft-Server-ActiveSync".into(),
                "c.pl=https://x.c.pl/Microsoft-Server-ActiveSync".into(),
            ],
            ..Default::default()
        };
        assert!(a.serves("a.PL") && a.serves("b.pl") && a.serves("c.pl") && !a.serves("d.pl"));
        assert_eq!(
            a.url_for("a.pl"),
            "https://mail.a.pl/Microsoft-Server-ActiveSync"
        );
        assert_eq!(
            a.url_for("b.pl"),
            "https://mail.b.pl/Microsoft-Server-ActiveSync"
        );
        assert_eq!(
            a.url_for("c.pl"),
            "https://x.c.pl/Microsoft-Server-ActiveSync"
        );
        a.domains.push("e.pl http://insecure/x".into());
        let s = Settings {
            autodiscover: a,
            ..Default::default()
        };
        assert!(s.validate().is_err());
    }

    use super::*;

    #[test]
    fn defaults_validate() {
        Settings::default().validate().unwrap();
    }

    #[test]
    fn insecure_backends_need_consent() {
        let j = |v: serde_json::Value| Settings::default().merge_update(v);
        use serde_json::json;
        assert!(j(json!({"imap": {"host": "localhost"}})).is_ok());
        assert!(j(json!({"imap": {"host": "mail.x.pl"}})).is_err());
        assert!(j(json!({"imap": {"host": "mail.x.pl", "security": "tls"}})).is_ok());
        assert!(
            j(json!({"imap": {"host": "mail.x.pl", "security": "tls", "verify_tls": false}}))
                .is_err()
        );
        // the SMTP default does not verify certificates
        assert!(j(json!({"smtp": {"host": "mail.x.pl"}})).is_err());
        assert!(j(json!({"smtp": {"host": "mail.x.pl", "verify_tls": true}})).is_ok());
        assert!(j(json!({"caldav": {"enabled": true, "base_url": "http://dav.x.pl"}})).is_err());
        assert!(j(
            json!({"imap": {"host": "mail.x.pl"}, "security": {"allow_insecure_backends": true}})
        )
        .is_ok());
    }

    #[test]
    fn login_forms() {
        let mut s = Settings::default();
        assert_eq!(s.canonical_login("Jan"), "jan");
        assert_eq!(s.login_alias("jan"), None);
        s.general.default_domain = "firma.pl".into();
        assert_eq!(s.canonical_login("Jan"), "jan@firma.pl");
        assert_eq!(s.login_alias("jan").as_deref(), Some("jan@firma.pl"));
        assert_eq!(s.login_alias("jan@firma.pl").as_deref(), Some("jan"));
        assert_eq!(s.login_alias("jan@inna.pl"), None);
    }

    #[test]
    fn secrets_kept() {
        let mut s = Settings::default();
        s.smtp.password = "secret".into();
        let red = s.redacted();
        assert_eq!(red.pointer("/smtp/password").unwrap(), "__SET__");
        let merged = s.merge_update(red).unwrap();
        assert_eq!(merged.smtp.password, "secret");
    }

    #[test]
    fn policy_references_validate() {
        let mut s = Settings::default();
        s.provisioning.user_policies.push(UserPolicy {
            username: "jan@example.org".into(),
            policy: "missing".into(),
        });
        assert!(s.validate().is_err());

        let mut s = Settings::default();
        s.provisioning.policies.push(Policy::default());
        assert!(s.validate().is_err());
    }

    #[test]
    fn policy_ranges_validate() {
        let mut s = Settings::default();
        s.provisioning.policies[0].allowbluetooth = 3;
        assert!(s.validate().is_err());
        s.provisioning.policies[0].allowbluetooth = 2;
        s.provisioning.policies[0].maxattsize = 0;
        assert!(s.validate().is_ok());
    }

    #[test]
    fn template() {
        assert_eq!(
            expand_user_template("/dav/%u/", "a@b.pl", "x"),
            "/dav/a@b.pl/"
        );
        assert_eq!(
            expand_user_template("{local}@{domain}", "jan", "firma.pl"),
            "jan@firma.pl"
        );
    }
}
