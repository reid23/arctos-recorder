//! Client for the parts of the Arctos API the recorder uses.
//!
//! The server is <https://events.californiajugger.org> unless `ARCTOS_URL` is
//! set. For servers behind Cloudflare Access, set
//! `ARCTOS_CF_ACCESS_CLIENT_ID` and `ARCTOS_CF_ACCESS_CLIENT_SECRET` to a
//! service token.

mod auth;

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use protocol::{Span, Timestamp};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::{Client, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};

pub use auth::{REDIRECT_PATH, TokenSource, Tokens, User};

const DEFAULT_URL: &str = "https://events.californiajugger.org";
/// Probes of Arctos's server time per clock measurement, as its own clients
/// make.
const CLOCK_PROBES: usize = 5;
/// Arctos rejects upload chunks larger than 16 MiB.
const CHUNK_BYTES: usize = 8 << 20;
/// Upload chunks sent at once. Arctos spends seconds on each chunk, so one
/// at a time leaves the connection mostly idle; each one in flight also
/// holds one of Arctos's few workers.
const CHUNKS_IN_FLIGHT: usize = 4;

/// Bytes exchanged with Arctos since this client was created.
#[derive(Default)]
pub struct Traffic {
    sent: AtomicU64,
    received: AtomicU64,
}

