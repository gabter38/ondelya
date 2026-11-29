//! La liaison entre appareils Ondelya, où qu'ils soient : chaque appareil qui porte le même
//! code de liaison voit les autres dans la liste des appareils, peut leur confier la lecture et
//! les piloter. Les messages passent par un relais MQTT public (crate `rumqttc`) et sont
//! chiffrés avec une clé tirée du code (`ring`). La liaison se place devant le cast YouTube,
//! car un fournisseur n'a qu'un seul [`Connect`] ; le transfert suit la logique de `cast.rs`.
//! Ajout au projet Sonora (GPL-3.0).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use music::connect::{
    Command, Connect, Device, DeviceKind, Elsewhere, Event, Mode, QueuedTrack, Repeat, Request,
    Roster, Snapshot, Start,
};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom as _, SystemRandom};
use rumqttc::{AsyncClient, MqttOptions, Packet, QoS, Transport};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

/// Le relais public, en MQTT sur TLS.
const BROKER: (&str, u16) = ("broker.emqx.io", 8883);
/// L'id de cette application parmi les appareils, le même que celui du cast.
const HERE: &str = "sonora";
/// Ce qui précède l'id d'un autre appareil Ondelya dans la liste.
const PREFIX: &str = "ondelya:";
/// À quel rythme un appareil se signale, et au bout de combien de silence il disparaît.
const BEAT: Duration = Duration::from_secs(5);
const GONE: Duration = Duration::from_secs(16);
/// L'âge au-delà duquel un message est ignoré. La marge couvre des horloges décalées.
const STALE: Duration = Duration::from_secs(300);
const RETRY: Duration = Duration::from_secs(5);
/// Le temps laissé à l'au revoir pour partir.
const FAREWELL: Duration = Duration::from_secs(1);
const MAX_PACKET: usize = 256 * 1024;
const KEEP_ALIVE: Duration = Duration::from_secs(20);

#[derive(Serialize, Deserialize)]
struct Envelope {
    from: String,
    /// L'heure d'envoi, en millisecondes Unix.
    sent: u64,
    body: Body,
}

#[derive(Serialize, Deserialize)]
enum Body {
    Hello {
        name: String,
        state: Option<State>,
    },
    Order {
        to: String,
        order: Order,
    },
    /// Demande à l'appareil qui joue de confier sa lecture à `target`.
    Handover {
        to: String,
        target: String,
    },
    Bye,
}

#[derive(Clone, Serialize, Deserialize)]
struct Item {
    id: String,
    uid: String,
    queued: bool,
}

/// Une lecture telle qu'elle voyage. La position est celle de l'envoi, car les horloges des deux
/// appareils peuvent différer.
#[derive(Clone, Serialize, Deserialize)]
struct State {
    track: Option<Item>,
    previous: Vec<Item>,
    upcoming: Vec<Item>,
    playing: bool,
    position: Duration,
    duration: Duration,
    volume: f32,
    shuffle: Option<bool>,
    repeat: Option<Repeat>,
}

#[derive(Serialize, Deserialize)]
enum Order {
    Play,
    Pause,
    Next,
    Previous,
    SelectQueue(String),
    Seek(Duration),
    Volume(f32),
    Shuffle(bool),
    Repeat(Repeat),
    Enqueue(String),
    Start {
        state: State,
        preserve_queue: bool,
        restart: bool,
    },
    SetQueue(Vec<Item>),
    Released,
}

impl Item {
    fn of(track: &QueuedTrack) -> Self {
        Self {
            id: track.id.clone(),
            uid: track.uid.clone(),
            queued: track.queued,
        }
    }

    fn track(self) -> QueuedTrack {
        let mut track = QueuedTrack::new(self.id, self.queued);
        track.uid = self.uid;
        track
    }
}

impl State {
    fn of(snapshot: &Snapshot) -> Self {
        let items = |tracks: &[QueuedTrack]| tracks.iter().map(Item::of).collect();
        Self {
            track: snapshot.track.as_ref().map(Item::of),
            previous: items(&snapshot.previous),
            upcoming: items(&snapshot.upcoming),
            playing: snapshot.playing,
            position: snapshot.live_position(),
            duration: snapshot.duration,
            volume: snapshot.volume,
            shuffle: snapshot.shuffle,
            repeat: snapshot.repeat,
        }
    }

