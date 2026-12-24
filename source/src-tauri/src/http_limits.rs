//! Streaming response-body reader with a hard byte cap.

use std::fmt;

use reqwest::Response;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CappedBodyError {
    TooLarge { limit: usize },
    Read(String),
    NotUtf8(String),
}

impl fmt::Display for CappedBodyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { limit } => {
                write!(formatter, "response body exceeded the {limit}-byte limit")
            }
            Self::Read(detail) => write!(formatter, "response body read failed: {detail}"),
            Self::NotUtf8(detail) => {
                write!(formatter, "response body was not valid UTF-8: {detail}")
            }
        }
    }
}

impl std::error::Error for CappedBodyError {}

/// Read a response body chunk-by-chunk, refusing anything larger than `limit`
/// whether or not the server declared a Content-Length.
pub(crate) async fn read_response_bytes(
    response: &mut Response,
    limit: usize,
) -> Result<Vec<u8>, CappedBodyError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(CappedBodyError::TooLarge { limit });
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| CappedBodyError::Read(error.to_string()))?
    {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(CappedBodyError::TooLarge { limit });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(crate) async fn read_response_text(
    response: &mut Response,
    limit: usize,
) -> Result<String, CappedBodyError> {
    let bytes = read_response_bytes(response, limit).await?;
    String::from_utf8(bytes).map_err(|error| CappedBodyError::NotUtf8(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{CappedBodyError, read_response_bytes, read_response_text};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn spawn_fixed_response(status: &str, body: &'static [u8], declare_length: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let headers = if declare_length {
            format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
        } else {
            format!("HTTP/1.1 {status}\r\nConnection: close\r\n\r\n")
        };
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(headers.as_bytes());
            let _ = stream.write_all(body);
            let _ = stream.flush();
        });
        format!("http://{address}/body")
    }

    #[tokio::test]
    async fn bounded_reader_accepts_bodies_at_or_below_the_limit() {
        let client = reqwest::Client::new();
        let url = spawn_fixed_response("200 OK", b"{\"ok\":true}", true);
        let mut response = client.get(url).send().await.unwrap();
        let bytes = read_response_bytes(&mut response, 64).await.unwrap();
        assert_eq!(bytes, b"{\"ok\":true}");

        let url = spawn_fixed_response("200 OK", b"hello", true);
        let mut response = client.get(url).send().await.unwrap();
        let text = read_response_text(&mut response, 5).await.unwrap();
        assert_eq!(text, "hello");
    }

    #[tokio::test]
    async fn bounded_reader_rejects_declared_and_streamed_oversized_bodies() {
        let client = reqwest::Client::new();
        let body = vec![b'x'; 1024].leak();
        let url = spawn_fixed_response("200 OK", body, true);
        let mut response = client.get(url).send().await.unwrap();
        assert_eq!(
            read_response_bytes(&mut response, 16).await,
            Err(CappedBodyError::TooLarge { limit: 16 })
        );

        let url = spawn_fixed_response("200 OK", body, false);
        let mut response = client.get(url).send().await.unwrap();
        assert_eq!(
            read_response_bytes(&mut response, 16).await,
            Err(CappedBodyError::TooLarge { limit: 16 })
        );

        let url = spawn_fixed_response("200 OK", b"\xff\xfe", true);
        let mut response = client.get(url).send().await.unwrap();
        assert!(matches!(
            read_response_text(&mut response, 16).await,
            Err(CappedBodyError::NotUtf8(_))
        ));
    }
}
