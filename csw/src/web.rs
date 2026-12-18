//! The camera's own web page, for recording without a base station (see
//! [`crate::standalone`]) from a phone on its Wi-Fi network (see
//! [`crate::hotspot`]), or from anything on its wired network.
//!
//! One device controls the camera at a time; another can take control.
//! The page shows the controlling device the cameras' previews, and gives
//! it the controls and the camera's clocks. Requests for any other site are
//! sent to the page, so phones offer it as the network's sign-in page.
//!
//! Each page keeps one WebSocket open, which carries the status, the
//! commands and their answers in order, and the previews. The page says
//! when it has shown each preview, and only a few go unshown at a time, so
//! however slow the Wi-Fi, an answer or a change of status waits behind no
//! more than those.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Path, Query, Request, State, WebSocketUpgrade};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use protocol::{Memory, Side, Timestamp};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};

use crate::archive;
use crate::camera::WebPreview;
use crate::hotspot;
use crate::standalone::{Action, ClockReading, SessionSummary, Standalone};
use crate::stats;

const PORT: u16 = 80;
/// How often the page is told how the camera is doing when nothing changes,
/// which also tells it the camera is still there.
const STATUS_INTERVAL: Duration = Duration::from_secs(2);
/// Previews sent to a page that it hasn't yet shown.
const PREVIEWS_IN_FLIGHT: usize = 2;

const INDEX: &str = include_str!("../web/index.html");
const SCRIPT: &str = include_str!("../web/app.js");
const STYLE: &str = include_str!("../web/style.css");

pub struct Web {
    pub standalone: Arc<Standalone>,
    /// Whether the controlling device is watching, so the camera makes
    /// previews for it.
    pub previews_wanted: watch::Sender<bool>,
    pub previews: broadcast::Sender<WebPreview>,
    clients: Mutex<Clients>,
    /// Bumped on anything the page shows changing.
    changes: watch::Sender<u64>,
}

#[derive(Default)]
struct Clients {
    /// Each open page's device, by connection.
    connections: HashMap<u64, String>,
    next_connection: u64,
    /// The device in control.
    controller: Option<String>,
}

impl Clients {
    fn connected(&self, client: &str) -> bool {
        self.connections.values().any(|connected| connected == client)
    }
}

/// What the page shows, sent as JSON whenever it changes.
#[derive(Serialize)]
struct Status<'a> {
    camera: &'a str,
    /// Whose clock the page reads, through the device's own connection.
    arctos_url: &'static str,
    you_control: bool,
    /// Whether any device is in control.
    controlled: bool,
    /// Other devices with the page open.
    others: usize,
    base_connected: bool,
    session: Option<SessionSummary>,
    /// The newest session, if it was cut off by the camera software
    /// stopping, until another starts.
    interrupted: Option<SessionSummary>,
    disk: Option<Memory>,
    clock: Option<ClockReading>,
    now: Timestamp,
    /// The command this status follows, if it follows one.
    answer: Option<Answer>,
}

#[derive(Serialize)]
struct Answer {
    id: u64,
    /// Why the command couldn't be carried out, for the user.
    error: Option<String>,
}

impl Web {
    pub fn new(standalone: Arc<Standalone>, previews_wanted: watch::Sender<bool>, previews: broadcast::Sender<WebPreview>) -> Web {
        Web {
            standalone,
            previews_wanted,
            previews,
            clients: Mutex::default(),
            changes: watch::Sender::new(0),
        }
    }