    /// La lecture reçue, dont la position avance à partir de maintenant.
    fn snapshot(self) -> Snapshot {
        let tracks = |items: Vec<Item>| items.into_iter().map(Item::track).collect();
        Snapshot {
            track: self.track.map(Item::track),
            previous: tracks(self.previous),
            upcoming: tracks(self.upcoming),
            context: None,
            index: None,
            playing: self.playing,
            position: self.position,
            duration: self.duration,
            volume: self.volume,
            shuffle: self.shuffle,
            repeat: self.repeat,
            stamp: Some(SystemTime::now()),
        }
    }
}

impl Order {
    fn of(command: &Command) -> Option<Self> {
        Some(match command {
            Command::Play => Self::Play,
            Command::Pause => Self::Pause,
            Command::Next => Self::Next,
            Command::Previous => Self::Previous,
            Command::SelectQueue(uid) => Self::SelectQueue(uid.clone()),
            Command::Seek(at) => Self::Seek(*at),
            Command::Volume(level) => Self::Volume(*level),
            Command::Shuffle(on) => Self::Shuffle(*on),
            Command::Repeat(mode) => Self::Repeat(*mode),
            Command::Enqueue { id, .. } => Self::Enqueue(id.clone()),
            Command::Start(start) => Self::Start {
                state: State::of(&start.state),
                preserve_queue: start.preserve_queue,
                restart: start.restart,
            },
            Command::SetQueue { upcoming } => {
                Self::SetQueue(upcoming.iter().map(Item::of).collect())
            }
            Command::Released => Self::Released,
        })
    }

    fn command(self) -> Command {
        match self {
            Self::Play => Command::Play,
            Self::Pause => Command::Pause,
            Self::Next => Command::Next,
            Self::Previous => Command::Previous,
            Self::SelectQueue(uid) => Command::SelectQueue(uid),
            Self::Seek(at) => Command::Seek(at),
            Self::Volume(level) => Command::Volume(level.clamp(0.0, 1.0)),
            Self::Shuffle(on) => Command::Shuffle(on),
            Self::Repeat(mode) => Command::Repeat(mode),
            Self::Enqueue(id) => Command::Enqueue { id, added_by: None },
            Self::Start {
                state,
                preserve_queue,
                restart,
            } => Command::Start(Start {
                state: Arc::new(state.snapshot()),
                preserve_queue,
                restart,
            }),
            Self::SetQueue(items) => Command::SetQueue {
                upcoming: items.into_iter().map(Item::track).collect(),
            },
            Self::Released => Command::Released,
        }
    }
}

/// Ce qui chiffre les messages et nomme le sujet du relais, tiré du code de liaison.
struct Seal {
    key: LessSafeKey,
    topic: String,
    random: SystemRandom,
}

impl Seal {
    fn new(code: &str) -> Result<Self> {
        let derive =
            |purpose: &str| digest(&SHA256, format!("ondelya {purpose} {code}").as_bytes());
        let key = UnboundKey::new(&CHACHA20_POLY1305, derive("key").as_ref())
            .ok()
            .context("cannot build the link key")?;
        let name: String = derive("topic").as_ref()[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self {
            key: LessSafeKey::new(key),
            topic: format!("ondelya/v1/{name}"),
            random: SystemRandom::new(),
        })
    }

    fn close(&self, envelope: &Envelope) -> Option<Vec<u8>> {
        let mut nonce = [0u8; NONCE_LEN];
        self.random.fill(&mut nonce).ok()?;
        let mut text = serde_json::to_vec(envelope).ok()?;
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(self.topic.as_bytes()),
                &mut text,
            )
            .ok()?;
        let mut sealed = nonce.to_vec();
        sealed.extend(text);
        Some(sealed)
    }

    fn open(&self, sealed: &[u8]) -> Option<Envelope> {
        let (nonce, text) = sealed.split_at_checked(NONCE_LEN)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let mut text = text.to_vec();
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(self.topic.as_bytes()), &mut text)
            .ok()?;
        serde_json::from_slice(plain).ok()
    }
}

