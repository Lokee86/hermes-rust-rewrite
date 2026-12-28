//! Stock identity verification and browser-to-Desktop approval.
use super::*;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use std::io::Write;

#[cfg(test)]
mod tests;

pub(in crate::auth) const ISSUER: &str = "https://accounts.google.com";
const OWNER_FILE: &str = "oauth-owner.json";
const CHALLENGE_TTL: Duration = Duration::from_secs(300);
const SESSION_TTL: Duration = Duration::from_secs(43_200);
const MAX_PENDING: usize = 64;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct VerifiedIdentity {
    pub issuer: String,
    pub subject: String,
}

/// Issued only after Mercury verifies a provider exchange. The opaque login
/// ID follows the session and never leaves the trusted host as a credential.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct VerifiedLogin {
    identity: VerifiedIdentity,
    id: [u8; 16],
}

impl VerifiedLogin {
    fn new(identity: VerifiedIdentity) -> Self {
        Self {
            identity,
            id: *Uuid::new_v4().as_bytes(),
        }
    }

    pub(crate) fn identity(&self) -> &VerifiedIdentity {
        &self.identity
    }

    #[cfg(any(feature = "reliquary", test))]
    pub(crate) fn id(&self) -> [u8; 16] {
        self.id
    }

    #[cfg(test)]
    pub(crate) fn fixture(identity: VerifiedIdentity) -> Self {
        Self::new(identity)
    }
}

struct Google {
    client_id: String,
    client_secret: Option<String>,
    authorize: String,
    token: String,
    jwks: String,
    client: reqwest::Client,
    keys: Mutex<Option<(Instant, Keys)>>,
}

#[derive(Deserialize)]
struct IdToken {
    id_token: String,
}

#[derive(Deserialize)]
struct TokenHeader {
    alg: String,
    kid: String,
}

#[derive(Deserialize)]
struct TokenClaims {
    iss: String,
    sub: String,
    aud: String,
    azp: Option<String>,
    exp: u64,
    iat: u64,
    nonce: String,
}

#[derive(Deserialize)]
struct Key {
    kid: String,
    kty: String,
    alg: Option<String>,
    #[serde(rename = "use")]
    purpose: Option<String>,
    n: String,
    e: String,
}

#[derive(Deserialize)]
struct Keys {
    keys: Vec<Key>,
}

impl Google {
    fn load(#[cfg(test)] fixture: Option<&str>) -> Result<Option<Self>> {
        let client_id = setting(
            "MERCURY_GOOGLE_DESKTOP_CLIENT_ID",
            option_env!("MERCURY_GOOGLE_DESKTOP_CLIENT_ID").map(str::to_owned),
        )?;
        #[cfg(test)]
        let client_id = if fixture.is_some() {
            Some("mercury-fixture".into())
        } else {
            client_id
        };
        let Some(client_id) = client_id else {
            return Ok(None);
        };
        ensure!(
            client_id.len() <= 255 && client_id.bytes().all(|b| b.is_ascii_graphic()),
            "Invalid Mercury Google Desktop client ID"
        );
        let provider = Self {
            client_id,
            client_secret: setting("MERCURY_GOOGLE_DESKTOP_CLIENT_SECRET", None)?,
            authorize: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token: "https://oauth2.googleapis.com/token".into(),
            jwks: "https://www.googleapis.com/oauth2/v3/certs".into(),
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .no_proxy()
                .build()?,
            keys: Mutex::new(None),
        };
        #[cfg(test)]
        let provider = match fixture {
            Some(base) => Self {
                authorize: format!("{base}/authorize"),
                token: format!("{base}/token"),
                jwks: format!("{base}/keys"),
                client_secret: None,
                ..provider
            },
            None => provider,
        };
        Ok(Some(provider))
    }

