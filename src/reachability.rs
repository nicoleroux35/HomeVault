/* =============================================================================
 * File          : reachability.rs
 * Author        : Nicolas Le Roux
 * Created       : 29/10/2026
 * Last modified : 29/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   The reachability advisor: one report that says whether this box can be
 *   reached from outside, in the order the pieces depend on each other
 *   (certificate, name, port), each check with what is wrong and what to do.
 *   Everything is derived from settings and the installed certificate — no
 *   external probing, so the report is deterministic and testable.
 *
 * Dependencies:
 *   - crate::tls, crate::acme, crate::ddns
 *
 * Usage:
 *   handlers::reachability serves it; docs/guides/reachability.md explains
 *   each check.
 * =============================================================================
 */

//! The reachability advisor (see docs/guides/reachability.md).
//!
//! The report is deliberately *not* a score: every entry names a concrete
//! condition and a concrete fix, in dependency order. "Your certificate is
//! self-signed" only matters once HTTPS is on, and "port 80 is closed" only
//! matters for the HTTP-01 challenge, so a flat list would give the wrong
//! advice first.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::acme::{AcmeSettings, AcmeStatus, ChallengeType};
use crate::ddns::{DdnsSettings, DdnsStatus};
use crate::tls::{TlsMode, TlsSettings};

/// How a single check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckState {
    /// Nothing to do.
    Ok,
    /// Works, but externally reachable clients will hit a rough edge.
    Warn,
    /// External access does not work in this configuration.
    Fail,
}

impl CheckState {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckState::Ok => "ok",
            CheckState::Warn => "warn",
            CheckState::Fail => "fail",
        }
    }
}

/// One entry of the report. `id` is stable API (the UI keys its hints off it),
/// `fix` is the actionable sentence shown under the detail.
///
/// **`code` + `params` are the localisation seam** (2026-11-22). The API has no
/// request-scoped locale: `detail`/`fix` are English, and the French, German
/// and Spanish cards used to print them verbatim. Each branch now names itself
/// (`code`, one per sentence — `tls.enabled` alone covers both the on and the
/// off sentence) and hands the values the sentence interpolates (`%port%`,
/// `%days%`, `%host%`…). A client that knows the code renders
/// `reachability.detail.<code>` with those values; one that does not keeps
/// `detail`, so the contract stays additive and nothing disappears.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub id: &'static str,
    /// Stable identifier of *this* sentence, `<area>.<what>.<variant>`.
    pub code: &'static str,
    pub state: CheckState,
    /// Values the sentence interpolates, already formatted for display.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<&'static str, String>,
    pub detail: String,
    pub fix: Option<String>,
}

impl Check {
    fn ok(id: &'static str, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            id,
            code,
            state: CheckState::Ok,
            params: BTreeMap::new(),
            detail: detail.into(),
            fix: None,
        }
    }

    fn warn(
        id: &'static str,
        code: &'static str,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            id,
            code,
            state: CheckState::Warn,
            params: BTreeMap::new(),
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }

    fn fail(
        id: &'static str,
        code: &'static str,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            id,
            code,
            state: CheckState::Fail,
            params: BTreeMap::new(),
            detail: detail.into(),
            fix: Some(fix.into()),
        }
    }

    /// Attach one value the localised sentence interpolates.
    fn param(mut self, name: &'static str, value: impl ToString) -> Self {
        self.params.insert(name, value.to_string());
        self
    }
}

/// Every `code` this module can emit, in report order.
///
/// `tests::every_code_has_a_sentence_in_every_locale` walks this list: a new
/// branch that invents a code without adding it here would ship an English
/// sentence into three locales, which is exactly the bug this seam exists to
/// prevent.
pub const CODES: &[&str] = &[
    "tls.enabled.off",
    "tls.enabled.on",
    "tls.cert.self_signed",
    "tls.cert.expired",
    "tls.cert.expiring",
    "tls.cert.trusted",
    "tls.cert.unreadable",
    "acme.off",
    "acme.error",
    "acme.pending",
    "acme.renewing",
    "acme.renewing_unnamed",
    "acme.never_issued",
    "ddns.off",
    "ddns.error",
    "ddns.current",
    "ddns.stale",
    "ddns.never",
    "ddns.configured",
    "names.differ",
    "names.agree",
    "ports.https_other",
    "ports.http01_other",
    "ports.http01_ok",
    "tls.mode.acme_off",
];

