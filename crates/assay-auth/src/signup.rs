//! Self-service sign-up: where an invite code stands, the email that
//! carries it, and the services a new Org starts subscribed to.

use serde::{Deserialize, Serialize};

use crate::ctx::AuthCtx;
use crate::store::SignupInvite;

/// Live codes one Org may hold at a time. Platform admins are not limited.
pub const ORG_INVITE_QUOTA: i64 = 3;

const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTVWXYZ23456789";

/// A fresh code, `INV-XXXX-XXXX-XXXX`: twelve characters from an alphabet
/// without lookalikes, about 58 bits, easy to read out or retype.
pub(crate) fn new_invite_code() -> String {
    let mut chars = Vec::with_capacity(12);
    while chars.len() < 12 {
        for b in crate::agent_identity::random_bytes::<16>() {
            let limit = 256 - 256 % CODE_ALPHABET.len();
            if usize::from(b) < limit && chars.len() < 12 {
                chars.push(char::from(
                    CODE_ALPHABET[usize::from(b) % CODE_ALPHABET.len()],
                ));
            }
        }
    }
    let group = |n: usize| chars[n * 4..n * 4 + 4].iter().collect::<String>();
    format!("INV-{}-{}-{}", group(0), group(1), group(2))
}

#[async_trait::async_trait]
pub trait InviteMailer: Send + Sync + 'static {
    async fn send(&self, mail: &InviteMail<'_>) -> anyhow::Result<()>;
}

pub struct InviteMail<'a> {
    pub recipient: &'a str,
    pub inviter: &'a str,
    pub org: &'a str,
    pub code: &'a str,
    pub signup_url: &'a str,
    /// The inviter's own words, shown above the code.
    pub note: Option<&'a str>,
    pub expires_at: Option<f64>,
}

/// A service every new Org is subscribed to, with the founder as consumer.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SignupService {
    pub tenant: String,
    pub slug: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InviteStatus {
    Unused,
    Sent,
    Used,
    Expired,
    Revoked,
}

impl InviteStatus {
    pub fn of(invite: &SignupInvite, now: f64) -> Self {
        if invite.used_at.is_some() {
            Self::Used
        } else if invite.revoked_at.is_some() {
            Self::Revoked
        } else if invite.expires_at.is_some_and(|exp| exp <= now) {
            Self::Expired
        } else if invite.sent_to_email.is_some() {
            Self::Sent
        } else {
            Self::Unused
        }
    }
}

/// Why a code was refused, in words a person can act on.
pub fn rejection_message(invite: Option<&SignupInvite>, now: f64) -> &'static str {
    match invite.map(|i| InviteStatus::of(i, now)) {
        None => "That invite code is not valid. Check it and try again.",
        Some(InviteStatus::Used) => "That invite code has already been used.",
        Some(InviteStatus::Expired) => "That invite code has expired. Ask for a new one.",
        Some(InviteStatus::Revoked) => "That invite code was revoked. Ask for a new one.",
        Some(InviteStatus::Unused | InviteStatus::Sent) => {
            "That invite code could not be redeemed. Try again."
        }
    }
}

/// Subscribe a new Org to each configured service and give its founder the
/// consumer grant. Safe to repeat. A failure is logged and does not undo the
/// sign-up: the account exists, and re-running this repairs it.
pub async fn provision_new_org(ctx: &AuthCtx, user_id: &str) {
    for service in &ctx.signup_services {
        if let Err(e) = provision_service(ctx, user_id, service).await {
            tracing::error!(
                error = %e, user_id, service_tenant = %service.tenant,
                service_slug = %service.slug, "signup: provision service failed"
            );
        }
    }
}

#[cfg(feature = "auth-zanzibar")]
async fn provision_service(
    ctx: &AuthCtx,
    user_id: &str,
    service: &SignupService,
) -> anyhow::Result<()> {
    use crate::principal::{SERVICE_CONSUMER, SERVICE_TYPE, USER_TYPE};
    use crate::zanzibar::{ObjectRef, SubjectRef, Tuple};

    let store = ctx
        .agent_identity
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("agent identity store not configured"))?;
    let instance = store
        .get_instance_by_slug(&service.tenant, &service.slug)
        .await?
        .filter(|i| i.status == "active")
        .ok_or_else(|| anyhow::anyhow!("service not found"))?;
    let held = store
        .list_subscriptions_for_service(&instance.did, Some(user_id))
        .await?;
    if !held.iter().any(|s| s.status != "revoked") {
        crate::agent_identity::subscribe(store.as_ref(), user_id, &service.tenant, &service.slug)
            .await
            .map_err(|r| anyhow::anyhow!("subscribe: {}", r.status()))?;
    }
    let zanzibar = ctx
        .zanzibar
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("authorization store not configured"))?;
    zanzibar
        .write_tuple(&Tuple::direct(
            ObjectRef::new(SERVICE_TYPE, instance.did),
            SERVICE_CONSUMER,
            SubjectRef::direct(USER_TYPE, user_id),
        ))
        .await
}

#[cfg(not(feature = "auth-zanzibar"))]
async fn provision_service(
    _ctx: &AuthCtx,
    _user_id: &str,
    _service: &SignupService,
) -> anyhow::Result<()> {
    Err(anyhow::anyhow!("auth-zanzibar feature not compiled in"))
}

pub struct RenderedInvite {
    pub subject: String,
    pub text: String,
    pub html: String,
}

fn escape(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '&' => "&amp;".to_string(),
            '<' => "&lt;".to_string(),
            '>' => "&gt;".to_string(),
            '"' => "&quot;".to_string(),
            '\'' => "&#39;".to_string(),
            c => c.to_string(),
        })
        .collect()
}