    fn authorization_url(&self, challenge: &Challenge) -> Result<reqwest::Url> {
        let mut url = reqwest::Url::parse(&self.authorize)?;
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("response_type", "code")
            .append_pair("scope", "openid")
            .append_pair("redirect_uri", challenge.redirect.as_str())
            .append_pair("state", &challenge.state)
            .append_pair("nonce", &challenge.nonce)
            .append_pair("code_challenge", &challenge.pkce)
            .append_pair("code_challenge_method", "S256")
            .append_pair("prompt", "select_account");
        Ok(url)
    }

    async fn exchange(&self, challenge: &Challenge, proof: &Proof) -> Result<VerifiedIdentity> {
        let mut form = vec![
            ("client_id", self.client_id.as_str()),
            ("grant_type", "authorization_code"),
            ("redirect_uri", challenge.redirect.as_str()),
            ("code", proof.code.as_str()),
            ("code_verifier", proof.code_verifier.as_str()),
        ];
        if let Some(value) = &self.client_secret {
            form.push(("client_secret", value));
        }
        let mut secrets = vec![proof.code.as_str(), proof.code_verifier.as_str()];
        if let Some(value) = &self.client_secret {
            secrets.push(value.as_str());
        }
        let token: IdToken = provider_json(
            self.client.post(&self.token).form(&form),
            "Google token exchange failed",
            &secrets,
        )
        .await?;
        self.verify(&token.id_token, &challenge.nonce).await
    }

    async fn verify(&self, compact: &str, nonce: &str) -> Result<VerifiedIdentity> {
        ensure!(compact.len() <= 16_384, "Oversized identity token");
        let (signed, signature) = compact.rsplit_once('.').context("Invalid identity token")?;
        let (header, claims) = signed.split_once('.').context("Invalid identity token")?;
        let header: TokenHeader = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header)?)?;
        ensure!(
            header.alg == "RS256" && !header.kid.is_empty(),
            "Unexpected signing algorithm"
        );
        let signature = URL_SAFE_NO_PAD.decode(signature)?;
        {
            let mut cache = self.keys.lock().await;
            let refresh = cache.as_ref().is_none_or(|(loaded, keys)| {
                loaded.elapsed() >= Duration::from_secs(3600)
                    || (loaded.elapsed() >= Duration::from_secs(30)
                        && !keys.keys.iter().any(|key| key.kid == header.kid))
            });
            if refresh {
                let keys: Keys = provider_json(
                    self.client.get(&self.jwks),
                    "Google signing key fetch failed",
                    &[],
                )
                .await?;
                *cache = Some((Instant::now(), keys));
            }
            let mut matches = cache
                .as_ref()
                .unwrap()
                .1
                .keys
                .iter()
                .filter(|key| key.kid == header.kid);
            let key = matches.next().context("Unknown signing key")?;
            ensure!(
                matches.next().is_none()
                    && key.kty == "RSA"
                    && key.alg.as_deref().is_none_or(|alg| alg == "RS256")
                    && key.purpose.as_deref().is_none_or(|usage| usage == "sig"),
                "Invalid signing key"
            );
            let key = RsaPublicKeyComponents {
                n: URL_SAFE_NO_PAD.decode(&key.n)?,
                e: URL_SAFE_NO_PAD.decode(&key.e)?,
            };
            key.verify(&RSA_PKCS1_2048_8192_SHA256, signed.as_bytes(), &signature)
                .map_err(|_| anyhow::anyhow!("Invalid identity-token signature"))?;
        }
        let claims: TokenClaims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims)?)?;
        let now = unix_seconds();
        ensure!(
            matches!(claims.iss.as_str(), ISSUER | "accounts.google.com")
                && claims.aud == self.client_id
                && claims
                    .azp
                    .as_ref()
                    .is_none_or(|party| party == &self.client_id)
                && claims.exp > now
                && claims.iat <= now + 60
                && claims.iat < claims.exp
                && same_secret(&claims.nonce, nonce)
                && valid_subject(&claims.sub),
            "Identity token does not match this sign-in"
        );
        Ok(VerifiedIdentity {
            issuer: ISSUER.into(),
            subject: claims.sub,
        })
    }
}

