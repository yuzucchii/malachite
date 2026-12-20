//! "Turn on the Vertex AI API for me" (docs/specs/gemini.md §17): the owner's one-step fix of the API-disabled 403,
//! with their own Google sign-in. Run only when the owner asks (`Request::EnableProviderApi`); never by an agent.
//!
//! 1. `GET {root}/projects/{project}/services/aiplatform.googleapis.com`: already `ENABLED` means nothing to do (when
//!    the account may not read it, step 2 runs anyway).
//! 2. `POST {root}/projects/{project}/services/aiplatform.googleapis.com:enable` with `x-goog-user-project`.
//! 3. The long-running operation it returns is read again (`GET {root}/{operation name}`) until `done`, for up to
//!    [`EnableOptions::give_up_after`] (about 2 minutes).
//!
//! `{root}` is `https://serviceusage.googleapis.com/v1`, or `MLC_GOOGLE_SERVICE_USAGE_URL` under `MLC_HOME` (tests,
//! [`mlc_auth::GoogleAdc::service_usage_url`]). Every answer is a plain sentence ([`ApiEnable`]); the token is never
//! in one.

use super::{parse_google_error, read_capped, url_encode};
use crate::hosted::scrub;
use mlc_auth::{AuthError, AuthManager, GoogleCredential};
use mlc_protocol::keys::{ApiEnable, ApiEnableOutcome};
use serde_json::Value;
use std::time::{Duration, Instant};

/// The Vertex AI API's service name.
pub const VERTEX_API: &str = "aiplatform.googleapis.com";
/// The role that may turn APIs on.
pub const ADMIN_ROLE: &str = "roles/serviceusage.serviceUsageAdmin";
const BODY_CAP: usize = 256 * 1024;
const CALL_TIMEOUT: Duration = Duration::from_secs(20);

/// How long to follow Google's operation.
#[derive(Clone, Copy, Debug)]
pub struct EnableOptions {
    pub poll_every: Duration,
    pub give_up_after: Duration,
}

impl Default for EnableOptions {
    fn default() -> Self { EnableOptions { poll_every: Duration::from_secs(3), give_up_after: Duration::from_secs(120) } }
}

/// The console page that turns the API on by hand.
pub fn console_link(service: &str, project: &str) -> String { format!("https://console.cloud.google.com/apis/library/{service}?project={}", url_encode(project)) }

/// The billing page of a project.
pub fn billing_link(project: &str) -> String { format!("https://console.cloud.google.com/billing/linkedaccount?project={}", url_encode(project)) }