/// Un autre appareil entendu sur le relais.
struct Peer {
    name: String,
    state: Option<Snapshot>,
    heard: Instant,
}

/// La connexion au relais et la tâche qui l'entretient.
struct Relay {
    client: AsyncClient,
    task: JoinHandle<()>,
}

/// Ce que la tâche du relais remonte.
enum Heard {
    Connected,
    Message(Vec<u8>),
}

struct Worker {
    me: String,
    name: String,
    seal: Seal,
    out: UnboundedSender<Event>,
    cast: Arc<Connect>,
    mode: Mode,
    relay: Option<Relay>,
    /// La lecture de cette application, quand elle en a une.
    now: Option<Arc<Snapshot>>,
    peers: HashMap<String, Peer>,
    /// L'appareil à qui la lecture vient d'être confiée, même s'il n'a encore rien dit.
    chosen: Option<String>,
    cast_roster: Roster,
}

/// Place la liaison devant `cast`. Sans code lisible, le cast reste seul.
pub(crate) fn start(cast: Arc<Connect>) -> Arc<Connect> {
    match code().and_then(|code| Seal::new(&code)) {
        Ok(seal) => start_with(cast, seal, computer()),
        Err(error) => {
            log::warn!("youtube: the device link is off: {error:#}");
            cast
        }
    }
}

fn start_with(cast: Arc<Connect>, seal: Seal, name: String) -> Arc<Connect> {
    let (connect, requests, out) = Connect::new(HERE.to_owned());
    let worker = Worker {
        me: format!("{:032x}", fastrand::u128(..)),
        name,
        seal,
        out,
        cast,
        mode: Mode::Off,
        relay: None,
        now: None,
        peers: HashMap::new(),
        chosen: None,
        cast_roster: Roster::default(),
    };
    tokio::spawn(worker.run(requests));
    Arc::new(connect.without_jams())
}

/// Le fichier qui porte le code de liaison. Deux appareils qui ont le même code se voient.
fn code_file() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ondelya")
        .join("liaison.txt")
}

/// Le code de liaison, créé au hasard la première fois.
fn code() -> Result<String> {
    let path = code_file();
    if let Ok(code) = std::fs::read_to_string(&path)
        && code.trim().len() >= 16
    {
        return Ok(code.trim().to_owned());
    }
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .ok()
        .context("cannot draw a link code")?;
    let code: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).context("cannot create the data folder")?;
    }
    std::fs::write(&path, &code).context("cannot keep the link code")?;
    Ok(code)
}

fn computer() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .map(|name| format!("Ondelya · {name}"))
        .unwrap_or_else(|_| "Ondelya".to_owned())
}

fn millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

impl Worker {
    async fn run(mut self, mut requests: UnboundedReceiver<Request>) {
        let (heard, mut incoming) = unbounded_channel();
        let mut cast_events = self.cast.events();
        let mut beat = tokio::time::interval(BEAT);
        loop {
            tokio::select! {
                request = requests.recv() => {
                    let Some(request) = request else { break };
                    self.handle(request, &heard);
                }
                Some(message) = incoming.recv() => match message {
                    Heard::Connected => {
                        if let Some(relay) = &self.relay
                            && let Err(error) = relay.client.try_subscribe(&self.seal.topic, QoS::AtMostOnce)
                        {
                            log::warn!("youtube: cannot listen to the device link: {error}");
                        }
                        self.announce();
                    }
                    Heard::Message(sealed) => self.receive(&sealed),
                },
                event = next(&mut cast_events) => match event {
                    Some(Event::Roster(roster)) => {
                        self.cast_roster = roster;
                        self.report();
                    }
                    Some(event) => {
                        self.out.send(event).ok();
                    }
                    None => cast_events = None,
                },
                _ = beat.tick() => {
                    self.announce();
                    let before = self.peers.len();
                    self.peers.retain(|_, peer| peer.heard.elapsed() < GONE);
                    if self.peers.len() != before {
                        self.report();
                    }
                }
            }
        }
        self.stop();
    }

