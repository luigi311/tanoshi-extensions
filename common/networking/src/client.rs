use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use log::debug;
use serde::de::DeserializeOwned;
use std::{sync::Arc, time::Duration};
use ureq::ResponseExt;

use crate::{
    image::{
        ImageWrapperPolicy, build_image_get_with_referer, bytes_fetch_impl, parse_image_response,
    },
    init_plugin_logging,
    operation::Operation,
    ratelimit::RateLimiter,
};

pub(crate) type Agent = ureq::Agent;
pub(crate) type HttpResponse = ureq::http::Response<ureq::Body>;

const MAX_IMAGE_SERVER_RETRIES: u8 = 3;
const IMAGE_RETRY_DELAY: Duration = Duration::from_millis(500);

/// A fetched text document and its final URL after redirects.
/// Resolve relative links against `final_url`, not the original request URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedDocument {
    pub final_url: String,
    pub body: String,
}

#[derive(Clone)]
pub struct RateLimitedAgent {
    inner: Agent,
    limiter: Option<Arc<RateLimiter>>,
    configuration_error: Option<&'static str>,
}

impl RateLimitedAgent {
    fn new(inner: Agent, requests_per_second: Option<f64>) -> Self {
        init_plugin_logging();
        debug!(
            "Net RateLimitedAgent setup with {:?} RPS",
            requests_per_second
        );
        let (limiter, configuration_error) =
            match requests_per_second.map(RateLimiter::new).transpose() {
                Ok(limiter) => (limiter.map(Arc::new), None),
                Err(error) => (None, Some(error)),
            };
        Self {
            inner,
            limiter,
            configuration_error,
        }
    }

    fn execute(
        &self,
        url: &str,
        operation: &Operation,
        mut image_retries: Option<&mut u8>,
        request: impl Fn() -> ureq::RequestBuilder<ureq::typestate::WithoutBody>,
    ) -> Result<HttpResponse> {
        if let Some(error) = self.configuration_error {
            log::error!("RateLimitedAgent: {error}");
            return Err(anyhow!(error));
        }
        loop {
            operation.before_attempt()?;
            debug!("GET {}", url);
            let response = request()
                .config()
                .http_status_as_error(false)
                .timeout_global(Some(operation.request_timeout()?))
                .build()
                .call()
                .with_context(|| format!("GET {url} failed"))?;
            let status = response.status().as_u16();
            if status == 429 {
                let delay = crate::backoff::retry_after(response.headers());
                drop(response);
                operation.backoff(delay)?;
                continue;
            }
            if status >= 400 {
                let error = anyhow::Error::new(ureq::Error::StatusCode(status)).context(format!(
                    "GET {url} returned HTTP {status} (final URL {})",
                    response.get_uri()
                ));
                if matches!(status, 500 | 502 | 503 | 504)
                    && let Some(retries) = image_retries.as_deref_mut()
                {
                    if *retries == MAX_IMAGE_SERVER_RETRIES {
                        return Err(error.context(format!(
                            "image request exhausted {MAX_IMAGE_SERVER_RETRIES} server-error retries"
                        )));
                    }
                    let mut delay = IMAGE_RETRY_DELAY * (1_u32 << *retries);
                    if response.headers().contains_key("retry-after") {
                        delay = delay.max(crate::backoff::retry_after(response.headers()));
                    }
                    drop(response);
                    *retries += 1;
                    log::warn!(
                        "GET {url} returned HTTP {status}; image retry {}/{MAX_IMAGE_SERVER_RETRIES} in {delay:?}",
                        *retries
                    );
                    operation.sleep(delay).map_err(|wait_error| {
                        error.context(format!("cannot retry image: {wait_error:#}"))
                    })?;
                    continue;
                }
                return Err(error);
            }
            return Ok(response);
        }
    }

    /// Perform a throttled GET and read the response body as text.
    pub fn fetch_text(&self, url: &str) -> Result<String> {
        self.fetch_document(url).map(|document| document.body)
    }

    /// Perform a throttled GET, retaining the final response URL and text body.
    pub fn fetch_document(&self, url: &str) -> Result<FetchedDocument> {
        let operation = Operation::new(self.limiter.clone());
        let mut response = self.execute(url, &operation, None, || self.inner.get(url))?;
        let final_url = response.get_uri().to_string();
        let body = response.body_mut().read_to_string()?;
        operation.remaining()?;
        Ok(FetchedDocument { final_url, body })
    }

    /// Perform a throttled GET and decode a JSON response with ureq's body limits.
    pub fn fetch_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let operation = Operation::new(self.limiter.clone());
        let mut response = self.execute(url, &operation, None, || self.inner.get(url))?;
        let body = response.body_mut().read_json()?;
        operation.remaining()?;
        Ok(body)
    }

    pub fn fetch_bytes(&self, url: &str, referer: Option<&str>) -> Result<Bytes> {
        self.fetch_bytes_with_wrapper_policy(url, referer, ImageWrapperPolicy::Reject)
    }

    /// Fetch an image with explicit source-specific HTML wrapper handling.
    pub fn fetch_bytes_with_wrapper_policy(
        &self,
        url: &str,
        referer: Option<&str>,
        wrappers: ImageWrapperPolicy,
    ) -> Result<Bytes> {
        let operation = Operation::new(self.limiter.clone());
        // One retry allowance for the entire image fetch, including wrapper hops.
        let mut image_retries = 0;
        let mut getter = |url: &str| {
            let response = self.execute(url, &operation, Some(&mut image_retries), || {
                build_image_get_with_referer(url, self.inner.get(url), referer)
            })?;
            parse_image_response(response, url, wrappers)
        };
        let bytes = bytes_fetch_impl(&mut getter, url)
            .with_context(|| format!("failed to fetch image {url}"))?;
        operation.remaining()?;
        Ok(bytes)
    }
}

