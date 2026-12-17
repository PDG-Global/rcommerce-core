// Copyright (C) 2026 PDG Global Limited (Hong Kong)
// SPDX-License-Identifier: AGPL-3.0-or-later
//
// This file is part of rCommerce.
//
// rCommerce is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published
// by the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// rCommerce is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with rCommerce.  If not, see <https://www.gnu.org/licenses/>.

//! Disposable / temporary-inbox e-mail domains.
//!
//! The built-in list is the public "disposable-email-domains" project list
//! (CC0), embedded from `assets/disposable_email_blocklist.conf`; its header
//! records the upstream commit. Refresh it with
//! `scripts/update-disposable-email-blocklist.sh`.
//!
//! Matching: the domain is lowercased, trailing dots are dropped and IDNs are
//! converted to their ASCII (punycode) form; then the domain and every parent
//! domain are looked up, so `inbox.mailinator.com` is refused because
//! `mailinator.com` is listed. An operator allowlist entry (for the domain or
//! a parent) wins over every block entry.
//!
//! Only new submissions are checked: callers run [`DisposableEmailPolicy::check`]
//! where a customer offers an address. Stored customers and orders are never
//! re-validated.

use std::collections::HashSet;
use std::sync::LazyLock;

use crate::config::DisposableEmailConfig;
use crate::Error;

/// The one answer a refused address gets. Deliberately says nothing about
/// which list matched or why.
pub const PERMANENT_EMAIL_REQUIRED: &str = "Please use a permanent email address";

static BUILTIN_LIST: &str = include_str!("../assets/disposable_email_blocklist.conf");

/// Built once, on first use.
static BUILTIN: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    BUILTIN_LIST
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect()
});

/// Number of domains in the built-in list.
pub fn builtin_domain_count() -> usize {
    BUILTIN.len()
}

/// Canonical ASCII form of a domain: lowercase, no trailing dots, IDNA
/// (UTS #46) mapped to punycode. None when nothing usable is left.
pub fn normalize_domain(domain: &str) -> Option<String> {
    let trimmed = domain.trim();
    if trimmed.is_empty() {
        return None;
    }
    // url's host parser applies the IDNA mapping (lowercase, full-width
    // dots, punycode). Hosts it refuses are still compared lowercased, so a
    // malformed domain can never slip past a literal list entry. Trailing
    // dots are dropped after the mapping, which also turns a trailing
    // ideographic full stop into '.'.
    let ascii = match url::Host::parse(trimmed) {
        Ok(url::Host::Domain(d)) => d,
        _ => trimmed.to_lowercase(),
    };
    let ascii = ascii.trim_end_matches('.');
    (!ascii.is_empty()).then(|| ascii.to_string())
}

/// `a.b.example.com`, `b.example.com`, `example.com`, `com`.
fn self_and_parents(domain: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(domain), |d| d.split_once('.').map(|(_, rest)| rest))
}

/// Store policy: built-in list plus the operator's extra block and allow lists.
#[derive(Debug, Clone)]
pub struct DisposableEmailPolicy {
    enabled: bool,
    blocked: HashSet<String>,
    allowed: HashSet<String>,
}

impl Default for DisposableEmailPolicy {
    fn default() -> Self {
        Self::from_config(&DisposableEmailConfig::default())
    }
}