    fn handle(&mut self, request: Request, heard: &UnboundedSender<Heard>) {
        match request {
            Request::Mode(mode) => {
                self.mode = mode;
                match mode {
                    Mode::Off => self.stop(),
                    _ => self.open(heard),
                }
                self.cast.send(Request::Mode(mode));
                self.report();
            }
            Request::Publish(now) => {
                self.now = now.clone();
                self.cast.send(Request::Publish(now));
                self.announce();
                self.report();
            }
            Request::Transfer(device) if device == HERE => match self.playing_peer() {
                Some(id) => self.take_back(&id),
                None => self.cast.send(Request::Transfer(device)),
            },
            Request::Transfer(device) => match device.strip_prefix(PREFIX) {
                Some(id) => self.transfer(id.to_owned()),
                None => {
                    self.chosen = None;
                    self.cast.send(Request::Transfer(device));
                }
            },
            Request::Control(device, command) => match device.strip_prefix(PREFIX) {
                Some(id) => self.order(id, &command),
                None => self.cast.send(Request::Control(device, command)),
            },
            other => self.cast.send(other),
        }
    }

    fn open(&mut self, heard: &UnboundedSender<Heard>) {
        if self.relay.is_some() {
            return;
        }
        let mut options = MqttOptions::new(format!("ondelya-{}", self.me), BROKER.0, BROKER.1);
        options.set_keep_alive(KEEP_ALIVE);
        options.set_max_packet_size(MAX_PACKET, MAX_PACKET);
        options.set_transport(Transport::tls_with_default_config());
        let (client, mut eventloop) = AsyncClient::new(options, 64);
        let heard = heard.clone();
        let task = tokio::spawn(async move {
            loop {
                match eventloop.poll().await {
                    Ok(rumqttc::Event::Incoming(Packet::ConnAck(_))) => {
                        heard.send(Heard::Connected).ok();
                    }
                    Ok(rumqttc::Event::Incoming(Packet::Publish(publish))) => {
                        heard.send(Heard::Message(publish.payload.to_vec())).ok();
                    }
                    Ok(_) => {}
                    Err(error) => {
                        log::debug!("youtube: the device link dropped: {error}");
                        tokio::time::sleep(RETRY).await;
                    }
                }
            }
        });
        self.relay = Some(Relay { client, task });
    }

    fn stop(&mut self) {
        self.send(Body::Bye);
        if let Some(relay) = self.relay.take() {
            // L'au revoir a le temps de partir avant que la connexion soit coupée.
            tokio::spawn(async move {
                tokio::time::sleep(FAREWELL).await;
                relay.task.abort();
            });
        }
        self.peers.clear();
        self.chosen = None;
    }

    fn send(&self, body: Body) {
        let Some(relay) = &self.relay else { return };
        let envelope = Envelope {
            from: self.me.clone(),
            sent: millis(),
            body,
        };
        let Some(sealed) = self.seal.close(&envelope) else {
            return;
        };
        if let Err(error) =
            relay
                .client
                .try_publish(&self.seal.topic, QoS::AtMostOnce, false, sealed)
        {
            log::debug!("youtube: cannot reach the device link: {error}");
        }
    }

    /// Dit aux autres que cet appareil est là et ce qu'il joue.
    fn announce(&self) {
        if self.mode != Mode::Publish {
            return;
        }
        self.send(Body::Hello {
            name: self.name.clone(),
            state: self.now.as_deref().map(State::of),
        });
    }

    fn order(&self, to: &str, command: &Command) {
        if let Some(order) = Order::of(command) {
            self.send(Body::Order {
                to: to.to_owned(),
                order,
            });
        }
    }