async fn provider_json<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
    context: &str,
    secrets: &[&str],
) -> Result<T> {
    let mut response = request
        .send()
        .await
        .map_err(|error| mercury_engine::redacted_request_error(context, error.without_url(), secrets))?
        .error_for_status()
        .map_err(|error| mercury_engine::redacted_request_error(context, error.without_url(), secrets))?;
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| mercury_engine::redacted_request_error(context, error.without_url(), secrets))?
    {
        ensure!(
            body.len() + chunk.len() <= 128 * 1024,
            "Oversized provider response"
        );
        body.extend_from_slice(&chunk);
    }
    // Typed JSON errors can quote a response value that was never in the request.
    serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("{context}: invalid provider response"))
}

fn valid_subject(value: &str) -> bool {
    !value.is_empty() && value.len() <= 255 && value.bytes().all(|b| b.is_ascii_graphic())
}

pub(super) struct OAuth {
    provider: Option<Google>,
    owner_path: PathBuf,
    owner: StdMutex<Option<VerifiedIdentity>>,
}

impl OAuth {
    pub(super) fn load(root: &Path, #[cfg(test)] fixture: Option<&str>) -> Result<Self> {
        let owner_path = root.join(OWNER_FILE);
        let owner = match File::open(&owner_path) {
            Ok(file) => {
                let identity: VerifiedIdentity = serde_json::from_reader(file)
                    .context("Could not read the profile's Mercury OAuth owner")?;
                ensure!(
                    identity.issuer == ISSUER && valid_subject(&identity.subject),
                    "Invalid Mercury OAuth owner identity"
                );
                Some(identity)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).context("Could not open the profile's Mercury OAuth owner");
            }
        };
        Ok(Self {
            provider: Google::load(
                #[cfg(test)]
                fixture,
            )?,
            owner_path,
            owner: StdMutex::new(owner),
        })
    }

    pub(super) fn configured(&self) -> bool {
        self.provider.is_some()
    }

    pub(super) fn enrolled(&self) -> bool {
        lock(&self.owner).is_some()
    }

    pub(super) fn admits(&self, verified: &VerifiedIdentity) -> bool {
        self.configured() && lock(&self.owner).as_ref() == Some(verified)
    }

    pub(super) fn owner(&self) -> Option<VerifiedIdentity> {
        lock(&self.owner).clone()
    }

    fn enroll(&self, verified: &VerifiedIdentity) -> Result<bool> {
        let mut owner = lock(&self.owner);
        if owner.is_some() {
            return Ok(false);
        }
        let mut file = tempfile::NamedTempFile::new_in(self.owner_path.parent().unwrap())?;
        serde_json::to_writer(&mut file, verified)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist_noclobber(&self.owner_path)?;
        *owner = Some(verified.clone());
        Ok(true)
    }
}

pub(super) struct Challenge {
    audience: Audience,
    redirect: reqwest::Url,
    state: String,
    nonce: String,
    pkce: String,
    enroll_owner: bool,
    expires: Instant,
}

pub(super) struct Handoff {
    browser: String,
    origin: String,
    approved: Option<LoginSession>,
    expires: Instant,
}

impl Challenge {
    pub(super) fn live(&self) -> bool {
        self.expires > Instant::now()
    }
}

impl Handoff {
    pub(super) fn live(&self) -> bool {
        self.expires > Instant::now()
    }
}

pub(super) struct PendingMember {
    pub(super) identity: VerifiedIdentity,
    expires: Instant,
}

impl PendingMember {
    pub(super) fn live(&self) -> bool {
        self.expires > Instant::now()
    }
}

