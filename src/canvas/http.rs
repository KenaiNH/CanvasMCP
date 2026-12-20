use std::{collections::BTreeSet, fmt, io::Read, thread, time::Duration};

use chrono::{DateTime, Utc};
use reqwest::{
    StatusCode, Url,
    blocking::Client,
    header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, LINK, RETRY_AFTER, WWW_AUTHENTICATE},
    redirect,
};
use serde::de::DeserializeOwned;

const MAX_PAGES: usize = 50;
const MAX_BODY: u64 = 8 * 1024 * 1024;
const MAX_ATTEMPTS: usize = 3;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Issue {
    Credentials,
    Restricted,
    Unavailable,
    RateLimited,
    Transient,
    Redirect,
    UnsafeLink,
    InvalidResponse,
    PageLimit,
}

impl Issue {
    pub fn code(self) -> &'static str {
        match self {
            Self::Credentials => "invalid_or_expired_credentials",
            Self::Restricted => "restricted_access",
            Self::Unavailable => "unavailable_or_not_visible",
            Self::RateLimited => "rate_limited",
            Self::Transient => "transient_failure",
            Self::Redirect => "redirect_refused",
            Self::UnsafeLink => "unsafe_pagination_link",
            Self::InvalidResponse => "unexpected_response",
            Self::PageLimit => "pagination_limit",
        }
    }
}

impl fmt::Display for Issue {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(self.code())
    }
}

impl std::error::Error for Issue {}

pub struct Origin(Url);

impl Origin {
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        let url = Url::parse(value).ok().filter(|url| {
            url.scheme() == "https"
                && url.host().is_some()
                && url.path() == "/"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        });
        url.map(Self).ok_or_else(|| anyhow::anyhow!("Use a Canvas HTTPS origin, such as https://school.instructure.com, without a path, login, or query."))
    }

    pub fn canonical(&self) -> String {
        self.0.origin().ascii_serialization()
    }

    fn endpoint(&self, path: &str, query: &[(&str, &str)]) -> Url {
        let mut target = self.0.clone();
        target.set_path(path);
        if !query.is_empty() {
            target.query_pairs_mut().extend_pairs(query.iter().copied());
        }
        target
    }

    fn permits(&self, url: &Url, path: &str) -> bool {
        url.origin() == self.0.origin()
            && url.scheme() == "https"
            && url.path() == path
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && !url.query_pairs().any(|(key, _)| {
                matches!(
                    key.to_ascii_lowercase().as_str(),
                    "access_token" | "as_user_id" | "as_user"
                )
            })
    }
}

pub struct Http {
    origin: Origin,
    client: Client,
    authorization: HeaderValue,
}

pub struct PageScan<T> {
    pub rows: Vec<T>,
    pub issue: Option<Issue>,
}