/// The codes that also carry a `fix` sentence.
pub const CODES_WITH_FIX: &[&str] = &[
    "tls.enabled.off",
    "tls.cert.self_signed",
    "tls.cert.expired",
    "tls.cert.expiring",
    "tls.cert.unreadable",
    "acme.off",
    "acme.error",
    "acme.pending",
    "acme.never_issued",
    "ddns.off",
    "ddns.error",
    "ddns.stale",
    "ddns.never",
    "names.differ",
    "ports.https_other",
    "ports.http01_other",
    "tls.mode.acme_off",
];

/// Everything the assessment needs, gathered once so the logic itself is a
/// pure function of its inputs.
pub struct Inputs<'a> {
    pub tls: &'a TlsSettings,
    pub acme: &'a AcmeSettings,
    pub ddns: &'a DdnsSettings,
    /// Port the plain-HTTP listener uses.
    pub http_port: u16,
    /// Whether the certificate in use is self-signed, when one is readable.
    pub cert_self_signed: Option<bool>,
    /// Days left on the certificate in use, when one is readable.
    pub cert_days_remaining: Option<i64>,
    /// The address this box would publish, when it has one.
    pub current_ip: Option<String>,
}

/// Build the report. Order is the order an admin should work through it.
pub fn assess(inputs: &Inputs) -> Vec<Check> {
    let mut checks = Vec::new();

    // 1. Is anything listening over TLS at all?
    if !inputs.tls.enabled {
        checks.push(Check::fail(
            "tls.enabled",
            "tls.enabled.off",
            "HTTPS is off, so the login form travels in clear text over the network",
            "enable HTTPS/TLS in Settings → Security",
        ));
    } else {
        let port = inputs.tls.effective_https_port();
        checks.push(
            Check::ok(
                "tls.enabled",
                "tls.enabled.on",
                format!("HTTPS is on, port {port}"),
            )
            .param("port", port),
        );
    }

    // 2. Is the certificate one a browser will accept?
    if inputs.tls.enabled {
        match (inputs.cert_self_signed, inputs.cert_days_remaining) {
            (Some(true), _) => checks.push(Check::warn(
                "tls.trusted_certificate",
                "tls.cert.self_signed",
                "the certificate is self-signed, so every client shows a warning",
                "enable certificate automation to get a publicly trusted certificate",
            )),
            (Some(false), Some(days)) if days <= 0 => checks.push(Check::fail(
                "tls.trusted_certificate",
                "tls.cert.expired",
                "the certificate has expired",
                "renew the certificate (Settings → Security → HTTPS/TLS)",
            )),
            (Some(false), Some(days)) if days <= crate::acme::RENEW_WHEN_DAYS_LEFT => checks.push(
                Check::warn(
                    "tls.trusted_certificate",
                    "tls.cert.expiring",
                    format!("the certificate expires in {days} day(s)"),
                    "check that renewal is running, or renew it by hand",
                )
                .param("days", days),
            ),
            (Some(false), _) => checks.push(Check::ok(
                "tls.trusted_certificate",
                "tls.cert.trusted",
                "the certificate is issued by a certificate authority",
            )),
            (None, _) => checks.push(Check::warn(
                "tls.trusted_certificate",
                "tls.cert.unreadable",
                "the certificate in use cannot be read",
                "regenerate it, or point HTTPS/TLS at a readable pair",
            )),
        }
    }

    // 3. Will the certificate stay valid without an admin watching?
    if !inputs.acme.enabled {
        checks.push(Check::warn(
            "acme.automation",
            "acme.off",
            "certificate automation is off, so renewal is manual",
            "enable it so the certificate is renewed a month before it expires",
        ));
    } else {
        match inputs.acme.status {
            AcmeStatus::Error => checks.push(
                Check::fail(
                    "acme.automation",
                    "acme.error",
                    inputs
                        .acme
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "the last renewal attempt failed".to_string()),
                    "fix the reported reason, then issue the certificate again",
                )
                // The authority's own sentence: a client shows it as %error%,
                // and a client that cannot translate it keeps `detail`.
                .param(
                    "error",
                    inputs
                        .acme
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "the last renewal attempt failed".to_string()),
                ),
            ),
            AcmeStatus::Pending => checks.push(Check::warn(
                "acme.automation",
                "acme.pending",
                "a DNS record is waiting to be created",
                "create the TXT record shown in HTTPS/TLS, then confirm",
            )),
            AcmeStatus::Valid | AcmeStatus::Expiring => {
                if inputs.acme.domain.is_empty() {
                    checks.push(Check::ok(
                        "acme.automation",
                        "acme.renewing_unnamed",
                        "automatic renewal is on for the configured name",
                    ));
                } else {
                    let domain = inputs.acme.domain.clone();
                    checks.push(
                        Check::ok(
                            "acme.automation",
                            "acme.renewing",
                            format!("automatic renewal is on for {domain}"),
                        )
                        .param("domain", domain),
                    );
                }
            }
            _ => checks.push(Check::warn(
                "acme.automation",
                "acme.never_issued",
                "automatic renewal is on but no certificate has been issued yet",
                "issue the certificate once from HTTPS/TLS",
            )),
        }
    }

    // 4. Is there a stable name to put in a browser or a certificate?
    if !inputs.ddns.enabled {
        checks.push(Check::warn(
            "ddns.enabled",
            "ddns.off",
            "no dynamic DNS name is configured",
            "add one so the address stays the same when your ISP changes it",
        ));
    } else if inputs.ddns.status == DdnsStatus::Error {
        let error = inputs
            .ddns
            .last_error
            .clone()
            .unwrap_or_else(|| "the last dynamic DNS update failed".to_string());
        checks.push(
            Check::fail(
                "ddns.enabled",
                "ddns.error",
                error.clone(),
                "check the provider token and the name, then send an update",
            )
            .param("error", error),
        );
    } else if let Some(current) = inputs.current_ip.as_deref() {
        let host = inputs.ddns.hostname.clone();
        match inputs.ddns.last_ip.as_deref() {
            Some(published) if published == current => checks.push(
                Check::ok(
                    "ddns.enabled",
                    "ddns.current",
                    format!("{host} points at {current}"),
                )
                .param("host", &host)
                .param("ip", current),
            ),
            Some(published) => checks.push(
                Check::warn(
                    "ddns.enabled",
                    "ddns.stale",
                    format!("{host} still holds {published} but this box now uses {current}"),
                    "send an update now",
                )
                .param("host", &host)
                .param("published", published)
                .param("ip", current),
            ),
            None => checks.push(
                Check::warn(
                    "ddns.enabled",
                    "ddns.never",
                    format!("{host} has not been updated yet"),
                    "send an update now",
                )
                .param("host", &host),
            ),
        }
    } else {
        let host = inputs.ddns.hostname.clone();
        checks.push(
            Check::ok(
                "ddns.enabled",
                "ddns.configured",
                format!("{host} is configured"),
            )
            .param("host", &host),
        );
    }

    // 5. Do the certificate name and the DNS name agree?
    if inputs.acme.enabled && inputs.ddns.enabled {
        let domain = inputs.acme.domain.trim().to_ascii_lowercase();
        let host = inputs.ddns.hostname.trim().to_ascii_lowercase();
        if !domain.is_empty() && !host.is_empty() && domain != host {
            checks.push(
                Check::warn(
                    "names.agree",
                    "names.differ",
                    format!("the certificate is for {domain} but the public name is {host}"),
                    "use the same name for the certificate and for dynamic DNS",
                )
                .param("cert", &domain)
                .param("host", &host),
            );
        } else if !domain.is_empty() {
            checks.push(
                Check::ok("names.agree", "names.agree", format!("both use {domain}"))
                    .param("name", &domain),
            );
        }
    }

    // 6. Ports. HTTP-01 needs port 80 *and* the listener on it.
    if inputs.tls.enabled && inputs.tls.effective_https_port() != 443 {
        let port = inputs.tls.effective_https_port();
        checks.push(
            Check::warn(
                "ports.https",
                "ports.https_other",
                format!("HTTPS listens on {port}, so links must include the port"),
                "forward port 443 to this port on the router, or run it on 443",
            )
            .param("port", port),
        );
    }
    if inputs.acme.enabled && inputs.acme.challenge == ChallengeType::Http01 {
        if inputs.http_port != 80 {
            checks.push(
                Check::warn(
                    "ports.http01",
                    "ports.http01_other",
                    format!(
                        "the HTTP-01 challenge is answered on port {} but the authority always uses port 80",
                        inputs.http_port
                    ),
                    "forward port 80 to this port on the router, or use the DNS-01 challenge",
                )
                .param("port", inputs.http_port),
            );
        } else {
            checks.push(Check::ok(
                "ports.http01",
                "ports.http01_ok",
                "the HTTP-01 challenge is served on port 80",
            ));
        }
    }
    if inputs.tls.mode == TlsMode::Acme && !inputs.tls.enabled {
        checks.push(Check::warn(
            "tls.mode",
            "tls.mode.acme_off",
            "a certificate is automated but HTTPS itself is off",
            "turn on HTTPS/TLS to serve it",
        ));
    }

    checks
}