impl VerifiedIdentity {
    pub(crate) fn policy_binding(&self) -> reliquary_governance::VerifiedIdentity {
        reliquary_governance::VerifiedIdentity::from_verified_claims(
            self.issuer.clone(),
            self.subject.clone(),
        )
    }
}

#[derive(Deserialize)]
pub(crate) struct Start {
    redirect_uri: String,
    state: String,
    code_challenge: String,
    #[serde(default)]
    enroll_owner: bool,
}

pub(crate) async fn start(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Start>,
) -> Response {
    let auth = &shared.auth;
    let audience = match auth.audience(shared.address, &headers, peer) {
        Ok(audience) => audience,
        Err(status) => return status.into_response(),
    };
    if body.enroll_owner {
        if audience != Audience::Local || !private_owner(&shared, &headers) {
            return StatusCode::FORBIDDEN.into_response();
        }
        if auth.oauth.enrolled() {
            return error(
                StatusCode::CONFLICT,
                "The gateway already has a Mercury OAuth owner",
            );
        }
    }
    let Some(provider) = &auth.oauth.provider else {
        return error(StatusCode::NOT_FOUND, "Mercury OAuth is not configured");
    };
    let Some(redirect) = loopback_redirect(&body.redirect_uri)
        .filter(|uri| uri.path() == "/callback" && uri.query().is_none())
    else {
        return error(StatusCode::BAD_REQUEST, "Invalid Desktop OAuth redirect");
    };
    if !pkce_text(&body.state)
        || URL_SAFE_NO_PAD
            .decode(&body.code_challenge)
            .map_or(true, |data| data.len() != 32)
    {
        return error(
            StatusCode::BAD_REQUEST,
            "Invalid Desktop OAuth state or PKCE challenge",
        );
    }
    let challenge = Challenge {
        audience,
        redirect,
        state: body.state,
        nonce: secret(),
        pkce: body.code_challenge,
        enroll_owner: body.enroll_owner,
        expires: Instant::now() + CHALLENGE_TTL,
    };
    let Ok(url) = provider.authorization_url(&challenge) else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Mercury OAuth provider is unavailable",
        );
    };
    let mut sessions = lock(&auth.sign_ins);
    sessions.prune();
    if sessions
        .mercury
        .values()
        .filter(|entry| entry.audience == audience)
        .count()
        >= MAX_PENDING
    {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many pending Desktop sign-ins",
        );
    }
    let request = secret();
    sessions.mercury.insert(request.clone(), challenge);
    protected(json!({"request":request,"authorization_url":url.as_str()}))
}

#[derive(Deserialize)]
pub(crate) struct Proof {
    request: String,
    code: String,
    state: String,
    code_verifier: String,
}

