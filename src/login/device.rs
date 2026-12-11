use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{Client, RequestBuilder, redirect::Policy};
use serde::{Deserialize, de::DeserializeOwned};
use tokio::time::{Instant, sleep, timeout_at};

const OAUTH: &str = "https://oauth.yandex.ru";
const EXPIRED: &str = "Device code expired. Run tuiya login for a new code.";

pub(super) struct Credentials {
    id: &'static str,
    secret: &'static str,
}

impl Credentials {
    pub(super) fn new(id: &'static str, secret: &'static str) -> Result<Self> {
        let id = id.trim();
        ensure!(!id.is_empty(), "Device login requires a client ID.");
        Ok(Self {
            id,
            secret: secret.trim(),
        })
    }
}

#[derive(Debug)]
pub(super) enum DeviceError {
    UnsupportedGrant,
    Stop(anyhow::Error),
}

impl From<anyhow::Error> for DeviceError {
    fn from(error: anyhow::Error) -> Self {
        Self::Stop(error)
    }
}

type DeviceResult<T> = Result<T, DeviceError>;

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_url: String,
    expires_in: u64,
    interval: u64,
}

impl DeviceCode {
    fn validate(&self) -> Result<()> {
        ensure!(
            matches!(
                self.verification_url.as_str(),
                "https://ya.ru/device" | "https://oauth.yandex.ru/device"
            ),
            "Unexpected device verification URL from Yandex"
        );
        ensure!(
            !self.device_code.is_empty()
                && !self.user_code.is_empty()
                && self.user_code.len() <= 64
                && self
                    .user_code
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-'),
            "Invalid device code response from Yandex"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Reply<T> {
    Error { error: String },
    Ok(T),
}

// Never include a response body or a deserialization error in diagnostics:
// either can contain a credential. Only accept success payloads on HTTP 2xx.
async fn request<T: DeserializeOwned>(post: RequestBuilder) -> Result<Reply<T>> {
    let response = post.send().await.context("Cannot reach Yandex OAuth")?;
    let status = response.status();
    match response.json().await {
        Ok(reply @ Reply::Error { .. }) => Ok(reply),
        Ok(reply) if status.is_success() => Ok(reply),
        _ => bail!("Unexpected response from Yandex OAuth (HTTP {status})"),
    }
}

fn oauth_error(code: &str) -> DeviceError {
    let message = match code {
        "unsupported_grant_type" => return DeviceError::UnsupportedGrant,
        "access_denied" | "authorization_declined" => "Device login was declined.",
        "expired_token" | "invalid_grant" => EXPIRED,
        "invalid_client" | "unauthorized_client" => {
            "Yandex rejected the OAuth client. Check the client ID, secret and application access."
        }
        _ => "Yandex could not complete device login. Run tuiya login to try again.",
    };
    DeviceError::Stop(anyhow!(message))
}

async fn request_code(http: &Client, base: &str, creds: &Credentials) -> DeviceResult<DeviceCode> {
    let post = http
        .post(format!("{base}/device/code"))
        .form(&[("client_id", creds.id)]);
    match request::<DeviceCode>(post).await? {
        Reply::Ok(code) => {
            code.validate()?;
            Ok(code)
        }
        Reply::Error { error } => Err(oauth_error(&error)),
    }
}

async fn poll_token(
    http: &Client,
    base: &str,
    creds: &Credentials,
    code: &DeviceCode,
) -> DeviceResult<String> {
    let mut interval = Duration::from_secs(code.interval.max(1));
    loop {
        sleep(interval).await;
        let post = http
            .post(format!("{base}/token"))
            .basic_auth(creds.id, Some(creds.secret))
            .form(&[
                ("grant_type", "device_code"),
                ("code", code.device_code.as_str()),
            ]);
        match request::<Token>(post).await? {
            Reply::Ok(token) => {
                if token.access_token.trim().is_empty() {
                    return Err(anyhow!("Yandex returned an empty token").into());
                }
                return Ok(token.access_token);
            }
            Reply::Error { error } => match error.as_str() {
                "authorization_pending" => (),
                "slow_down" => interval += Duration::from_secs(5),
                _ => return Err(oauth_error(&error)),
            },
        }
    }
}

pub(super) async fn sign_in(creds: &Credentials) -> DeviceResult<String> {
    let http = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .context("Cannot build Yandex OAuth client")?;
    authorize(&http, OAUTH, creds, |code| {
        println!(
            "Open {} on this or another device and enter code: {}",
            code.verification_url, code.user_code
        );
        println!("Waiting for sign-in. Press Ctrl-C to cancel.");
        super::open_browser(&code.verification_url);
    })
    .await
}

async fn authorize(
    http: &Client,
    base: &str,
    creds: &Credentials,
    show: impl FnOnce(&DeviceCode),
) -> DeviceResult<String> {
    let code = request_code(http, base, creds).await?;
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(code.expires_in))
        .context("Invalid device code lifetime from Yandex")?;
    show(&code);
    timeout_at(deadline, poll_token(http, base, creds, &code))
        .await
        .context(EXPIRED)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[test]
    fn device_login_accepts_an_empty_secret_but_requires_a_client_id() {
        let client = Credentials::new("id", "").unwrap();
        assert_eq!(client.id, "id");
        assert_eq!(client.secret, "");
        assert!(Credentials::new(" ", "secret").is_err());
    }

    // Script both sides of a device exchange, without opening a browser or
    // touching a real account. Check that only the polling endpoint gets the secret.
    async fn exchange(expires: u64, replies: &[(&str, &str)]) -> DeviceResult<String> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = async move {
            let first = format!(
                r#"{{"device_code":"private","user_code":"ABC-DEF","verification_url":"https://ya.ru/device","expires_in":{expires},"interval":1}}"#
            );
            for (i, (status, json)) in std::iter::once(("200 OK", first.as_str()))
                .chain(replies.iter().copied())
                .enumerate()
            {
                let mut io = BufReader::new(listener.accept().await.unwrap().0);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(io.read_line(&mut headers).await.unwrap(), 0);
                }
                let headers = headers.to_ascii_lowercase();
                let size: usize = headers
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                let mut body = vec![0; size];
                io.read_exact(&mut body).await.unwrap();
                if i == 0 {
                    assert!(headers.starts_with("post /device/code "));
                    assert!(!headers.contains("authorization:"));
                    assert_eq!(body, b"client_id=app");
                } else {
                    assert!(headers.starts_with("post /token "));
                    assert!(headers.contains("authorization: basic "));
                    assert_eq!(body, b"grant_type=device_code&code=private");
                }
                io.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",json.len()).as_bytes()).await.unwrap();
            }
        };
        let creds = Credentials {
            id: "app",
            secret: "test-secret",
        };
        let http = Client::builder().no_proxy().build().unwrap();
        let login = authorize(&http, &base, &creds, |c| assert_eq!(c.user_code, "ABC-DEF"));
        let (_, result) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(server, login)
        })
        .await
        .unwrap();
        result
    }

    #[tokio::test]
    async fn waits_for_approval_before_returning_a_token() {
        let token = exchange(
            30,
            &[
                ("400 Bad Request", r#"{"error":"authorization_pending"}"#),
                ("200 OK", r#"{"access_token":"approved"}"#),
            ],
        )
        .await
        .unwrap();
        assert_eq!(token, "approved");
    }

    #[tokio::test]
    async fn stops_on_denial_without_echoing_response() {
        let error = exchange(
            30,
            &[(
                "400 Bad Request",
                r#"{"error":"access_denied","error_description":"private"}"#,
            )],
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, DeviceError::Stop(reason) if reason.to_string() == "Device login was declined.")
        );
    }

    #[tokio::test]
    async fn reports_an_unsupported_device_grant() {
        let error = exchange(
            30,
            &[("400 Bad Request", r#"{"error":"unsupported_grant_type"}"#)],
        )
        .await
        .unwrap_err();
        assert!(matches!(error, DeviceError::UnsupportedGrant));
    }

    #[tokio::test]
    async fn slow_down_delays_next_poll_beyond_expiry() {
        let error = exchange(3, &[("400 Bad Request", r#"{"error":"slow_down"}"#)])
            .await
            .unwrap_err();
        assert!(matches!(error, DeviceError::Stop(reason) if reason.to_string() == EXPIRED));
    }
}