impl Http {
    pub fn new(origin: Origin, token: String) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !token.is_empty()
                && token.len() <= 4096
                && token.bytes().all(|byte| byte.is_ascii_graphic()),
            "Enter the Canvas token only, with no spaces."
        );
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| anyhow::anyhow!("Invalid Canvas token format."))?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .user_agent(concat!("CanvasMCP/", env!("CARGO_PKG_VERSION")))
            .https_only(true)
            .redirect(redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| anyhow::anyhow!("Could not initialize the Canvas HTTPS client."))?;
        Ok(Self {
            origin,
            client,
            authorization,
        })
    }

    pub fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, Issue> {
        let (headers, value) = self.request(path, &self.origin.endpoint(path, &[]))?;
        if next_link(&headers)?.is_some() {
            return Err(Issue::InvalidResponse);
        }
        Ok(value)
    }

    pub fn pages<T, Body: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        unwrap: impl Fn(Body) -> Vec<T>,
    ) -> PageScan<T> {
        let mut rows = Vec::new();
        let mut seen = BTreeSet::new();
        let mut next = self.origin.endpoint(path, query);
        let issue = loop {
            if seen.len() == MAX_PAGES || !seen.insert(next.clone()) {
                break Some(Issue::PageLimit);
            }
            let (headers, page) = match self.request(path, &next) {
                Ok(result) => result,
                Err(issue) => break Some(issue),
            };
            rows.extend(unwrap(page));
            match next_link(&headers) {
                Ok(None) => break None,
                Ok(Some(link)) => match next.join(&link) {
                    Ok(url) if self.origin.permits(&url, path) => next = url,
                    _ => break Some(Issue::UnsafeLink),
                },
                Err(issue) => break Some(issue),
            }
        };
        PageScan { rows, issue }
    }

    fn request<T: DeserializeOwned>(&self, path: &str, url: &Url) -> Result<(HeaderMap, T), Issue> {
        if !self.origin.permits(url, path) {
            return Err(Issue::UnsafeLink);
        }
        let (headers, body) = retry(|| self.request_once(url), thread::sleep)?;
        let decoded = serde_json::from_slice(&body).map_err(|_| Issue::InvalidResponse)?;
        Ok((headers, decoded))
    }

    fn request_once(&self, url: &Url) -> Result<(HeaderMap, Vec<u8>), Failure> {
        let response = self
            .client
            .get(url.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .header(ACCEPT, "application/json")
            .send()
            .map_err(|_| Failure::new(Issue::Transient))?;
        let status = response.status();
        let headers = response.headers().clone();
        if !status.is_success() {
            return Err(Failure {
                issue: status_issue(status, headers.contains_key(WWW_AUTHENTICATE)),
                retry_after: retry_after(&headers, Utc::now()),
            });
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_BODY)
        {
            return Err(Failure::new(Issue::InvalidResponse));
        }
        let mut bytes = Vec::new();
        response
            .take(MAX_BODY + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Failure::new(Issue::Transient))?;
        if bytes.len() as u64 > MAX_BODY {
            return Err(Failure::new(Issue::InvalidResponse));
        }
        Ok((headers, bytes))
    }
}

#[derive(Debug)]
struct Failure {
    issue: Issue,
    retry_after: Option<Duration>,
}

impl Failure {
    fn new(issue: Issue) -> Self {
        Self {
            issue,
            retry_after: None,
        }
    }
}

fn status_issue(status: StatusCode, authenticate: bool) -> Issue {
    match status {
        StatusCode::UNAUTHORIZED if authenticate => Issue::Credentials,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Issue::Restricted,
        StatusCode::NOT_FOUND => Issue::Unavailable,
        StatusCode::TOO_MANY_REQUESTS => Issue::RateLimited,
        _ if status.is_redirection() => Issue::Redirect,
        _ if status.is_server_error() => Issue::Transient,
        _ => Issue::InvalidResponse,
    }
}

fn retry_after(headers: &HeaderMap, now: DateTime<Utc>) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    raw.parse::<u64>()
        .map(Duration::from_secs)
        .ok()
        .or_else(|| {
            let when = DateTime::parse_from_rfc2822(raw).ok()?.with_timezone(&Utc);
            Some((when - now).to_std().unwrap_or_default())
        })
}

fn retry<T>(
    mut attempt: impl FnMut() -> Result<T, Failure>,
    mut pause: impl FnMut(Duration),
) -> Result<T, Issue> {
    for attempt_number in 1..=MAX_ATTEMPTS {
        let failure = match attempt() {
            Ok(result) => return Ok(result),
            Err(failure) => failure,
        };
        if attempt_number == MAX_ATTEMPTS
            || !matches!(failure.issue, Issue::RateLimited | Issue::Transient)
        {
            return Err(failure.issue);
        }
        let delay = failure
            .retry_after
            .unwrap_or_else(|| Duration::from_millis(500 * (1 << (attempt_number - 1))));
        if delay > MAX_RETRY_DELAY {
            return Err(failure.issue);
        }
        pause(delay);
    }
    unreachable!("at least one HTTP attempt is always made")
}