pub(crate) async fn token(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(proof): Json<Proof>,
) -> Response {
    let auth = &shared.auth;
    let audience = match auth.audience(shared.address, &headers, peer) {
        Ok(audience) => audience,
        Err(status) => return status.into_response(),
    };
    let Some(provider) = &auth.oauth.provider else {
        return error(StatusCode::NOT_FOUND, "Mercury OAuth is not configured");
    };
    let challenge = {
        let mut sessions = lock(&auth.sign_ins);
        sessions.prune();
        let Some(challenge) = sessions.mercury.get(&proof.request) else {
            return error(
                StatusCode::BAD_REQUEST,
                "Desktop OAuth challenge expired or unknown",
            );
        };
        if challenge.audience != audience
            || (challenge.enroll_owner && !private_owner(&shared, &headers))
        {
            return StatusCode::FORBIDDEN.into_response();
        }
        sessions.mercury.remove(&proof.request).unwrap()
    };
    let digest = digest::digest(&digest::SHA256, proof.code_verifier.as_bytes());
    if proof.code.is_empty()
        || proof.code.len() > 2048
        || !same_secret(&challenge.state, &proof.state)
        || !pkce_text(&proof.code_verifier)
        || !same_secret(&challenge.pkce, &URL_SAFE_NO_PAD.encode(digest))
    {
        return error(StatusCode::BAD_REQUEST, "Desktop OAuth proof did not match");
    }
    let Ok(verified) = provider.exchange(&challenge, &proof).await else {
        return error(
            StatusCode::UNAUTHORIZED,
            "Mercury could not verify the Google identity",
        );
    };
    if !challenge.live() {
        return error(StatusCode::BAD_REQUEST, "Desktop OAuth challenge expired");
    }
    if challenge.enroll_owner {
        match auth.oauth.enroll(&verified) {
            Ok(true) => {}
            Ok(false) => {
                return error(
                    StatusCode::CONFLICT,
                    "The gateway already has a Mercury OAuth owner",
                );
            }
            Err(_) => {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not save the Mercury OAuth owner",
                );
            }
        }
    }
    let member = if auth.oauth.admits(&verified) {
        None
    } else if let Some(member) = auth.teams.admit(&verified.policy_binding()) {
        Some(member)
    } else {
        let mut sessions = lock(&auth.sign_ins);
        sessions.prune();
        if auth.teams.catalog().is_none() {
            return error(
                StatusCode::FORBIDDEN,
                "This account is not enrolled on this gateway",
            );
        }
        let existing = sessions
            .pending_members
            .iter()
            .find(|(_, account)| account.identity == verified)
            .map(|(request, _)| request.clone());
        let request = if let Some(request) = existing {
            request
        } else {
            if sessions.pending_members.len() >= MAX_PENDING {
                return error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Too many accounts awaiting approval",
                );
            }
            let request = secret();
            sessions.pending_members.insert(
                request.clone(),
                PendingMember {
                    identity: verified,
                    expires: Instant::now() + CHALLENGE_TTL,
                },
            );
            request
        };
        let mut response = protected(json!({
            "error":"This account requires Teams enrolment or access",
            "team_request":request
        }));
        *response.status_mut() = StatusCode::FORBIDDEN;
        return response;
    };
    let identity = Identity {
        provider: "google",
        user: verified.subject.clone(),
        label: "Google account".into(),
        expires_at: 0,
        verified: Some(VerifiedLogin::new(verified)),
        member,
    };
    let mut sessions = lock(&auth.sign_ins);
    sessions.prune();
    if !auth.admits(&identity) {
        return unauthorized();
    }
    native_tokens(
        &mut sessions,
        identity,
        audience,
        SESSION_TTL,
        CancellationToken::new(),
    )
}

pub(crate) async fn revoke(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<Refresh>,
) -> Response {
    let auth = &shared.auth;
    let audience = match auth.audience(shared.address, &headers, peer) {
        Ok(audience) => audience,
        Err(status) => return status.into_response(),
    };
    let mut sessions = lock(&auth.sign_ins);
    if sessions
        .refresh
        .get(&body.refresh_token)
        .is_some_and(|grant| grant.audience == audience && grant.identity.verified.is_some())
    {
        let grant = sessions.refresh.remove(&body.refresh_token).unwrap();
        grant.revoked.cancel();
        sessions.native.remove(&grant.access);
    }
    (
        StatusCode::NO_CONTENT,
        [(header::CACHE_CONTROL, "no-store")],
    )
        .into_response()
}

fn browser_origin<'a>(
    auth: &'a Auth,
    shared: &Shared,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> std::result::Result<&'a Published, Response> {
    let published = auth.publication(shared.address, headers, peer)?;
    if one_header(headers, header::ORIGIN) != Some(published.origin.as_str()) {
        return Err(StatusCode::FORBIDDEN.into_response());
    }
    if !auth.oauth.configured() {
        return Err(error(
            StatusCode::NOT_FOUND,
            "Mercury OAuth is not configured",
        ));
    }
    Ok(published)
}

fn handoff_cookie(auth: &Auth, request: &str) -> String {
    format!("{}_desktop_{request}", auth.cookie)
}