/// Turn the Vertex AI API on in the signed-in project.
pub async fn enable_vertex_api(auth: &AuthManager, opts: EnableOptions) -> ApiEnable {
    let adc = auth.google_adc();
    let cred = match adc.credential().await {
        Ok(c) => c,
        Err(e) => return no_credential(&e),
    };
    let root = adc.service_usage_url();
    Enabler { http: client(), root, cred, opts }.run().await
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CALL_TIMEOUT)
        .timeout(CALL_TIMEOUT)
        .user_agent(concat!("malachite/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_default()
}

fn answer(outcome: ApiEnableOutcome, message: String, project: &str, link: Option<String>) -> ApiEnable {
    ApiEnable { outcome, message, service: VERTEX_API.into(), project: project.into(), link }
}

fn no_credential(e: &AuthError) -> ApiEnable {
    let (outcome, message) = match e {
        AuthError::NotSignedIn(_) => (ApiEnableOutcome::NotSignedIn, "You are not signed in with Google. Run `agents-cli login -i`, then try again.".to_string()),
        AuthError::Unauthorized(m) => (ApiEnableOutcome::NotSignedIn, m.clone()),
        AuthError::Config(m) | AuthError::Other(m) => (ApiEnableOutcome::Failed, m.clone()),
        other => (ApiEnableOutcome::Failed, other.to_string()),
    };
    answer(outcome, message, "", None)
}

struct Enabler {
    http: reqwest::Client,
    root: String,
    cred: GoogleCredential,
    opts: EnableOptions,
}

/// One answer from Google: status and body (the token scrubbed out).
struct Reply {
    status: u16,
    body: String,
}

impl Enabler {
    fn p(&self) -> &str { &self.cred.project }

    fn service_url(&self) -> String { format!("{}/projects/{}/services/{VERTEX_API}", self.root, url_encode(self.p())) }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Reply, ApiEnable> {
        let resp = req
            .bearer_auth(&self.cred.token)
            .header("x-goog-user-project", self.cred.quota_project.as_str())
            .send()
            .await
            .map_err(|e| self.failed(format!("Could not reach Google's Service Usage API: {}", scrub(&e.to_string(), &self.cred.token))))?;
        let status = resp.status().as_u16();
        let body = read_capped(resp, BODY_CAP, &self.cred.token).await.unwrap_or_default();
        Ok(Reply { status, body })
    }

    fn failed(&self, message: String) -> ApiEnable { answer(ApiEnableOutcome::Failed, message, self.p(), Some(console_link(VERTEX_API, self.p()))) }

    fn done(&self) -> ApiEnable {
        answer(ApiEnableOutcome::Done, format!("The Vertex AI API is on in project {}. Gemini requests work now (Google may take a minute to agree everywhere).", self.p()), self.p(), None)
    }

    async fn run(self) -> ApiEnable {
        // 1. Already on?
        if let Ok(r) = self.send(self.http.get(self.service_url())).await
            && r.status == 200
            && serde_json::from_str::<Value>(&r.body).ok().and_then(|v| v.get("state").and_then(Value::as_str).map(str::to_string)).as_deref() == Some("ENABLED")
        {
            return answer(ApiEnableOutcome::AlreadyOn, format!("The Vertex AI API is already on in project {}.", self.p()), self.p(), None);
        }
        // 2. Turn it on.
        let r = match self.send(self.http.post(format!("{}:enable", self.service_url())).json(&serde_json::json!({}))).await {
            Ok(r) => r,
            Err(a) => return a,
        };
        if !(200..300).contains(&r.status) {
            return self.refused(r.status, &r.body);
        }
        // 3. Follow the operation.
        let started = Instant::now();
        let mut op: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
        loop {
            if op.get("done").and_then(Value::as_bool) == Some(true) {
                return match op.get("error") {
                    Some(e) if !e.is_null() => self.operation_error(e),
                    _ => self.done(),
                };
            }
            let Some(name) = op.get("name").and_then(Value::as_str).filter(|n| valid_operation(n)).map(str::to_string) else {
                // No operation to follow: Google took the request.
                return self.done();
            };
            if started.elapsed() + self.opts.poll_every > self.opts.give_up_after {
                return answer(
                    ApiEnableOutcome::StillWorking,
                    format!("Google is still turning the Vertex AI API on in project {}. Try again in a minute.", self.p()),
                    self.p(),
                    Some(console_link(VERTEX_API, self.p())),
                );
            }
            tokio::time::sleep(self.opts.poll_every).await;
            let r = match self.send(self.http.get(format!("{}/{name}", self.root))).await {
                Ok(r) => r,
                Err(a) => return a,
            };
            if !(200..300).contains(&r.status) {
                return self.refused(r.status, &r.body);
            }
            op = serde_json::from_str(&r.body).unwrap_or(Value::Null);
        }
    }

    /// An HTTP error from Service Usage, in words.
    fn refused(&self, status: u16, body: &str) -> ApiEnable {
        let (message, gstatus, reason, _) = parse_google_error(body);
        self.classify(status, gstatus.as_deref(), reason.as_deref(), &message)
    }

    /// A finished operation's `error` (`{code, message}`, gRPC codes: 7 permission denied, 9 failed precondition).
    fn operation_error(&self, e: &Value) -> ApiEnable {
        let code = e.get("code").and_then(Value::as_u64).unwrap_or(0);
        let message = e.get("message").and_then(Value::as_str).unwrap_or("").to_string();
        let reason = e.get("details").and_then(Value::as_array).and_then(|d| d.iter().find_map(|x| x.get("reason").and_then(Value::as_str))).map(str::to_string);
        let status = match code {
            7 => 403,
            9 => 400,
            16 => 401,
            _ => 500,
        };
        self.classify(status, None, reason.as_deref(), &message)
    }

    fn classify(&self, status: u16, gstatus: Option<&str>, reason: Option<&str>, message: &str) -> ApiEnable {
        let p = self.p();
        let lower = message.to_ascii_lowercase();
        if reason == Some("BILLING_DISABLED") || lower.contains("billing") {
            return answer(
                ApiEnableOutcome::BillingNeeded,
                format!("Project {p} needs a billing account before the Vertex AI API can be turned on. Link one, then try again."),
                p,
                Some(billing_link(p)),
            );
        }
        if status == 401 {
            return answer(ApiEnableOutcome::NotSignedIn, "Your Google sign-in was refused. Run `agents-cli login -i` again.".into(), p, None);
        }
        if reason == Some("SERVICE_DISABLED") || lower.contains("service usage api has not been used") || lower.contains("serviceusage.googleapis.com") && lower.contains("disabled") {
            return answer(
                ApiEnableOutcome::Failed,
                format!("Malachite can't turn APIs on in project {p}: the Service Usage API is off there. Turn the Vertex AI API on in the console instead."),
                p,
                Some(console_link(VERTEX_API, p)),
            );
        }
        if status == 403 || gstatus == Some("PERMISSION_DENIED") {
            return answer(
                ApiEnableOutcome::PermissionDenied,
                format!(
                    "Your Google account may not turn APIs on in project {p}. It needs the Service Usage Admin role ({ADMIN_ROLE}); ask a project owner to grant it or to turn the Vertex AI API on."
                ),
                p,
                Some(console_link(VERTEX_API, p)),
            );
        }
        let said = if message.trim().is_empty() { format!("HTTP {status}") } else { scrub(message.trim(), &self.cred.token) };
        self.failed(format!("Google could not turn the Vertex AI API on in project {p}: {said}"))
    }
}

/// `operations/<id>` with plain characters only (it goes into a URL path).
fn valid_operation(name: &str) -> bool {
    name.starts_with("operations/") && name.len() < 300 && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b':'))
}