    fn receive(&mut self, sealed: &[u8]) {
        let Some(envelope) = self.seal.open(sealed) else {
            return;
        };
        let age = Duration::from_millis(millis().abs_diff(envelope.sent));
        if envelope.from == self.me || age > STALE {
            return;
        }
        match envelope.body {
            Body::Hello { name, state } => {
                let new = !self.peers.contains_key(&envelope.from);
                let peer = Peer {
                    name,
                    state: state.map(State::snapshot),
                    heard: Instant::now(),
                };
                self.peers.insert(envelope.from, peer);
                // Un nouveau venu entend tout de suite parler de cet appareil.
                if new {
                    self.announce();
                }
                self.report();
            }
            Body::Order { to, order } if to == self.me && self.mode == Mode::Publish => {
                let command = order.command();
                if matches!(command, Command::Start(_)) {
                    self.chosen = None;
                }
                self.out.send(Event::Command(command)).ok();
            }
            Body::Handover { to, target } if to == self.me && self.mode == Mode::Publish => {
                match target == self.me {
                    true => {}
                    false => self.transfer(target),
                }
            }
            Body::Bye => {
                self.peers.remove(&envelope.from);
                self.report();
            }
            Body::Order { .. } | Body::Handover { .. } => {}
        }
    }

    /// Confie la lecture à `target` : celle de cette application, qui se tait ensuite, ou sinon
    /// celle de l'appareil qui joue. S'il n'y a rien à confier, `target` est seulement choisi.
    fn transfer(&mut self, target: String) {
        if !self.peers.contains_key(&target) {
            self.out
                .send(Event::TransferFailed(format!("{PREFIX}{target}")))
                .ok();
            return;
        }
        if let Some(now) = self.now.clone().filter(|now| now.track.is_some()) {
            self.order(
                &target,
                &Command::Start(Start {
                    state: now,
                    preserve_queue: true,
                    restart: true,
                }),
            );
            self.chosen = Some(target);
            self.now = None;
            self.out.send(Event::Command(Command::Released)).ok();
        } else {
            if let Some(source) = self.playing_peer().filter(|source| *source != target) {
                self.send(Body::Handover {
                    to: source,
                    target: target.clone(),
                });
            }
            self.chosen = Some(target);
        }
        self.report();
    }

    /// Reprend ici la lecture de `source`, qui se tait.
    fn take_back(&mut self, source: &str) {
        self.chosen = None;
        let state = self
            .peers
            .get(source)
            .and_then(|peer| peer.state.clone())
            .filter(|state| state.track.is_some());
        if let Some(state) = state {
            self.out
                .send(Event::Command(Command::Start(Start {
                    state: Arc::new(state),
                    preserve_queue: true,
                    restart: true,
                })))
                .ok();
            self.order(source, &Command::Released);
        }
        self.report();
    }

    /// L'autre appareil où se trouve la lecture : celui qui vient d'être choisi, sinon celui
    /// qui joue quand cette application ne joue pas.
    fn playing_peer(&self) -> Option<String> {
        if let Some(chosen) = &self.chosen
            && self.peers.contains_key(chosen)
        {
            return Some(chosen.clone());
        }
        if self.now.as_ref().is_some_and(|now| now.playing) {
            return None;
        }
        self.peers
            .iter()
            .filter_map(|(id, peer)| Some((id, peer.state.as_ref()?, peer.heard)))
            .filter(|(_, state, _)| state.track.is_some())
            .max_by_key(|(_, state, heard)| (state.playing, *heard))
            .map(|(id, _, _)| id.clone())
    }

    fn report(&self) {
        let device = |id: &str, peer: &Peer| Device {
            id: format!("{PREFIX}{id}"),
            name: peer.name.clone(),
            kind: DeviceKind::Computer,
            volume: peer.state.as_ref().map_or(1.0, |state| state.volume),
        };
        let mut roster = match self.mode {
            Mode::Off => Roster::default(),
            _ => self.cast_roster.clone(),
        };
        let mut listed: Vec<Device> = self
            .peers
            .iter()
            .map(|(id, peer)| device(id, peer))
            .collect();
        listed.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        roster.devices.extend(listed);
        if let Some(id) = self.playing_peer()
            && let Some(peer) = self.peers.get(&id)
        {
            roster.elsewhere = Some(Elsewhere {
                device: device(&id, peer),
                state: Arc::new(peer.state.clone().unwrap_or_default()),
            });
        }
        self.out.send(Event::Roster(roster)).ok();
    }
}

/// Le prochain événement du cast, ou une attente sans fin une fois sa file fermée.
async fn next(events: &mut Option<UnboundedReceiver<Event>>) -> Option<Event> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}