impl DisposableEmailPolicy {
    pub fn from_config(config: &DisposableEmailConfig) -> Self {
        let normalize_all = |domains: &[String]| -> HashSet<String> {
            domains
                .iter()
                .filter_map(|d| normalize_domain(d.trim_start_matches(['@', '.'])))
                .collect()
        };
        Self {
            enabled: config.enabled,
            blocked: normalize_all(&config.blocked_domains),
            allowed: normalize_all(&config.allowed_domains),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// True when the domain (or a parent domain) is disposable under this
    /// policy. Always false when the policy is switched off.
    pub fn is_disposable_domain(&self, domain: &str) -> bool {
        if !self.enabled {
            return false;
        }
        let Some(domain) = normalize_domain(domain) else {
            return false;
        };
        if self_and_parents(&domain).any(|d| self.allowed.contains(d)) {
            return false;
        }
        let blocked =
            self_and_parents(&domain).any(|d| BUILTIN.contains(d) || self.blocked.contains(d));
        blocked
    }

    /// True when the address's domain is disposable under this policy.
    /// Addresses without a domain are left to the caller's format check.
    pub fn is_disposable_email(&self, email: &str) -> bool {
        match email.trim().rsplit_once('@') {
            Some((_, domain)) => self.is_disposable_domain(domain),
            None => false,
        }
    }

    /// Validation error ([`PERMANENT_EMAIL_REQUIRED`], HTTP 400) for a
    /// disposable address; Ok otherwise.
    pub fn check(&self, email: &str) -> Result<(), Error> {
        if self.is_disposable_email(email) {
            Err(Error::validation(PERMANENT_EMAIL_REQUIRED))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(enabled: bool, blocked: &[&str], allowed: &[&str]) -> DisposableEmailPolicy {
        DisposableEmailPolicy::from_config(&DisposableEmailConfig {
            enabled,
            blocked_domains: blocked.iter().map(|s| s.to_string()).collect(),
            allowed_domains: allowed.iter().map(|s| s.to_string()).collect(),
        })
    }

    const BLOCKED: &[&str] = &[
        "mailinator.com",
        "mailinator.net",
        "binkmail.com",
        "sogetthis.com",
        "notmailinator.com",
        "guerrillamail.com",
        "guerrillamail.net",
        "guerrillamailblock.com",
        "sharklasers.com",
        "grr.la",
        "10minutemail.com",
        "yopmail.com",
        "yopmail.fr",
        "temp-mail.org",
        "trashmail.com",
        "trashmail.de",
        "getnada.com",
        "maildrop.cc",
        "dispostable.com",
        "throwawaymail.com",
        "mailnesia.com",
        "fakeinbox.com",
        "emailondeck.com",
        "mohmal.com",
        "mintemail.com",
    ];

    const NORMAL: &[&str] = &[
        "gmail.com",
        "outlook.com",
        "hotmail.com",
        "yahoo.com",
        "icloud.com",
        "qq.com",
        "163.com",
        "126.com",
        "proton.me",
        "example.com",
    ];

    #[test]
    fn builtin_list_is_embedded_and_parsed() {
        // The header comments are not entries; the list itself is large.
        assert!(
            builtin_domain_count() > 10_000,
            "{}",
            builtin_domain_count()
        );
        assert!(!BUILTIN.iter().any(|d| d.starts_with('#') || d.is_empty()));
        assert!(BUILTIN.iter().all(|d| *d == d.to_ascii_lowercase()));
    }

    #[test]
    fn common_disposable_providers_are_refused() {
        let p = DisposableEmailPolicy::default();
        for domain in BLOCKED {
            assert!(p.is_disposable_domain(domain), "{domain} not refused");
            assert!(p.is_disposable_email(&format!("someone@{domain}")));
            assert!(p.check(&format!("someone@{domain}")).is_err());
        }
    }

    #[test]
    fn normal_providers_are_accepted() {
        let p = DisposableEmailPolicy::default();
        for domain in NORMAL {
            assert!(!p.is_disposable_domain(domain), "{domain} refused");
            assert!(p.check(&format!("someone@{domain}")).is_ok());
        }
    }

    #[test]
    fn matching_ignores_case_and_surrounding_whitespace() {
        let p = DisposableEmailPolicy::default();
        assert!(p.is_disposable_email("Someone@MAILINATOR.COM"));
        assert!(p.is_disposable_email("someone@MailInator.Com"));
        assert!(p.is_disposable_email("  someone@mailinator.com  "));
        assert!(!p.is_disposable_email("Someone@GMAIL.COM"));
    }

    #[test]
    fn subdomains_of_a_listed_domain_are_refused() {
        let p = DisposableEmailPolicy::default();
        assert!(p.is_disposable_email("a@foo.mailinator.com"));
        assert!(p.is_disposable_email("a@x.y.z.yopmail.com"));
        assert!(p.is_disposable_email("a@INBOX.Guerrillamail.COM."));
        // A parent of a listed domain is not refused, nor is a domain that
        // merely ends with the same characters.
        assert!(!p.is_disposable_domain("com"));
        assert!(!p.is_disposable_email("a@notmailinator-but-real.com"));
        assert!(!p.is_disposable_email("a@mailinator.com.example.org"));
        assert!(!p.is_disposable_email("a@xmailinator.com"));
    }

    #[test]
    fn trailing_dots_are_ignored() {
        let p = DisposableEmailPolicy::default();
        assert!(p.is_disposable_email("a@mailinator.com."));
        assert!(p.is_disposable_email("a@mailinator.com.."));
        assert!(p.is_disposable_email("a@foo.mailinator.com."));
        assert_eq!(
            normalize_domain("Mailinator.COM.").as_deref(),
            Some("mailinator.com")
        );
        assert_eq!(normalize_domain("."), None);
        assert_eq!(normalize_domain(""), None);
    }

    #[test]
    fn idn_domains_are_compared_in_ascii_form() {
        // Full-width letters and the ideographic full stop map to ASCII.
        assert_eq!(
            normalize_domain("ｍａｉｌｉｎａｔｏｒ。ｃｏｍ").as_deref(),
            Some("mailinator.com")
        );
        assert_eq!(
            normalize_domain("Bücher.example").as_deref(),
            Some("xn--bcher-kva.example")
        );

        let p = DisposableEmailPolicy::default();
        assert!(p.is_disposable_email("a@ｍａｉｌｉｎａｔｏｒ．ｃｏｍ"));
        assert!(p.is_disposable_email("a@ＭＡＩＬＩＮＡＴＯＲ.com。"));

        // A unicode entry in the operator list matches its punycode form and
        // vice versa.
        let p = policy(true, &["bücher.example"], &[]);
        assert!(p.is_disposable_email("a@xn--bcher-kva.example"));
        assert!(p.is_disposable_email("a@BÜCHER.example"));
        let p = policy(true, &["xn--bcher-kva.example"], &[]);
        assert!(p.is_disposable_email("a@sub.bücher.example"));

        // The built-in list carries IDNs as xn-- labels; the unicode form of
        // an address on such a domain is refused too.
        assert!(BUILTIN.contains("xn--yaho-sqa.com"));
        assert!(BUILTIN.contains("xn--rhqv96g.tv"));
        let p = DisposableEmailPolicy::default();
        assert!(p.is_disposable_email("a@yahóo.com"));
        assert!(p.is_disposable_email("a@YAHÓO.com"));
        assert!(p.is_disposable_email("a@世界.tv"));
        assert!(p.is_disposable_email("a@inbox.世界.tv"));
        // The ASCII look-alike is a different domain.
        assert!(!p.is_disposable_email("a@yahoo.com"));
    }

    #[test]
    fn operator_blocklist_adds_domains_and_their_subdomains() {
        let p = policy(true, &["Spam.Example.", "@burner.test"], &[]);
        assert!(p.is_disposable_email("a@spam.example"));
        assert!(p.is_disposable_email("a@deep.spam.example"));
        assert!(p.is_disposable_email("a@burner.test"));
        assert!(!p.is_disposable_email("a@example"));
        // The built-in list still applies alongside the extra entries.
        assert!(p.is_disposable_email("a@mailinator.com"));
    }

    #[test]
    fn allowlist_wins_over_builtin_and_operator_blocklist() {
        let p = policy(true, &["corp.example"], &["Mailinator.com", "corp.example"]);
        assert!(!p.is_disposable_email("a@mailinator.com"));
        // ... and covers subdomains of the allowed domain.
        assert!(!p.is_disposable_email("a@team.mailinator.com"));
        assert!(!p.is_disposable_email("a@corp.example"));
        // Other listed domains stay refused.
        assert!(p.is_disposable_email("a@yopmail.com"));

        // Allowing one subdomain does not open the listed parent.
        let p = policy(true, &[], &["team.mailinator.com"]);
        assert!(!p.is_disposable_email("a@team.mailinator.com"));
        assert!(p.is_disposable_email("a@mailinator.com"));
        assert!(p.is_disposable_email("a@other.mailinator.com"));
    }

    #[test]
    fn switched_off_policy_refuses_nothing() {
        let p = policy(false, &["spam.example"], &[]);
        assert!(!p.enabled());
        assert!(!p.is_disposable_email("a@mailinator.com"));
        assert!(!p.is_disposable_email("a@spam.example"));
        assert!(p.check("a@mailinator.com").is_ok());
        assert!(DisposableEmailPolicy::default().enabled());
    }

    #[test]
    fn refusal_is_a_plain_validation_error() {
        let err = DisposableEmailPolicy::default()
            .check("a@mailinator.com")
            .unwrap_err();
        assert_eq!(err.status_code(), 400);
        assert_eq!(err.category(), "validation");
        assert_eq!(
            err.public_message(),
            format!("Validation error: {PERMANENT_EMAIL_REQUIRED}")
        );
    }

    #[test]
    fn addresses_without_a_domain_are_left_to_the_format_check() {
        let p = DisposableEmailPolicy::default();
        assert!(!p.is_disposable_email("not-an-email"));
        assert!(!p.is_disposable_email("a@"));
        assert!(p.check("").is_ok());
    }

    #[test]
    fn the_domain_is_the_part_after_the_last_at() {
        let p = DisposableEmailPolicy::default();
        assert!(p.is_disposable_email("\"a@b\"@mailinator.com"));
        assert!(!p.is_disposable_email("\"a@mailinator.com\"@gmail.com"));
    }
}
