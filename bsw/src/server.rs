//! HTTP server for the cameras' API (see [`protocol::api`]) and the live
//! feeds shown in the UI and restreamed.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use arctos::timestamp;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use bytes::{Buf, Bytes, BytesMut};
use chrono::Utc;
use futures_util::{Stream, StreamExt};
use protocol::{CameraStats, Instructions, Registration, Side, Timestamp, api, rig};
use stitching::geometry::Calibration;
use tokio::sync::broadcast;
use tokio_stream::wrappers::WatchStream;

use crate::hub::Hub;
use crate::settings::RigSetup;

type ApiResult<T> = Result<T, (StatusCode, String)>;

pub async fn serve(hub: Arc<Hub>) -> Result<()> {
    let app = Router::new()
        .route(api::TIME, get(time))
        .route("/api/cameras/{camera}", put(register))
        .route("/api/cameras/{camera}/instructions", post(instructions))
        .route("/api/cameras/{camera}/stream", get(stream))
        .route("/live/{camera}/{feed}", get(live))
        .layer(DefaultBodyLimit::disable())
        .with_state(hub);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", api::PORT)).await?;
    tracing::info!("listening on port {}", api::PORT);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

async fn time() -> Json<Timestamp> {
    Json(timestamp(Utc::now()))
}

async fn register(
    State(hub): State<Arc<Hub>>,
    Path(camera): Path<String>,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    Json(registration): Json<Registration>,
) -> ApiResult<StatusCode> {
    fn usable(setup: serde_json::Value) -> Result<RigSetup> {
        let setup: RigSetup = serde_json::from_value(setup)?;
        if let Some(calibration) = &setup.calibration {
            calibration.validate()?;
        }
        Ok(setup)
    }
    check_id(&camera)?;
    let calibration: Calibration =
        serde_json::from_value(registration.calibration).map_err(bad_request)?;
    calibration.validate().map_err(bad_request)?;
    let setup = registration.setup.and_then(|setup| {
        usable(setup)
            .inspect_err(|e| tracing::warn!("ignoring the setup {camera} keeps: {e:#}"))
            .ok()
    });
    hub.register(
        &camera,
        address.ip(),
        registration.software_id,
        calibration,
        setup,
        registration.audio_devices,
    );
    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
struct InstructionsQuery {
    #[serde(default)]
    wait: bool,
}

async fn instructions(
    State(hub): State<Arc<Hub>>,
    Path(camera): Path<String>,
    Query(query): Query<InstructionsQuery>,
    Json(stats): Json<CameraStats>,
) -> ApiResult<Json<Instructions>> {
    if let Ok(bytes) = serde_json::to_vec(&stats) {
        hub.network.camera_received(&camera, bytes.len() as u64);
    }
    if query.wait {
        let deadline = tokio::time::Instant::now() + api::INSTRUCTIONS_WAIT;
        let mut changes = hub.instruction_changes();
        while !hub.has_news_for(&camera) {
            tokio::select! {
                () = changes.changed() => {}
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
    }
    let instructions = hub.instructions(&camera, &stats).map_err(internal)?;
    let Some(instructions) = instructions else {
        return Err((StatusCode::NOT_FOUND, "camera is not registered".to_owned()));
    };
    if let Ok(bytes) = serde_json::to_vec(&instructions) {
        hub.network.camera_sent(&camera, bytes.len() as u64);
    }
    Ok(Json(instructions))
}

async fn stream(
    State(hub): State<Arc<Hub>>,
    Path(camera): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let link = hub.link(&camera).ok_or(StatusCode::NOT_FOUND)?;
    Ok(upgrade.on_upgrade(move |socket| crate::stream::receive(hub, camera, link, socket)))
}

/// A live feed of a camera.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Feed {
    Left,
    Right,
    Panorama,
    /// The microphone, as in [`protocol::AUDIO_FILE`], in real time.
    Audio,
}

impl Feed {
    pub fn url(self, camera: &str) -> String {
        let feed = match self {
            Feed::Left => "left",
            Feed::Right => "right",
            Feed::Panorama => "panorama",
            Feed::Audio => "audio",
        };
        format!("http://127.0.0.1:{}/live/{camera}/{feed}", api::PORT)
    }
}

/// Audio sent per tick of [`Feed::Audio`].
const AUDIO_TICK: Duration = Duration::from_millis(20);
/// Audio held back to smooth out the network.
const AUDIO_JITTER_BUFFER: Duration = Duration::from_millis(100);
/// Most audio held back; beyond it, the oldest is dropped to catch up.
const AUDIO_MAX_BUFFER: Duration = Duration::from_millis(500);

fn pcm_bytes(duration: Duration) -> usize {
    let samples = duration.as_micros() as usize * rig::AUDIO_SAMPLE_RATE as usize / 1_000_000;
    samples * size_of::<i16>()
}

/// Serves a feed: video as `multipart/x-mixed-replace` JPEGs, which `<img>`
/// plays, and audio as a steady stream of PCM with silence where the
/// microphone's audio is missing.
async fn live(
    State(hub): State<Arc<Hub>>,
    Path((camera, feed)): Path<(String, Feed)>,
) -> Result<Response, StatusCode> {
    let link = hub.link(&camera).ok_or(StatusCode::NOT_FOUND)?;
    let jpegs: std::pin::Pin<Box<dyn Stream<Item = Bytes> + Send>> = match feed {
        Feed::Audio => return Ok(paced_audio(link.audio.subscribe()).into_response()),
        Feed::Left | Feed::Right => {
            let side = if feed == Feed::Left {
                Side::Left
            } else {
                Side::Right
            };
            let previews = WatchStream::new(link.previews[side.index()].subscribe());
            Box::pin(previews.filter_map(|preview| async move { preview }))
        }
        Feed::Panorama => {
            let panoramas = WatchStream::new(link.panorama.subscribe());
            Box::pin(panoramas.filter_map(|jpeg| async move { jpeg }))
        }
    };
    let parts = jpegs.map(|jpeg| {
        let mut part = BytesMut::from(
            format!(
                "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                jpeg.len()
            )
            .as_bytes(),
        );
        part.extend_from_slice(&jpeg);
        part.extend_from_slice(b"\r\n");
        Ok::<_, Infallible>(part.freeze())
    });
    Ok((
        [(
            header::CONTENT_TYPE,
            "multipart/x-mixed-replace; boundary=frame",
        )],
        Body::from_stream(parts),
    )
        .into_response())
}

fn paced_audio(mut audio: broadcast::Receiver<Bytes>) -> Body {
    let mut ticker = tokio::time::interval(AUDIO_TICK);
    let mut buffered = BytesMut::new();
    let mut playing = false;
    let ticks =
        futures_util::stream::poll_fn(move |context| ticker.poll_tick(context).map(|_| Some(())));
    Body::from_stream(ticks.map(move |()| {
        loop {
            match audio.try_recv() {
                Ok(pcm) => buffered.extend_from_slice(&pcm),
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => break,
            }
        }
        let excess = buffered.len().saturating_sub(pcm_bytes(AUDIO_MAX_BUFFER));
        buffered.advance(excess);
        playing = if playing {
            !buffered.is_empty()
        } else {
            buffered.len() >= pcm_bytes(AUDIO_JITTER_BUFFER)
        };
        let tick = pcm_bytes(AUDIO_TICK);
        let mut chunk = if playing {
            buffered.split_to(tick.min(buffered.len()))
        } else {
            BytesMut::new()
        };
        chunk.resize(tick, 0);
        Ok::<_, Infallible>(chunk.freeze())
    }))
}

fn check_id(id: &str) -> ApiResult<()> {
    if api::valid_id(id) {
        Ok(())
    } else {
        Err((StatusCode::BAD_REQUEST, format!("invalid id {id:?}")))
    }
}

fn bad_request(e: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, e.to_string())
}

fn internal(e: impl std::fmt::Display) -> (StatusCode, String) {
    tracing::error!("{e:#}");
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}