impl Traffic {
    pub fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }

    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    fn add_sent(&self, bytes: u64) {
        self.sent.fetch_add(bytes, Ordering::Relaxed);
    }

    fn add_received(&self, bytes: u64) {
        self.received.fetch_add(bytes, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct Arctos {
    url: String,
    http: Client,
    headers: HeaderMap,
    traffic: Arc<Traffic>,
}

impl Arctos {
    pub fn from_env() -> Result<Self> {
        let var = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
        let url = var("ARCTOS_URL").unwrap_or_else(|| DEFAULT_URL.into());
        let mut headers = HeaderMap::new();
        for (header, name) in [
            ("CF-Access-Client-Id", "ARCTOS_CF_ACCESS_CLIENT_ID"),
            ("CF-Access-Client-Secret", "ARCTOS_CF_ACCESS_CLIENT_SECRET"),
        ] {
            if let Some(value) = var(name) {
                headers.insert(header, HeaderValue::from_str(&value).context(name)?);
            }
        }
        let http = Client::builder()
            .default_headers(headers.clone())
            .connect_timeout(Duration::from_secs(5))
            .build()?;
        Ok(Arctos {
            url: url.trim_end_matches('/').to_owned(),
            http,
            headers,
            traffic: Arc::default(),
        })
    }

    /// Bytes exchanged with Arctos since this client was created.
    pub fn traffic(&self) -> &Traffic {
        &self.traffic
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Headers every request to Arctos needs, for clients other than this
    /// one (e.g. a browser rendering the scoreboard).
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// Lists the tournament's fields. Unpublished tournaments are only
    /// visible to their organizers.
    pub async fn fields(&self, tournament: &str, token: &dyn TokenSource) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Fields {
            fields: Vec<Field>,
        }
        #[derive(Deserialize)]
        struct Field {
            name: String,
        }
        let fields: Fields = self
            .get(
                &format!("/tournaments/{}/fields", encode(tournament)),
                token,
            )
            .await?;
        Ok(fields.fields.into_iter().map(|f| f.name).collect())
    }

    /// The match in progress on a field, if any, in Arctos's time (see
    /// [`Arctos::clock_offset`]).
    pub async fn scoreboard(
        &self,
        tournament: &str,
        field: &str,
        token: &dyn TokenSource,
    ) -> Result<Option<Scoreboard>> {
        #[derive(Deserialize)]
        struct Response {
            r#match: Option<Scoreboard>,
        }
        let path = format!(
            "/tournaments/{}/fields/{}/scoreboard",
            encode(tournament),
            encode(field)
        );
        let response: Response = self.get(&path, token).await?;
        Ok(response.r#match)
    }

    /// One match's stored status and points. `status` is the lifecycle the
    /// API reports, which for a static break follows the clock rather than a
    /// referee ending the match.
    pub async fn match_progress(
        &self,
        tournament: &str,
        match_id: &str,
        token: &dyn TokenSource,
    ) -> Result<MatchProgress> {
        #[derive(Deserialize)]
        struct Response {
            r#match: MatchProgress,
        }
        let path = format!("/tournaments/{}/matches/{}", encode(tournament), encode(match_id));
        let response: Response = self.get(&path, token).await?;
        Ok(response.r#match)
    }

    /// Rendered scoreboard overlay images for every state of a match, each
    /// `size` pixels with transparency, in the order they took effect.
    pub async fn scoreboard_overlay(
        &self,
        tournament: &str,
        match_id: &str,
        (width, height): (u32, u32),
    ) -> Result<Vec<OverlayFrame>> {
        #[derive(Deserialize)]
        struct Response {
            frames: Vec<Frame>,
        }
        #[derive(Deserialize)]
        struct Frame {
            effective_at: DateTime<Utc>,
            png: String,
        }
        let url = format!(
            "{}/_api/tournaments/{}/matches/{}/scoreboard-overlay",
            self.url,
            encode(tournament),
            encode(match_id)
        );
        let response = self
            .http
            .get(url)
            .query(&[("width", width), ("height", height)])
            .send()
            .await?;
        let response: Response = self.json_response(response).await?;
        response
            .frames
            .into_iter()
            .map(|frame| {
                Ok(OverlayFrame {
                    effective_at: frame.effective_at,
                    png: STANDARD.decode(frame.png)?.into(),
                })
            })
            .collect()
    }

    /// Fetches any page of the Arctos web app, e.g. to show the scoreboard
    /// overlay without needing the Cloudflare credentials in the browser.
    pub async fn page(&self, path_and_query: &str) -> Result<Page> {
        let response = self
            .http
            .get(format!("{}{path_and_query}", self.url))
            .send()
            .await?;
        let status = response.status();
        let content_type = response.headers().get(CONTENT_TYPE).cloned();
        let body = response.bytes().await?;
        self.traffic.add_received(body.len() as u64);
        Ok(Page {
            status,
            content_type,
            body,
        })
    }

    /// Uploads footage of a match, reporting progress in `[0, 1]`. The user
    /// must organize the tournament.
    pub async fn upload_footage(
        &self,
        token: &dyn TokenSource,
        footage: &Footage<'_>,
        mut progress: impl FnMut(f32),
    ) -> Result<()> {
        #[derive(Deserialize)]
        struct Upload {
            upload_id: String,
        }
        let Footage {
            tournament,
            match_id,
            camera,
            video,
            anchors,
        } = footage;
        let uploads = format!(
            "{}/api/v1/tournaments/{}/matches/{}/footage/uploads",
            self.url,
            encode(tournament),
            encode(match_id)
        );
        let size = tokio::fs::metadata(video).await?.len() as usize;
        let total_chunks = size.div_ceil(CHUNK_BYTES);

        let request = self.http.post(&uploads).json(&json!({
            "camera_name": camera,
            "filename": "panorama.mp4",
            "content_type": "video/mp4",
            "total_chunks": total_chunks,
            "anchors": anchors,
        }));
        let upload: Upload = self.send(request, token).await?;
        let upload = format!("{uploads}/{}", encode(&upload.upload_id));

        let upload = &upload;
        let mut sent = futures_util::stream::iter(0..total_chunks)
            .map(|index| async move {
                let mut file = tokio::fs::File::open(video).await?;
                file.seek(SeekFrom::Start((index * CHUNK_BYTES) as u64))
                    .await?;
                let mut chunk = Vec::with_capacity(CHUNK_BYTES);
                file.take(CHUNK_BYTES as u64).read_to_end(&mut chunk).await?;
                let request = self
                    .http
                    .put(format!("{upload}/chunks/{index}"))
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .body(chunk);
                self.send::<serde_json::Value>(request, token).await
            })
            .buffer_unordered(CHUNKS_IN_FLIGHT);
        let mut chunks_sent = 0;
        while let Some(result) = sent.next().await {
            result?;
            chunks_sent += 1;
            progress(chunks_sent as f32 / total_chunks as f32);
        }

        let request = self.http.post(format!("{upload}/complete"));
        self.send::<serde_json::Value>(request, token).await?;
        Ok(())
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        token: &dyn TokenSource,
    ) -> Result<T> {
        let token = token.access_token().await?;
        let response = self
            .http
            .get(format!("{}/api/v1{path}", self.url))
            .bearer_auth(token)
            .timeout(Duration::from_secs(5))
            .send()
            .await?;
        self.json_response(response).await
    }

    /// How far Arctos's clock is ahead of this computer's, measured as
    /// Arctos's own clients do: [`CLOCK_PROBES`] probes of its server time,
    /// keeping the one with the shortest round trip, whose midpoint is
    /// taken as when the server read its clock.
    pub async fn clock_offset(&self) -> Result<ClockOffset> {
        #[derive(Deserialize)]
        struct Response {
            /// Unix seconds.
            server_time: f64,
        }
        let mut best: Option<ClockOffset> = None;
        for _ in 0..CLOCK_PROBES {
            let sent = Utc::now();
            let response = self
                .http
                .get(format!("{}/_api/server-time", self.url))
                .timeout(Duration::from_secs(5))
                .send()
                .await?;
            let received = Utc::now();
            let response: Response = self.json_response(response).await?;
            let probe = ClockOffset::from_probe(sent, received, response.server_time);
            if best.is_none_or(|best| probe.round_trip < best.round_trip) {
                best = Some(probe);
            }
        }
        best.context("no clock probes")
    }

    async fn send<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        token: &dyn TokenSource,
    ) -> Result<T> {
        let token = token.access_token().await?;
        let request = request.bearer_auth(token).build()?;
        if let Some(body) = request.body().and_then(|body| body.as_bytes()) {
            self.traffic.add_sent(body.len() as u64);
        }
        self.json_response(self.http.execute(request).await?).await
    }

    async fn json_response<T: serde::de::DeserializeOwned>(&self, response: Response) -> Result<T> {
        let status = response.status();
        let bytes = response.bytes().await?;
        self.traffic.add_received(bytes.len() as u64);
        if !status.is_success() {
            bail!("Arctos returned {status}: {}", String::from_utf8_lossy(&bytes));
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
}

fn encode(segment: &str) -> percent_encoding::PercentEncode<'_> {
    utf8_percent_encode(segment, NON_ALPHANUMERIC)
}

/// Path (and query) of a field's scoreboard overlay page.
pub fn scoreboard_path(tournament: &str, field: &str) -> String {
    // The page decodes `%20` but not `+` in the query.
    format!("/{}/scoreboard?field={}", encode(tournament), encode(field))
}

pub struct Page {
    pub status: StatusCode,
    pub content_type: Option<HeaderValue>,
    pub body: Bytes,
}

/// Arctos's clock minus this computer's, from one probe of its server time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockOffset {
    pub micros: i64,
    /// Of the probe: the offset is right to within half of it.
    pub round_trip: Duration,
}

impl ClockOffset {
    fn from_probe(sent: DateTime<Utc>, received: DateTime<Utc>, server_time_secs: f64) -> ClockOffset {
        let round_trip = (received - sent).to_std().unwrap_or_default();
        let midpoint = sent.timestamp_micros() + (received.timestamp_micros() - sent.timestamp_micros()) / 2;
        ClockOffset {
            micros: (server_time_secs * 1e6).round() as i64 - midpoint,
            round_trip,
        }
    }

    /// This computer's time at `arctos`, a moment on Arctos's clock.
    pub fn local(&self, arctos: Timestamp) -> Timestamp {
        Timestamp(arctos.0 - self.micros)
    }

    /// Arctos's time at `local`, a moment on this computer's clock.
    pub fn arctos(&self, local: Timestamp) -> Timestamp {
        Timestamp(local.0 + self.micros)
    }
}

/// Status and points of one match, as [`Arctos::match_progress`] reads them.
#[derive(Clone, Debug, Deserialize)]
pub struct MatchProgress {
    pub status: String,
    pub schedule_type: String,
    pub points: Vec<ScoreboardPoint>,
}

/// The match in progress on a field.
#[derive(Clone, Debug, Deserialize)]
pub struct Scoreboard {
    pub id: String,
    pub team1: Team,
    pub team2: Team,
    pub points: Vec<ScoreboardPoint>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Team {
    pub name: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ScoreboardPoint {
    pub stamp: DateTime<Utc>,
    pub end_stamp: Option<DateTime<Utc>>,
}

impl ScoreboardPoint {
    pub fn span(&self) -> Span {
        Span {
            start: timestamp(self.stamp),
            end: self.end_stamp.map(timestamp),
        }
    }
}

impl Scoreboard {
    pub fn title(&self) -> String {
        let name = |team: &Team| team.name.clone().unwrap_or_else(|| "?".into());
        format!("{} vs {}", name(&self.team1), name(&self.team2))
    }
}

/// One state of a match's scoreboard overlay.
#[derive(Clone, Debug)]
pub struct OverlayFrame {
    pub effective_at: DateTime<Utc>,
    pub png: Bytes,
}

pub fn timestamp(time: DateTime<Utc>) -> Timestamp {
    Timestamp(time.timestamp_micros())
}

pub fn datetime(timestamp: Timestamp) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(timestamp.0).expect("timestamp in range")
}

/// Maps a moment of the match to a position in the uploaded video.
#[derive(Clone, Debug, Serialize)]
pub struct Anchor {
    pub world_time: DateTime<Utc>,
    /// Seconds from the start of the video.
    pub video_offset: f64,
}

/// A stitched video of one camera's view of a match.
pub struct Footage<'a> {
    pub tournament: &'a str,
    pub match_id: &'a str,
    pub camera: &'a str,
    pub video: &'a Path,
    /// Where segments start, so Arctos can line the video up with the points.
    pub anchors: &'a [Anchor],
}


#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "needs Arctos"]
    async fn measures_arctos_clock() {
        let clock = Arctos::from_env().unwrap().clock_offset().await.unwrap();
        println!("offset {} µs, round trip {:?}", clock.micros, clock.round_trip);
        assert!(clock.round_trip < Duration::from_secs(5));
        assert!(clock.micros.abs() < 60_000_000);
    }

    #[test]
    fn a_probe_takes_the_server_time_at_the_midpoint_of_its_round_trip() {
        let sent = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let received = sent + chrono::Duration::milliseconds(300);
        let offset = ClockOffset::from_probe(sent, received, 1_700_000_005.15);
        assert_eq!(offset.micros, 5_000_000);
        assert_eq!(offset.round_trip, Duration::from_millis(300));
        assert_eq!(offset.local(Timestamp(10_000_000)), Timestamp(5_000_000));
        assert_eq!(offset.arctos(Timestamp(5_000_000)), Timestamp(10_000_000));
    }

    #[tokio::test]
    async fn footage_goes_up_a_few_chunks_at_a_time_and_completes_once_all_arrive() {
        use std::collections::BTreeMap;
        use std::sync::Mutex;

        use axum::Router;
        use axum::extract::{Path as UrlPath, State};
        use axum::routing::{post, put};

        #[derive(Default)]
        struct Received {
            chunks: Mutex<BTreeMap<usize, Bytes>>,
            in_flight: AtomicU64,
            most_in_flight: AtomicU64,
            /// The chunks there were when the upload was completed.
            completed_with: Mutex<Option<usize>>,
        }
        type Shared = State<Arc<Received>>;
        async fn begin() -> axum::Json<serde_json::Value> {
            axum::Json(json!({ "upload_id": "upload" }))
        }
        async fn chunk(
            State(received): Shared,
            UrlPath(index): UrlPath<usize>,
            body: Bytes,
        ) -> axum::Json<serde_json::Value> {
            let in_flight = received.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            received.most_in_flight.fetch_max(in_flight, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            received.chunks.lock().unwrap().insert(index, body);
            received.in_flight.fetch_sub(1, Ordering::SeqCst);
            axum::Json(json!({ "received": index }))
        }
        async fn complete(State(received): Shared) -> axum::Json<serde_json::Value> {
            let chunks = received.chunks.lock().unwrap().len();
            *received.completed_with.lock().unwrap() = Some(chunks);
            axum::Json(json!({ "camera_uuid": "camera" }))
        }
        let uploads = "/api/v1/tournaments/t/matches/m/footage/uploads";
        let received = Arc::new(Received::default());
        let app = Router::new()
            .route(uploads, post(begin))
            .route(&format!("{uploads}/upload/chunks/{{index}}"), put(chunk))
            .route(&format!("{uploads}/upload/complete"), post(complete))
            .layer(axum::extract::DefaultBodyLimit::max(CHUNK_BYTES))
            .with_state(received.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let total_chunks = CHUNKS_IN_FLIGHT + 2;
        let contents: Vec<u8> = (0..(total_chunks - 1) * CHUNK_BYTES + 1)
            .map(|byte| (byte % 251) as u8)
            .collect();
        let video = std::env::temp_dir().join(format!("arctos-upload-test-{}", std::process::id()));
        std::fs::write(&video, &contents).unwrap();
        let arctos = Arctos {
            url,
            http: Client::new(),
            headers: HeaderMap::new(),
            traffic: Arc::default(),
        };
        let footage = Footage {
            tournament: "t",
            match_id: "m",
            camera: "ar-1",
            video: &video,
            anchors: &[],
        };
        let mut progress = Vec::new();
        let uploaded = arctos
            .upload_footage(&"token".to_owned(), &footage, |portion| progress.push(portion))
            .await;
        std::fs::remove_file(&video).unwrap();
        uploaded.unwrap();

        let chunks = received.chunks.lock().unwrap();
        assert_eq!(chunks.keys().copied().collect::<Vec<_>>(), (0..total_chunks).collect::<Vec<_>>());
        assert_eq!(chunks.values().flatten().copied().collect::<Vec<_>>(), contents);
        assert_eq!(*received.completed_with.lock().unwrap(), Some(total_chunks));
        assert_eq!(received.most_in_flight.load(Ordering::SeqCst), CHUNKS_IN_FLIGHT as u64);
        assert_eq!(progress.len(), total_chunks);
        assert!(progress.is_sorted());
        assert_eq!(progress.last(), Some(&1.0));
    }

    #[test]
    fn scoreboard_path_encodes_spaces_as_percent_20() {
        assert_eq!(
            scoreboard_path("fow26", "Field 1"),
            "/fow26/scoreboard?field=Field%201"
        );
    }
}
