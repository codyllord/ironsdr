//! Optional login. Two roles: `view` (waterfall, audio, recordings list and
//! downloads) and `control` (everything else). With no password configured
//! everyone gets `control`, which is only sensible on a trusted network.
//!
//! Browsers log in with POST /api/v1/login and get a signed session cookie
//! (`role.expiry.hmac`), so sessions survive restarts and changing either
//! password logs everyone out. Scripts and the desktop client can instead send
//! `Authorization: Bearer <password>` on every request.
//!
//! The page itself is plain HTTP on the LAN unless you put a TLS proxy in
//! front, so passwords cross the network in the clear.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::{header, HeaderMap};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const COOKIE: &str = "ironsdr_session";
pub const SESSION: Duration = Duration::from_secs(30 * 24 * 3600);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    None,
    View,
    Control,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Role::None => "none",
            Role::View => "view",
            Role::Control => "control",
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    /// Full control. Empty = no login at all.
    pub password: String,
    /// Optional: watch and listen only.
    pub view_password: String,
    /// What visitors who haven't logged in can do: "none" or "view".
    pub anonymous: Role,
}

pub struct Auth {
    cfg: AuthConfig,
    /// Session signing key, derived from both passwords.
    key: [u8; 32],
}

impl Auth {
    pub fn new(cfg: AuthConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(
            cfg.anonymous != Role::Control,
            "[auth] anonymous can be \"none\" or \"view\""
        );
        anyhow::ensure!(
            cfg.view_password.is_empty() || !cfg.password.is_empty(),
            "[auth] view_password needs a password too"
        );
        anyhow::ensure!(
            cfg.view_password.is_empty() || cfg.view_password != cfg.password,
            "[auth] view_password must differ from password"
        );
        let mut h = Sha256::new();
        h.update(b"ironsdr session key\0");
        h.update(cfg.password.as_bytes());
        h.update(b"\0");
        h.update(cfg.view_password.as_bytes());
        Ok(Self {
            key: h.finalize().into(),
            cfg,
        })
    }

    pub fn enabled(&self) -> bool {
        !self.cfg.password.is_empty()
    }

    pub fn anonymous(&self) -> Role {
        if self.enabled() {
            self.cfg.anonymous
        } else {
            Role::Control
        }
    }

    /// Role a password grants (constant-time compare).
    pub fn check_password(&self, pw: &str) -> Role {
        if !self.enabled() {
            return Role::Control;
        }
        if eq_ct(pw, &self.cfg.password) {
            Role::Control
        } else if !self.cfg.view_password.is_empty() && eq_ct(pw, &self.cfg.view_password) {
            Role::View
        } else {
            Role::None
        }
    }

    /// A session token for `role`, good for `SESSION`.
    pub fn issue(&self, role: Role) -> String {
        let exp = now() + SESSION.as_secs();
        let msg = format!("{}.{exp}", role.as_str());
        format!("{msg}.{}", hex::encode(self.mac(&msg)))
    }

    pub fn verify(&self, token: &str) -> Role {
        let Some((msg, sig)) = token.rsplit_once('.') else {
            return Role::None;
        };
        let Ok(sig) = hex::decode(sig) else {
            return Role::None;
        };
        let mut m = <Hmac<Sha256>>::new_from_slice(&self.key).expect("any key length");
        m.update(msg.as_bytes());
        if m.verify_slice(&sig).is_err() {
            return Role::None;
        }
        let Some((role, exp)) = msg.split_once('.') else {
            return Role::None;
        };
        if exp.parse::<u64>().map_or(true, |e| e < now()) {
            return Role::None;
        }
        match role {
            "view" => Role::View,
            "control" => Role::Control,
            _ => Role::None,
        }
    }

    /// Who is making this request: bearer password, session cookie, or anonymous.
    pub fn role(&self, headers: &HeaderMap) -> Role {
        if !self.enabled() {
            return Role::Control;
        }
        let bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|pw| self.check_password(pw.trim()));
        let cookie = cookie(headers, COOKIE).map(|t| self.verify(&t));
        bearer
            .into_iter()
            .chain(cookie)
            .max()
            .unwrap_or(Role::None)
            .max(self.cfg.anonymous)
    }

    fn mac(&self, msg: &str) -> Vec<u8> {
        let mut m = <Hmac<Sha256>>::new_from_slice(&self.key).expect("any key length");
        m.update(msg.as_bytes());
        m.finalize().into_bytes().to_vec()
    }
}

pub fn session_cookie(token: &str) -> String {
    format!(
        "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}",
        SESSION.as_secs()
    )
}

pub fn clear_cookie() -> String {
    format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_string())
}

/// Compare hashes so the time taken says nothing about the password.
fn eq_ct(a: &str, b: &str) -> bool {
    let (x, y) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    x.iter()
        .zip(y.iter())
        .fold(0u8, |acc, (p, q)| acc | (p ^ q))
        == 0
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn auth(anon: Role) -> Auth {
        Auth::new(AuthConfig {
            password: "secret".into(),
            view_password: "look".into(),
            anonymous: anon,
        })
        .unwrap()
    }

    #[test]
    fn passwords_and_tokens() {
        let a = auth(Role::None);
        assert_eq!(a.check_password("secret"), Role::Control);
        assert_eq!(a.check_password("look"), Role::View);
        assert_eq!(a.check_password("nope"), Role::None);
        assert_eq!(a.verify(&a.issue(Role::View)), Role::View);
        assert_eq!(a.verify(&a.issue(Role::Control)), Role::Control);
        // Tampering with the role breaks the signature.
        let forged = a.issue(Role::View).replacen("view", "control", 1);
        assert_eq!(a.verify(&forged), Role::None);
        // A new password invalidates old sessions.
        let t = a.issue(Role::Control);
        let b = Auth::new(AuthConfig {
            password: "other".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(b.verify(&t), Role::None);
    }

    #[test]
    fn request_roles() {
        let a = auth(Role::View);
        let mut h = HeaderMap::new();
        assert_eq!(a.role(&h), Role::View); // anonymous viewing
        h.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("x=1; {COOKIE}={}", a.issue(Role::Control))).unwrap(),
        );
        assert_eq!(a.role(&h), Role::Control);
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret"),
        );
        assert_eq!(auth(Role::None).role(&h), Role::Control);
        // No password configured: everyone controls.
        let open = Auth::new(AuthConfig::default()).unwrap();
        assert_eq!(open.role(&HeaderMap::new()), Role::Control);
    }
}
