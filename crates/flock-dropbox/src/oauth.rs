//! Connecting a Dropbox account where there's no browser to come back to: the OAuth code flow with PKCE and no
//! redirect URI. The helper makes a verifier, sends the person to Dropbox's page with its challenge, and Dropbox shows
//! them a code to paste back; the helper exchanges code and verifier for a refresh token (`token_access_type=offline`).
//! The app's key is public, and there's no secret: PKCE is what keeps a stolen code useless.

use crate::client::Endpoints;
use crate::{base64url, percent_encode};
use sha2::{Digest, Sha256};

/// The S256 challenge for `verifier`: what Dropbox checks the verifier against when the code is exchanged.
pub fn challenge_for(verifier: &str) -> String {
    base64url(&Sha256::digest(verifier.as_bytes()))
}

/// A verifier, and the challenge sent to Dropbox for it.
#[derive(Clone)]
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl std::fmt::Debug for Pkce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pkce").field("challenge", &self.challenge).finish_non_exhaustive()
    }
}

impl Pkce {
    /// From 32 random bytes: a 43-character verifier (RFC 7636 wants 43 to 128) and its S256 challenge.
    pub fn new(random: [u8; 32]) -> Pkce {
        let verifier = base64url(&random);
        let challenge = challenge_for(&verifier);
        Pkce { verifier, challenge }
    }

    /// The page the person opens to let the app in; it ends by showing them the code.
    pub fn authorize_url(&self, endpoints: &Endpoints, app_key: &str) -> String {
        format!(
            "{}?client_id={}&response_type=code&token_access_type=offline&code_challenge={}&code_challenge_method=S256",
            endpoints.authorize,
            percent_encode(app_key),
            percent_encode(&self.challenge)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_is_rfc_7636s_example() {
        // RFC 7636, appendix B.
        let random = [
            116, 24, 223, 180, 151, 153, 224, 37, 79, 250, 96, 125, 216, 173, 187, 186, 22, 212, 37, 77, 105, 214, 191, 240, 91, 88, 5, 88, 83, 132,
            141, 121,
        ];
        let pkce = Pkce::new(random);
        assert_eq!(pkce.verifier, "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(pkce.challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn authorize_url_asks_for_an_offline_token_with_s256() {
        let pkce = Pkce::new([7; 32]);
        let url = pkce.authorize_url(&Endpoints::default(), "abc123");
        assert!(url.starts_with("https://www.dropbox.com/oauth2/authorize?client_id=abc123&response_type=code"));
        assert!(url.contains("token_access_type=offline"));
        assert!(url.contains(&format!("code_challenge={}", pkce.challenge)));
        assert!(url.ends_with("code_challenge_method=S256"));
        assert!(!url.contains("redirect_uri"));
        assert!(!url.contains(&pkce.verifier));
    }
}