pub(crate) async fn handoff_start(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(_): Json<serde_json::Map<String, Value>>,
) -> Response {
    let auth = &shared.auth;
    let published = match browser_origin(auth, &shared, &headers, peer) {
        Ok(published) => published,
        Err(response) => return response,
    };
    let mut sessions = lock(&auth.sign_ins);
    sessions.prune();
    if sessions.handoffs.len() >= MAX_PENDING {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many pending browser approvals",
        );
    }
    let request = secret();
    let browser = secret();
    sessions.handoffs.insert(
        request.clone(),
        Handoff {
            browser: browser.clone(),
            origin: published.origin.clone(),
            approved: None,
            expires: Instant::now() + CHALLENGE_TTL,
        },
    );
    let gateway = format!("{}{}", published.origin, published.prefix);
    let mut response = protected(json!({"request":request,"gateway":gateway}));
    cookie(
        &mut response,
        published,
        &handoff_cookie(auth, &request),
        &browser,
        CHALLENGE_TTL.as_secs(),
    );
    response
}

#[derive(Deserialize)]
pub(crate) struct HandoffRequest {
    request: String,
}

pub(crate) async fn handoff_approve(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<HandoffRequest>,
) -> Response {
    let auth = &shared.auth;
    let published = match auth.publication(shared.address, &headers, peer) {
        Ok(published) => published,
        Err(response) => return response,
    };
    let Some(bearer) = one_header(&headers, header::AUTHORIZATION)
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|_| credential_count(&headers) == 1)
    else {
        return unauthorized();
    };
    let mut sessions = lock(&auth.sign_ins);
    sessions.prune();
    let Some(session) = sessions
        .native
        .get(bearer)
        .filter(|session| session.audience == Audience::Remote && auth.admits(&session.identity))
        .filter(|session| session.identity.verified.is_some())
        .cloned()
    else {
        return unauthorized();
    };
    let Some(handoff) = sessions
        .handoffs
        .get_mut(&body.request)
        .filter(|handoff| handoff.origin == published.origin)
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "Browser approval expired or unknown",
        );
    };
    if handoff.approved.is_some() {
        return error(StatusCode::CONFLICT, "Browser sign-in already approved");
    }
    handoff.approved = Some(session);
    protected(json!({"ok":true}))
}

pub(crate) async fn handoff_redeem(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<HandoffRequest>,
) -> Response {
    let auth = &shared.auth;
    let published = match browser_origin(auth, &shared, &headers, peer) {
        Ok(published) => published,
        Err(response) => return response,
    };
    let mut sessions = lock(&auth.sign_ins);
    sessions.prune();
    let Some(handoff) = sessions
        .handoffs
        .get(&body.request)
        .filter(|handoff| handoff.origin == published.origin)
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "Browser approval expired or unknown",
        );
    };
    let key = handoff_cookie(auth, &body.request);
    if !auth
        .read_cookie(&headers, &key)
        .is_some_and(|value| same_secret(value, &handoff.browser))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(session) = handoff.approved.as_ref() else {
        return (StatusCode::ACCEPTED, [(header::CACHE_CONTROL, "no-store")]).into_response();
    };
    if !session.live() || !auth.admits(&session.identity) {
        sessions.handoffs.remove(&body.request);
        return unauthorized();
    }
    if sessions.browser.len() >= 256 {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many sign-ins");
    }
    let identity = session.identity.clone();
    sessions.handoffs.remove(&body.request);
    let token = new_browser_session(auth, &mut sessions, &headers, identity, SESSION_TTL);
    let mut response = protected(json!({"next":format!("{}/", published.prefix)}));
    cookie(&mut response, published, &key, "", 0);
    cookie(
        &mut response,
        published,
        &auth.cookie,
        &token,
        SESSION_TTL.as_secs(),
    );
    response
}