    pub async fn serve(self: Arc<Self>) -> Result<()> {
        let mut base_connected = self.standalone.base_connected.clone();
        let mut busy = self.standalone.busy.subscribe();
        let changes = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Ok(()) = base_connected.changed() => {}
                    Ok(()) = busy.changed() => {}
                    else => return,
                }
                changes.changed();
            }
        });
        let app = Router::new()
            .route("/", get(|| async { ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], INDEX) }))
            .route("/app.js", get(|| async { ([(header::CONTENT_TYPE, "text/javascript")], SCRIPT) }))
            .route("/style.css", get(|| async { ([(header::CONTENT_TYPE, "text/css")], STYLE) }))
            .route("/api/live", get(live))
            .route("/api/clock", post(clock))
            .route("/api/recordings", get(recordings))
            .route("/api/recordings/{id}", axum::routing::delete(delete))
            .route("/api/recordings/{id}/archive", get(download))
            .fallback(|| async { Redirect::to("/") })
            .layer(middleware::from_fn_with_state(self.clone(), to_the_page))
            .with_state(self.clone());
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT)).await?;
        tracing::info!("serving the camera's page on port {PORT}");
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
        Ok(())
    }

    fn changed(&self) {
        self.changes.send_modify(|count| *count += 1);
    }

    /// Settles who controls the camera and whether previews are wanted
    /// after the clients change.
    fn clients_changed(&self, clients: &mut Clients) {
        if clients.controller.as_ref().is_some_and(|controller| !clients.connected(controller)) {
            clients.controller = None;
        }
        let watching = clients.controller.is_some();
        self.previews_wanted.send_if_modified(|wanted| std::mem::replace(wanted, watching) != watching);
        self.changed();
    }

    fn status(&self, client: &str) -> Status<'_> {
        let clients = self.clients.lock().unwrap();
        let mut others: Vec<&String> = clients.connections.values().filter(|other| *other != client).collect();
        others.sort();
        others.dedup();
        Status {
            camera: &self.standalone.camera,
            arctos_url: protocol::ARCTOS_URL,
            you_control: clients.controller.as_deref() == Some(client),
            controlled: clients.controller.is_some(),
            others: others.len(),
            base_connected: *self.standalone.base_connected.borrow(),
            session: self.standalone.open_session(),
            interrupted: self.standalone.interrupted.lock().unwrap().clone(),
            disk: stats::read_disk(&self.standalone.root),
            clock: *self.standalone.last_reading.lock().unwrap(),
            now: self.standalone.clock.now(),
            answer: None,
        }
    }

    fn controls(&self, client: &str) -> bool {
        self.clients.lock().unwrap().controller.as_deref() == Some(client)
    }

    /// Fails unless `client` controls the camera.
    fn check_control(&self, client: &str) -> Result<(), (StatusCode, String)> {
        if self.controls(client) {
            Ok(())
        } else {
            Err((StatusCode::CONFLICT, NOT_IN_CONTROL.to_owned()))
        }
    }

    /// Carries out a command from `client`'s page. The error says why it
    /// couldn't, for the user.
    async fn command(&self, client: &str, command: Command) -> Result<(), String> {
        let action = match command {
            Command::TakeControl => {
                let mut clients = self.clients.lock().unwrap();
                clients.controller = Some(client.to_owned());
                tracing::info!("a device took control of the camera");
                self.clients_changed(&mut clients);
                return Ok(());
            }
            Command::Start => Action::Start,
            Command::Pause => Action::Pause,
            Command::Resume => Action::Resume,
            Command::Stop => Action::Stop,
        };
        if !self.controls(client) {
            return Err(NOT_IN_CONTROL.to_owned());
        }
        // Writes the session's file and waits for room among the
        // recorder's inputs.
        let standalone = self.standalone.clone();
        let acted = tokio::task::spawn_blocking(move || standalone.act(action)).await;
        self.changed();
        match acted {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(format!("{error:#}")),
            Err(error) => Err(format!("The camera failed: {error}")),
        }
    }
}

const NOT_IN_CONTROL: &str = "Another device has control of the camera.";

/// Sends requests for other sites to the page, which has phones show it as
/// the network's sign-in page.
async fn to_the_page(State(web): State<Arc<Web>>, request: Request, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .unwrap_or_default();
    let name = host.rsplit_once(':').filter(|(_, port)| port.parse::<u16>().is_ok()).map_or(host, |(name, _)| name);
    let camera = &web.standalone.camera;
    let ours = name.is_empty()
        || name.trim_matches(['[', ']']).parse::<IpAddr>().is_ok()
        || name == camera
        || name == format!("{camera}.local")
        || name == "localhost";
    if ours {
        next.run(request).await
    } else {
        // Found, as captive portals answer.
        (StatusCode::FOUND, [(header::LOCATION, format!("http://{}/", hotspot::ADDRESS))]).into_response()
    }
}

#[derive(Deserialize)]
struct Client {
    client: String,
}