/// Worst state in the report, for the one-line summary.
pub fn worst(checks: &[Check]) -> CheckState {
    if checks.iter().any(|c| c.state == CheckState::Fail) {
        CheckState::Fail
    } else if checks.iter().any(|c| c.state == CheckState::Warn) {
        CheckState::Warn
    } else {
        CheckState::Ok
    }
}

/// Count of checks per state, for the summary line.
pub fn counts(checks: &[Check]) -> (usize, usize, usize) {
    (
        checks.iter().filter(|c| c.state == CheckState::Ok).count(),
        checks
            .iter()
            .filter(|c| c.state == CheckState::Warn)
            .count(),
        checks
            .iter()
            .filter(|c| c.state == CheckState::Fail)
            .count(),
    )
}

/// Build the report from what is currently configured and installed.
pub fn current_report() -> Vec<Check> {
    let tls = crate::tls::load_settings();
    let acme = crate::acme::load_settings();
    let ddns = crate::ddns::load_settings();
    let cert_info = crate::tls::certificate_info(&tls);
    assess(&Inputs {
        tls: &tls,
        acme: &acme,
        ddns: &ddns,
        http_port: crate::config::Settings::load().port,
        cert_self_signed: cert_info.error.is_none().then_some(cert_info.self_signed),
        cert_days_remaining: cert_info.days_remaining,
        current_ip: crate::ddns::detect_public_ip(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tls(enabled: bool) -> TlsSettings {
        TlsSettings {
            enabled,
            https_port: Some(443),
            ..Default::default()
        }
    }

    fn acme_disabled() -> AcmeSettings {
        AcmeSettings::default()
    }

    fn ddns_disabled() -> DdnsSettings {
        DdnsSettings::default()
    }

    fn run(
        tls: &TlsSettings,
        acme: &AcmeSettings,
        ddns: &DdnsSettings,
        http_port: u16,
    ) -> Vec<Check> {
        assess(&Inputs {
            tls,
            acme,
            ddns,
            http_port,
            cert_self_signed: Some(false),
            cert_days_remaining: Some(80),
            current_ip: Some("203.0.113.7".to_string()),
        })
    }

    fn find<'a>(checks: &'a [Check], id: &str) -> &'a Check {
        checks.iter().find(|c| c.id == id).unwrap_or_else(|| {
            panic!(
                "no check {id} in {:?}",
                checks.iter().map(|c| c.id).collect::<Vec<_>>()
            )
        })
    }

    /// `code` is the localisation seam: the card renders
    /// `reachability.detail_<code>` / `reachability.fix_<code>` with the
    /// check's own `params`. A code with no sentence would ship the English
    /// `detail` into three locales — the exact bug the seam exists to remove —
    /// so every declared code must be present in all four catalogues.
    #[test]
    fn every_code_has_a_sentence_in_every_locale() {
        for (locale, source) in [
            ("en", include_str!("i18n/en.toml")),
            ("fr", include_str!("i18n/fr.toml")),
            ("de", include_str!("i18n/de.toml")),
            ("es", include_str!("i18n/es.toml")),
        ] {
            for code in CODES {
                let key = format!("detail_{}", code.replace(['.', '-'], "_"));
                assert!(
                    source.contains(&format!("\n{key} = ")),
                    "{locale} has no reachability.{key} for code '{code}'"
                );
            }
            for code in CODES_WITH_FIX {
                let key = format!("fix_{}", code.replace(['.', '-'], "_"));
                assert!(
                    source.contains(&format!("\n{key} = ")),
                    "{locale} has no reachability.{key} for code '{code}'"
                );
            }
        }
    }

    /// The lists above must not drift from what `assess` actually emits: an
    /// undeclared code would silently skip the translation check.
    #[test]
    fn every_emitted_code_is_declared_and_unique() {
        let mut declared = CODES.to_vec();
        declared.sort_unstable();
        let before = declared.len();
        declared.dedup();
        assert_eq!(before, declared.len(), "CODES contains a duplicate");

        let mut emitted: Vec<&'static str> = Vec::new();
        let mut push = |checks: Vec<Check>| {
            for check in checks {
                emitted.push(check.code);
            }
        };

        // Cover every branch: TLS off/on, the four certificate states, the five
        // ACME states, the six dynamic-DNS states, the name agreement, the two
        // port advisories and the automated-certificate-without-HTTPS case.
        push(run(&tls(false), &acme_disabled(), &ddns_disabled(), 8080));
        let mut on = tls(true);
        on.https_port = Some(443);
        let ddns_ok = |host: &str, last: Option<&str>| {
            let mut d = ddns_disabled();
            d.enabled = true;
            d.hostname = host.to_string();
            d.last_ip = last.map(str::to_string);
            d
        };
        for (self_signed, days) in [
            (Some(true), Some(80)),
            (Some(false), Some(0)),
            (Some(false), Some(10)),
            (Some(false), Some(80)),
            (None, None),
        ] {
            let mut acme = acme_disabled();
            acme.enabled = true;
            acme.status = AcmeStatus::Valid;
            acme.domain = "nas.example.com".to_string();
            push(assess(&Inputs {
                tls: &on,
                acme: &acme,
                ddns: &ddns_ok("nas.example.com", Some("203.0.113.7")),
                http_port: 80,
                cert_self_signed: self_signed,
                cert_days_remaining: days,
                current_ip: Some("203.0.113.7".to_string()),
            }));
        }
        for status in [
            AcmeStatus::Error,
            AcmeStatus::Pending,
            AcmeStatus::Valid,
            // Automation on but nothing issued yet — the `_` branch.
            AcmeStatus::Idle,
            AcmeStatus::Disabled,
        ] {
            let mut acme = acme_disabled();
            acme.enabled = true;
            acme.status = status;
            acme.last_error = Some("urn:ietf:params:acme:error:dns: NXDOMAIN".to_string());
            acme.challenge = ChallengeType::Http01;
            push(run(&on, &acme, &ddns_disabled(), 8080));
        }
        let mut acme_named = acme_disabled();
        acme_named.enabled = true;
        acme_named.status = AcmeStatus::Valid;
        acme_named.domain = String::new();
        push(run(&on, &acme_named, &ddns_disabled(), 80));
        let mut ddns_err = ddns_ok("nas.example.com", None);
        ddns_err.status = DdnsStatus::Error;
        ddns_err.last_error = Some("token refused".to_string());
        push(run(&on, &acme_disabled(), &ddns_err, 80));
        let mut acme_other_name = acme_disabled();
        acme_other_name.enabled = true;
        acme_other_name.status = AcmeStatus::Valid;
        acme_other_name.domain = "nas.example.com".to_string();
        push(run(
            &on,
            &acme_other_name,
            &ddns_ok("home.example.com", Some("198.51.100.1")),
            80,
        ));
        push(run(
            &on,
            &acme_other_name,
            &ddns_ok("nas.example.com", None),
            80,
        ));
        push(run(
            &on,
            &acme_disabled(),
            &ddns_ok("nas.example.com", Some("203.0.113.7")),
            80,
        ));
        // HTTPS on a port other than 443 — the "links must include the port"
        // advisory.
        let mut on_8443 = tls(true);
        on_8443.https_port = Some(8443);
        push(run(&on_8443, &acme_disabled(), &ddns_disabled(), 8080));
        // Dynamic DNS configured but no public address could be detected —
        // the "configured" branch, which only exists when `current_ip` is None.
        push(assess(&Inputs {
            tls: &on,
            acme: &acme_disabled(),
            ddns: &ddns_ok("nas.example.com", Some("203.0.113.7")),
            http_port: 80,
            cert_self_signed: Some(false),
            cert_days_remaining: Some(80),
            current_ip: None,
        }));
        let mut acme_tls_off = tls(false);
        acme_tls_off.mode = TlsMode::Acme;
        push(run(&acme_tls_off, &acme_disabled(), &ddns_disabled(), 80));

        for code in &emitted {
            assert!(
                CODES.contains(code),
                "assess emits '{code}', which is not in CODES — add it (and its sentences)"
            );
        }
        // And the other way round: a declared code nothing emits is dead
        // weight the translators paid for.
        for code in CODES {
            assert!(
                emitted.contains(code),
                "CODES declares '{code}' but no assessed configuration emits it"
            );
        }
    }

    #[test]
    fn test_https_off_is_the_first_failure() {
        let checks = run(&tls(false), &acme_disabled(), &ddns_disabled(), 8080);
        assert_eq!(checks[0].id, "tls.enabled");
        assert_eq!(checks[0].state, CheckState::Fail);
        assert!(checks[0].fix.as_deref().unwrap().contains("HTTPS"));
        assert_eq!(worst(&checks), CheckState::Fail);
    }

    #[test]
    fn test_a_self_signed_certificate_is_a_warning_not_a_failure() {
        let mut acme = acme_disabled();
        acme.enabled = true;
        acme.status = AcmeStatus::Valid;
        let checks = assess(&Inputs {
            tls: &tls(true),
            acme: &acme,
            ddns: &ddns_disabled(),
            http_port: 8080,
            cert_self_signed: Some(true),
            cert_days_remaining: Some(300),
            current_ip: None,
        });
        let cert = find(&checks, "tls.trusted_certificate");
        assert_eq!(cert.state, CheckState::Warn);
        assert!(cert.detail.contains("self-signed"));
    }

    #[test]
    fn test_an_expired_certificate_is_a_failure() {
        let checks = assess(&Inputs {
            tls: &tls(true),
            acme: &acme_disabled(),
            ddns: &ddns_disabled(),
            http_port: 8080,
            cert_self_signed: Some(false),
            cert_days_remaining: Some(-1),
            current_ip: None,
        });
        assert_eq!(
            find(&checks, "tls.trusted_certificate").state,
            CheckState::Fail
        );
    }

    #[test]
    fn test_a_certificate_inside_the_renewal_window_warns() {
        let checks = assess(&Inputs {
            tls: &tls(true),
            acme: &acme_disabled(),
            ddns: &ddns_disabled(),
            http_port: 8080,
            cert_self_signed: Some(false),
            cert_days_remaining: Some(10),
            current_ip: None,
        });
        let cert = find(&checks, "tls.trusted_certificate");
        assert_eq!(cert.state, CheckState::Warn);
        assert!(cert.detail.contains("10 day"));
    }

    #[test]
    fn test_an_acme_error_is_reported_with_its_reason() {
        let mut acme = acme_disabled();
        acme.enabled = true;
        acme.status = AcmeStatus::Error;
        acme.last_error = Some("Invalid response from http://nas.example.com".to_string());
        let checks = run(&tls(true), &acme, &ddns_disabled(), 8080);
        let entry = find(&checks, "acme.automation");
        assert_eq!(entry.state, CheckState::Fail);
        assert!(entry.detail.contains("Invalid response"));
    }

    #[test]
    fn test_automation_off_is_a_warning() {
        let checks = run(&tls(true), &acme_disabled(), &ddns_disabled(), 8080);
        assert_eq!(find(&checks, "acme.automation").state, CheckState::Warn);
    }

    #[test]
    fn test_ddns_reports_a_stale_address() {
        let ddns = DdnsSettings {
            enabled: true,
            hostname: "home.example.com".to_string(),
            status: DdnsStatus::UpToDate,
            last_ip: Some("198.51.100.1".to_string()),
            ..Default::default()
        };
        let checks = run(&tls(true), &acme_disabled(), &ddns, 8080);
        let entry = find(&checks, "ddns.enabled");
        assert_eq!(entry.state, CheckState::Warn);
        assert!(entry.detail.contains("198.51.100.1"));
        assert!(entry.detail.contains("203.0.113.7"));
    }

    #[test]
    fn test_ddns_up_to_date_is_ok() {
        let ddns = DdnsSettings {
            enabled: true,
            hostname: "home.example.com".to_string(),
            status: DdnsStatus::UpToDate,
            last_ip: Some("203.0.113.7".to_string()),
            ..Default::default()
        };
        let checks = run(&tls(true), &acme_disabled(), &ddns, 8080);
        assert_eq!(find(&checks, "ddns.enabled").state, CheckState::Ok);
    }

    #[test]
    fn test_name_mismatch_between_certificate_and_ddns_warns() {
        let ddns = DdnsSettings {
            enabled: true,
            hostname: "home.example.com".to_string(),
            ..Default::default()
        };
        let mut acme = acme_disabled();
        acme.enabled = true;
        acme.domain = "nas.example.com".to_string();
        acme.status = AcmeStatus::Valid;
        let checks = run(&tls(true), &acme, &ddns, 8080);
        let entry = find(&checks, "names.agree");
        assert_eq!(entry.state, CheckState::Warn);
        assert!(entry.detail.contains("nas.example.com"));
        assert!(entry.detail.contains("home.example.com"));
    }

    #[test]
    fn test_http01_on_a_non_standard_port_is_called_out() {
        let mut acme = acme_disabled();
        acme.enabled = true;
        acme.status = AcmeStatus::Valid;
        acme.challenge = ChallengeType::Http01;
        let checks = run(&tls(true), &acme, &ddns_disabled(), 8080);
        let entry = find(&checks, "ports.http01");
        assert_eq!(entry.state, CheckState::Warn);
        assert!(entry.detail.contains("80"));

        let checks = run(&tls(true), &acme, &ddns_disabled(), 80);
        assert_eq!(find(&checks, "ports.http01").state, CheckState::Ok);
    }

    #[test]
    fn test_dns01_does_not_require_port_80() {
        let mut acme = acme_disabled();
        acme.enabled = true;
        acme.status = AcmeStatus::Valid;
        acme.challenge = ChallengeType::Dns01;
        let checks = run(&tls(true), &acme, &ddns_disabled(), 8080);
        assert!(checks.iter().all(|c| c.id != "ports.http01"));
    }

    #[test]
    fn test_a_non_standard_https_port_is_a_warning() {
        let mut t = tls(true);
        t.https_port = Some(8443);
        let checks = run(&t, &acme_disabled(), &ddns_disabled(), 8080);
        let entry = find(&checks, "ports.https");
        assert_eq!(entry.state, CheckState::Warn);
        assert!(entry.detail.contains("8443"));
    }

    #[test]
    fn test_counts_and_worst_track_the_entries() {
        let checks = run(&tls(true), &acme_disabled(), &ddns_disabled(), 80);
        let (ok, warn, fail) = counts(&checks);
        assert_eq!(ok + warn + fail, checks.len());
        assert_eq!(worst(&checks), CheckState::Warn);
    }
}
