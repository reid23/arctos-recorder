//! Client for the cloud stitching server (see [`stitching::cloud`]).

use std::io::SeekFrom;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use futures_util::StreamExt;
use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue};
use reqwest::{Body, Client, RequestBuilder, StatusCode};
use stitching::cloud::{self, FileChunk, JobRequest, JobState};
use stitching::recording::RecordingKey;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::io::ReaderStream;

use crate::network::ByteCounter;
use crate::settings::CloudSettings;

#[derive(Clone)]
pub struct Cloud {
    http: Client,
    url: String,
    authorization: String,
    traffic: Arc<ByteCounter>,
}

impl Cloud {
    pub fn new(settings: &CloudSettings, traffic: Arc<ByteCounter>) -> Self {
        Cloud {
            http: Client::new(),
            url: settings.url.trim_end_matches('/').to_owned(),
            authorization: format!("Bearer {}", settings.token),
            traffic,
        }
    }

    pub async fn put_job(&self, key: &RecordingKey, request: &JobRequest) -> Result<JobState> {
        let body = serde_json::to_vec(request)?;
        let sent = body.len() as u64;
        self.exchange(
            self.http
                .put(self.endpoint(&cloud::job(key)))
                .header(CONTENT_TYPE, "application/json")
                .body(body),
            sent,
        )
        .await
    }

    /// The job's state; `None` if the server doesn't know about it.
    pub async fn job(&self, key: &RecordingKey) -> Result<Option<JobState>> {
        let response = self
            .request(self.http.get(self.endpoint(&cloud::job(key))))
            .send()
            .await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        self.traffic.add_received(bytes.len() as u64);
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            anyhow::bail!("the cloud server returned {status}");
        }
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    pub async fn put_token(&self, key: &RecordingKey, access_token: &str) -> Result<()> {
        self.traffic.add_sent(access_token.len() as u64);
        let response = self
            .request(self.http.put(self.endpoint(&cloud::token(key))))
            .body(access_token.to_owned())
            .send()
            .await?
            .error_for_status()?;
        self.traffic.add_received(response.bytes().await?.len() as u64);
        Ok(())
    }

    /// Uploads a file of a recording in chunks, calling `sent` with the
    /// number of bytes as they go out.
    pub async fn upload_file(
        &self,
        path: &str,
        file: &Path,
        sent: impl Fn(u64) + Clone + Send + Sync + 'static,
    ) -> Result<()> {
        let size = tokio::fs::metadata(file).await?.len();
        let mut offset = 0;
        // An empty file takes a chunk too.
        loop {
            let length = cloud::CHUNK_BYTES.min(size - offset);
            let mut contents = tokio::fs::File::open(file).await?;
            contents.seek(SeekFrom::Start(offset)).await?;
            let sent = sent.clone();
            let traffic = self.traffic.clone();
            let contents =
                ReaderStream::with_capacity(contents.take(length), 1 << 20).inspect(move |data| {
                    if let Ok(data) = data {
                        let bytes = data.len() as u64;
                        sent(bytes);
                        traffic.add_sent(bytes);
                    }
                });
            let response = self
                .request(self.http.put(self.endpoint(path)))
                .query(&FileChunk { offset, size })
                .header(CONTENT_LENGTH, length)
                .body(Body::wrap_stream(contents))
                .send()
                .await?
                .error_for_status()?;
            self.traffic.add_received(response.bytes().await?.len() as u64);
            offset += length;
            if offset == size {
                return Ok(());
            }
        }
    }

    /// The WebSocket request for forwarding a camera's live previews.
    pub fn live_request(
        &self,
        camera: &str,
    ) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request> {
        let url = format!(
            "{}{}",
            self.url.replacen("http", "ws", 1),
            cloud::live(camera)
        );
        let mut request = url.into_client_request()?;
        request
            .headers_mut()
            .insert(AUTHORIZATION, HeaderValue::from_str(&self.authorization)?);
        Ok(request)
    }

    fn request(&self, request: RequestBuilder) -> RequestBuilder {
        request.header(AUTHORIZATION, &self.authorization)
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.url)
    }

    async fn exchange<T: serde::de::DeserializeOwned>(
        &self,
        request: RequestBuilder,
        sent: u64,
    ) -> Result<T> {
        self.traffic.add_sent(sent);
        let bytes = self
            .request(request)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        self.traffic.add_received(bytes.len() as u64);
        Ok(serde_json::from_slice(&bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::extract::{Query, State};
    use axum::routing::put;

    use super::*;

    type Received = Arc<Mutex<Vec<(FileChunk, u64)>>>;

    /// The chunks, with their bodies' lengths, and the bytes reported sent
    /// for uploading a `size`-byte file.
    async fn upload(size: u64) -> (Vec<(FileChunk, u64)>, u64) {
        async fn receive(
            State(received): State<Received>,
            Query(chunk): Query<FileChunk>,
            body: axum::body::Body,
        ) {
            let mut length = 0;
            let mut body = body.into_data_stream();
            while let Some(data) = body.next().await {
                length += data.unwrap().len() as u64;
            }
            received.lock().unwrap().push((chunk, length));
        }
        let received = Received::default();
        let app = Router::new()
            .route("/file", put(receive))
            .with_state(received.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let file =
            std::env::temp_dir().join(format!("bsw-upload-test-{size}-{}", std::process::id()));
        std::fs::File::create(&file).unwrap().set_len(size).unwrap();
        let cloud = Cloud::new(
            &CloudSettings {
                url,
                token: "token".into(),
            },
            Arc::default(),
        );
        let sent = Arc::new(AtomicU64::new(0));
        let count = {
            let sent = sent.clone();
            move |bytes| {
                sent.fetch_add(bytes, Ordering::Relaxed);
            }
        };
        cloud.upload_file("/file", &file, count).await.unwrap();
        std::fs::remove_file(&file).unwrap();
        let received = received.lock().unwrap().clone();
        (received, sent.load(Ordering::Relaxed))
    }

    #[tokio::test]
    async fn files_go_up_in_chunks_no_bigger_than_the_limit() {
        let chunk = |offset, size| FileChunk { offset, size };
        let limit = cloud::CHUNK_BYTES;
        assert_eq!(upload(0).await, (vec![(chunk(0, 0), 0)], 0));
        assert_eq!(upload(limit).await, (vec![(chunk(0, limit), limit)], limit));
        assert_eq!(
            upload(limit + 1).await,
            (
                vec![(chunk(0, limit + 1), limit), (chunk(limit, limit + 1), 1)],
                limit + 1
            )
        );
    }
}