/// Status, as JSON text, and the controlling device's previews, as binary
/// messages of the side's index and a JPEG, for as long as the page is open;
/// and from the page, commands and word of previews shown, as JSON text.
async fn live(State(web): State<Arc<Web>>, Query(Client { client }): Query<Client>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| async move {
        let connection = {
            let mut clients = web.clients.lock().unwrap();
            let connection = clients.next_connection;
            clients.next_connection += 1;
            clients.connections.insert(connection, client.clone());
            if clients.controller.is_none() {
                clients.controller = Some(client.clone());
                tracing::info!("a device took control of the camera");
            }
            web.clients_changed(&mut clients);
            connection
        };
        if let Err(e) = follow(&web, &client, socket).await {
            tracing::debug!("the camera's page: {e:#}");
        }
        let mut clients = web.clients.lock().unwrap();
        clients.connections.remove(&connection);
        web.clients_changed(&mut clients);
    })
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FromPage {
    /// The page has shown, or dropped, a preview it was sent.
    Shown,
    Command { id: u64, command: Command },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Command {
    TakeControl,
    Start,
    Pause,
    Resume,
    Stop,
}

async fn follow(web: &Web, client: &str, mut socket: WebSocket) -> Result<()> {
    let mut changes = web.changes.subscribe();
    let mut previews = web.previews.subscribe();
    let mut tick = tokio::time::interval(STATUS_INTERVAL);
    // The newest preview of each side not yet sent, sent alternately as the
    // page shows those it has, so it always gets the newest.
    let mut unsent: [Option<WebPreview>; 2] = [None, None];
    let mut next_side = Side::Left;
    let mut in_flight: usize = 0;
    loop {
        let mut answer = None;
        let status_due = tokio::select! {
            _ = tick.tick() => true,
            changed = changes.changed() => {
                changed?;
                true
            }
            preview = previews.recv() => {
                match preview {
                    Ok(preview) => {
                        let side = preview.side.index();
                        unsent[side] = Some(preview);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(error) => return Err(error.into()),
                }
                false
            }
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => match serde_json::from_str(&text)? {
                    FromPage::Shown => {
                        in_flight = in_flight.saturating_sub(1);
                        false
                    }
                    FromPage::Command { id, command } => {
                        answer = Some(Answer { id, error: web.command(client, command).await.err() });
                        true
                    }
                },
                Some(Ok(_)) => false,
                _ => return Ok(()),
            },
        };
        if status_due {
            let mut status = web.status(client);
            status.answer = answer;
            socket.send(Message::Text(serde_json::to_string(&status)?.into())).await?;
        }
        if !web.controls(client) {
            unsent = [None, None];
            continue;
        }
        while in_flight < PREVIEWS_IN_FLIGHT {
            let Some(preview) = unsent[next_side.index()].take().or_else(|| unsent[next_side.opposite().index()].take()) else {
                break;
            };
            next_side = preview.side.opposite();
            let mut message = Vec::with_capacity(1 + preview.jpeg.len());
            message.push(preview.side.index() as u8);
            message.extend_from_slice(&preview.jpeg);
            socket.send(Message::Binary(message.into())).await?;
            in_flight += 1;
        }
    }
}

/// The clocks as the controlling device read them, in microseconds since
/// the Unix epoch.
#[derive(Deserialize)]
struct Clocks {
    client: String,
    device: i64,
    arctos: Option<i64>,
    arctos_round_trip: Option<i64>,
}

async fn clock(State(web): State<Arc<Web>>, Json(clocks): Json<Clocks>) -> Result<Json<ClockReading>, (StatusCode, String)> {
    web.check_control(&clocks.client)?;
    let arctos = clocks.arctos.zip(clocks.arctos_round_trip).map(|(time, round_trip)| (Timestamp(time), round_trip));
    let reading = web
        .standalone
        .read_clocks(Timestamp(clocks.device), arctos)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    web.changed();
    Ok(Json(reading))
}

async fn recordings(State(web): State<Arc<Web>>) -> Result<Json<Vec<SessionSummary>>, (StatusCode, String)> {
    let sessions = web.standalone.sessions().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    Ok(Json(sessions))
}

async fn delete(State(web): State<Arc<Web>>, Path(id): Path<String>, Query(Client { client }): Query<Client>) -> Result<StatusCode, (StatusCode, String)> {
    web.check_control(&client)?;
    web.standalone.delete(&id).map_err(|e| (StatusCode::CONFLICT, format!("{e:#}")))?;
    web.changed();
    Ok(StatusCode::NO_CONTENT)
}

async fn download(State(web): State<Arc<Web>>, Path(id): Path<String>) -> Result<Response, (StatusCode, String)> {
    let dir = web.standalone.downloadable(&id).map_err(|e| (StatusCode::CONFLICT, format!("{e:#}")))?;
    let entries = archive::entries(&dir, &id).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    let size = archive::size(&entries);
    let mut response = Body::from_stream(archive::stream(entries)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-tar"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    if let Ok(disposition) = HeaderValue::from_str(&format!("attachment; filename=\"{id}.tar\"")) {
        headers.insert(header::CONTENT_DISPOSITION, disposition);
    }
    Ok(response)
}