fn expiry_line(expires_at: Option<f64>) -> String {
    match expires_at.and_then(|t| chrono::DateTime::from_timestamp(t as i64, 0)) {
        Some(d) => format!("One use. Expires {}.", d.format("%-d %b %Y")),
        None => "One use. It does not expire.".to_string(),
    }
}

/// The invite as plain text and HTML. Everything a person typed (inviter
/// name, note) is escaped in the HTML.
pub fn render_invite(mail: &InviteMail<'_>) -> RenderedInvite {
    let expiry = expiry_line(mail.expires_at);
    let note_text = mail
        .note
        .map(|n| format!("Their note:\n{n}\n\n"))
        .unwrap_or_default();
    let text = format!(
        "{inviter} invited you to NeutronID.\n\n{note_text}\
         Your invite code: {code}\n{expiry}\n\n\
         Create your NeutronID Org:\n{url}\n\n\
         What you get: your own Org and account, each with its own DID; \
         agents you register under your Org; Peg, already subscribed.\n\n\
         You received this because {inviter} entered your address. If you did not \
         expect it, ignore it: the code does nothing until someone uses it.",
        inviter = mail.inviter,
        code = mail.code,
        url = mail.signup_url,
    );
    let note_html = mail
        .note
        .map(|n| {
            format!(
                "<blockquote style=\"margin:14px 0;padding:2px 0 2px 14px;\
                 border-left:3px solid #6366f1\">{}</blockquote>",
                escape(n)
            )
        })
        .unwrap_or_default();
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta name=\"color-scheme\" content=\"light dark\">\
         <style>@media (prefers-color-scheme: dark){{body,.card{{background:#0b1020!important;color:#e5e7f2!important}}\
         .code{{background:#111936!important}}}}</style></head>\
         <body style=\"margin:0;padding:24px;background:#f4f5f9;color:#0f172a;\
         font-family:system-ui,-apple-system,Segoe UI,sans-serif\">\
         <div class=\"card\" style=\"max-width:520px;margin:0 auto;padding:28px;\
         background:#fff;border-radius:12px\">\
         <div style=\"font-size:20px;font-weight:700\">agentid<span style=\"opacity:.6\">.rs</span></div>\
         <p style=\"font-size:16px\"><b>{inviter}</b> invited you to NeutronID.</p>{note_html}\
         <div class=\"code\" style=\"text-align:center;padding:18px;margin:18px 0;border-radius:10px;\
         background:#f1f2fb\"><div style=\"font-size:12px;opacity:.7\">Your invite code</div>\
         <div style=\"font:700 22px ui-monospace,Menlo,monospace;letter-spacing:.06em;margin:6px 0\">{code}</div>\
         <div style=\"font-size:12px;opacity:.7\">{expiry}</div></div>\
         <p style=\"text-align:center\"><a href=\"{url}\" style=\"display:inline-block;padding:12px 22px;\
         background:#4f46e5;color:#fff;border-radius:8px;text-decoration:none;font-weight:600\">\
         Create your NeutronID Org</a></p>\
         <p style=\"text-align:center;font-size:12px;opacity:.7\">{url_text}</p>\
         <h3 style=\"font-size:14px\">What you get</h3>\
         <ul style=\"padding-left:18px;font-size:14px;line-height:1.6\">\
         <li><b>Your own Org, with its DID.</b> You are its first Admin.</li>\
         <li><b>Your own account, with its DID.</b></li>\
         <li><b>Agents.</b> Register agents under your Org; each gets its own DID and key.</li>\
         <li><b>Peg, included.</b> Work tracking for you and your agents, already subscribed.</li></ul>\
         <p style=\"font-size:12px;opacity:.7\">You received this because {inviter} entered your \
         address. If you did not expect it, ignore it: the code does nothing until someone uses it.</p>\
         </div></body></html>",
        inviter = escape(mail.inviter),
        code = escape(mail.code),
        url = escape(mail.signup_url),
        url_text = escape(mail.signup_url),
    );
    RenderedInvite {
        subject: format!("{} invited you to create your NeutronID Org", mail.inviter),
        text,
        html,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mail<'a>(inviter: &'a str, note: Option<&'a str>) -> InviteMail<'a> {
        InviteMail {
            recipient: "sam@example.com",
            inviter,
            org: "Org",
            code: "INV-7QK2-M9XD-4TFA",
            signup_url: "https://neutronid.ai/signup?code=INV-7QK2-M9XD-4TFA",
            note,
            expires_at: Some(1_798_675_200.0),
        }
    }

    #[test]
    fn the_email_carries_inviter_code_link_note_and_expiry() {
        let r = render_invite(&mail("Nayeem", Some("Say hi when you are in.")));
        assert_eq!(r.subject, "Nayeem invited you to create your NeutronID Org");
        for part in [&r.text, &r.html] {
            assert!(part.contains("Nayeem"));
            assert!(part.contains("INV-7QK2-M9XD-4TFA"));
            assert!(part.contains("https://neutronid.ai/signup?code=INV-7QK2-M9XD-4TFA"));
            assert!(part.contains("Say hi when you are in."));
            assert!(part.contains("Expires 31 Dec 2026"), "{part}");
        }
    }

    #[test]
    fn typed_text_cannot_inject_markup() {
        let r = render_invite(&mail("<b>Mallory</b>", Some("<script>x</script>")));
        assert!(!r.html.contains("<script>"));
        assert!(!r.html.contains("<b>Mallory</b>"));
        assert!(r.html.contains("&lt;script&gt;"));
    }

    #[test]
    fn codes_are_grouped_and_never_repeat() {
        let a = new_invite_code();
        assert!(a.starts_with("INV-") && a.len() == 18, "{a}");
        assert_eq!(a.matches('-').count(), 3);
        assert_ne!(a, new_invite_code());
    }
}