fn next_link(headers: &HeaderMap) -> Result<Option<String>, Issue> {
    let mut next = None;
    for header in headers.get_all(LINK) {
        let mut remaining = header.to_str().map_err(|_| Issue::InvalidResponse)?.trim();
        while !remaining.is_empty() {
            let (url, parameters) = remaining
                .strip_prefix('<')
                .and_then(|value| value.split_once('>'))
                .ok_or(Issue::InvalidResponse)?;
            let mut quoted = false;
            let mut escaped = false;
            let separator = parameters.char_indices().find_map(|(index, ch)| {
                if escaped {
                    escaped = false;
                } else if quoted && ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    quoted = !quoted;
                } else if !quoted && ch == ',' {
                    return Some(index);
                }
                None
            });
            if quoted {
                return Err(Issue::InvalidResponse);
            }
            let (params, tail) = separator.map_or((parameters, ""), |index| {
                (&parameters[..index], &parameters[index + 1..])
            });
            let params = params.trim();
            if !params.is_empty() && !params.starts_with(';') {
                return Err(Issue::InvalidResponse);
            }
            let follows = params
                .split(';')
                .filter_map(|piece| piece.trim().split_once('='))
                .any(|(key, value)| {
                    key.trim().eq_ignore_ascii_case("rel")
                        && value
                            .trim()
                            .trim_matches('"')
                            .split_whitespace()
                            .any(|word| word.eq_ignore_ascii_case("next"))
                });
            if follows && (url.is_empty() || next.replace(url.to_owned()).is_some()) {
                return Err(Issue::InvalidResponse);
            }
            remaining = tail.trim();
        }
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_is_bounded_and_does_not_repeat_access_failures() {
        let mut count = 0;
        let mut delays = Vec::new();
        let result = retry(
            || {
                count += 1;
                let status = if count == 1 {
                    StatusCode::TOO_MANY_REQUESTS
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                };
                Err::<(), _>(Failure::new(status_issue(status, false)))
            },
            |delay| delays.push(delay),
        );
        assert_eq!(result, Err(Issue::Transient));
        assert_eq!(count, 3);
        assert_eq!(delays, [Duration::from_millis(500), Duration::from_secs(1)]);
        assert_eq!(
            retry(
                || Err::<(), _>(Failure::new(Issue::Credentials)),
                |_| panic!("no credential retry")
            ),
            Err(Issue::Credentials)
        );
        assert_eq!(
            retry(
                || Err::<(), _>(Failure {
                    issue: Issue::RateLimited,
                    retry_after: Some(Duration::from_secs(20))
                }),
                |_| panic!("do not shorten Retry-After")
            ),
            Err(Issue::RateLimited)
        );
    }

    #[test]
    fn pagination_cannot_leave_the_original_https_endpoint() {
        let origin = Origin::parse("https://canvas.example").unwrap();
        let path = "/api/v1/courses/5/assignments";
        let mut headers = HeaderMap::new();
        headers.append(
            LINK,
            HeaderValue::from_static(
                "<https://canvas.example/api/v1/courses/5/assignments?page=2,tail>; rel=\"next\"",
            ),
        );
        let next = next_link(&headers).unwrap().unwrap();
        assert!(origin.permits(&Url::parse(&next).unwrap(), path));
        for link in [
            "http://canvas.example/api/v1/courses/5/assignments",
            "https://other.example/api/v1/courses/5/assignments",
            "https://canvas.example:444/api/v1/courses/5/assignments",
            "https://canvas.example/api/v1/courses/6/assignments",
            "https://canvas.example/api/v1/courses/5/assignments?%61s_user_id=9",
        ] {
            assert!(!origin.permits(&Url::parse(link).unwrap(), path));
        }
        assert_eq!(status_issue(StatusCode::FOUND, false), Issue::Redirect);
        assert_eq!(
            status_issue(StatusCode::UNAUTHORIZED, true),
            Issue::Credentials
        );
        assert_eq!(
            status_issue(StatusCode::FORBIDDEN, false),
            Issue::Restricted
        );
    }
}