pub(crate) fn build_ureq_agent(user_agent: Option<&str>) -> Agent {
    let mut cfg = Agent::config_builder().max_redirects(5);
    if let Some(ua) = user_agent
        && !ua.is_empty()
    {
        cfg = cfg.user_agent(ua);
    }
    cfg.build().into()
}

/// Agent for FlareClient's internal requests. Non-2xx statuses are returned
/// as responses instead of errors so challenge classification can read the
/// body of 403/503 pages; callers must check the status themselves. Plain
/// `RateLimitedAgent` users keep ureq's status-as-error default via
/// `build_ureq_agent` so HTTP failures surface as errors, not parseable
/// bodies.
pub(crate) fn build_lenient_ureq_agent(user_agent: Option<&str>) -> Agent {
    let mut cfg = Agent::config_builder()
        .max_redirects(5)
        .http_status_as_error(false);
    if let Some(ua) = user_agent
        && !ua.is_empty()
    {
        cfg = cfg.user_agent(ua);
    }
    cfg.build().into()
}

pub fn build_rate_limited_ureq_agent(
    user_agent: Option<&str>,
    requests_per_second: Option<f64>,
) -> RateLimitedAgent {
    let agent = build_ureq_agent(user_agent);
    RateLimitedAgent::new(agent, requests_per_second)
}

#[cfg(test)]
mod test {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread::JoinHandle,
        time::Instant,
    };

    fn image_server(
        steps: &[(&'static str, u16, &'static str, &'static str)],
    ) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/image", listener.local_addr().unwrap());
        let steps = steps.to_vec();
        let server = std::thread::spawn(move || {
            for (path, status, headers, body) in steps {
                let deadline = Instant::now() + Duration::from_secs(10);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "missing request for {path}");
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    request.push_str(&line);
                }
                assert!(request.starts_with(&format!("GET {path} HTTP/1.1\r\n")));
                let request = request.to_ascii_lowercase();
                assert!(request.contains("referer: https://source.example/\r\n"));
                assert!(request.contains("accept: image/avif,image/webp"));
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status} Test\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ).unwrap();
            }
        });
        (url, server)
    }

    #[test]
    fn image_server_errors_recover_without_spending_the_rate_limit_retry() {
        let (url, server) = image_server(&[
            ("/image", 429, "Retry-After: 0\r\n", "slow down"),
            ("/image", 500, "", "server error"),
            ("/image", 502, "", "bad gateway"),
            ("/image", 504, "", "gateway timeout"),
            ("/image", 200, "Content-Type: image/gif\r\n", "GIF89a"),
        ]);
        let client = build_rate_limited_ureq_agent(None, None);
        let result = client.fetch_bytes(&url, Some("https://source.example/"));
        server.join().unwrap();
        assert_eq!(result.unwrap().as_ref(), b"GIF89a");
    }

    #[test]
    fn image_server_errors_stop_after_three_retries_and_keep_http_details() {
        let (url, server) = image_server(&[("/image", 503, "", "unavailable"); 4]);
        let client = build_rate_limited_ureq_agent(None, None);
        let result = client.fetch_bytes(&url, Some("https://source.example/"));
        server.join().unwrap();
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains("exhausted 3 server-error retries"),
            "{error}"
        );
        assert!(error.contains("HTTP 503"), "{error}");
        assert!(error.contains(&url), "{error}");
    }

    #[test]
    fn image_retries_share_the_allowance_across_wrapper_hops() {
        let (url, server) = image_server(&[
            ("/image", 500, "", "server error"),
            ("/image", 500, "", "server error"),
            (
                "/image",
                200,
                "Content-Type: text/html\r\n",
                "<img src='/next'>",
            ),
            ("/next", 500, "", "server error"),
            ("/next", 500, "", "server error"),
        ]);
        let client = build_rate_limited_ureq_agent(None, None);
        let result = client.fetch_bytes_with_wrapper_policy(
            &url,
            Some("https://source.example/"),
            ImageWrapperPolicy::FirstImage,
        );
        server.join().unwrap();
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains("exhausted 3 server-error retries"),
            "{error}"
        );
        assert!(error.contains("/next returned HTTP 500"), "{error}");
    }

    #[test]
    fn image_server_retry_after_cannot_exceed_the_operation_budget() {
        let (url, server) = image_server(&[("/image", 503, "Retry-After: 240\r\n", "unavailable")]);
        let client = build_rate_limited_ureq_agent(None, None);
        let result = client.fetch_bytes(&url, Some("https://source.example/"));
        server.join().unwrap();
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains("remaining network operation deadline"),
            "{error}"
        );
        assert!(error.contains("HTTP 503"), "{error}");
    }

    #[test]
    fn other_image_http_errors_are_returned_without_retries() {
        for status in [401, 403, 404, 501] {
            let (url, server) = image_server(&[("/image", status, "", "failed")]);
            let client = build_rate_limited_ureq_agent(None, None);
            let result = client.fetch_bytes(&url, Some("https://source.example/"));
            server.join().unwrap();
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains(&format!("HTTP {status}")), "{error}");
        }
    }

    #[test]
    fn test_rate_limited_agent_creation() {
        let agent = build_rate_limited_ureq_agent(Some("TestUA"), Some(5.0));
        // Should have a limiter
        assert!(agent.limiter.is_some());
    }
    #[test]
    fn test_rate_limited_agent_no_limit() {
        let agent = build_rate_limited_ureq_agent(None, None);
        assert!(agent.limiter.is_none());
    }
}
