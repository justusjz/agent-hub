//! Talking to agents. GPT-Live listens and speaks, and the sound goes directly between it and the
//! caller over WebRTC. The hub sets up the call and follows it over a second connection: it passes what
//! was said on to the agent as messages, and has the agent's messages read out.

use crate::{
    Hub,
    db::{From, VoiceCall, now},
    docker, secrets, tools,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    time::{Instant, interval, sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest},
};

/// At the same time. Whoever has the URL of a line can call, so this also limits what a leaked one can cost.
const MAX_CALLS: usize = 5;
/// A call in which nobody says anything for this long was probably forgotten.
const MAX_SILENCE: Duration = Duration::from_secs(600);
/// The transcript arrives a little later than the event that the agent is needed.
const SETTLE: Duration = Duration::from_millis(800);
/// The provider accepts 500 tokens at once. Bytes, because other scripts need more tokens per character.
const PART: usize = 1200;
/// Bytes of a message that are read out.
pub const MAX_SPOKEN: usize = 6000;
/// A pause in milliseconds after which a speaker starts a new turn.
const PAUSE: i64 = 2000;

#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    /// Empty: OpenAI itself.
    #[serde(default)]
    pub url: String,
    /// Never sent to the browser. Empty when changing the settings: keep the old one.
    #[serde(skip_serializing, default)]
    pub key: String,
    pub model: String,
    pub voice: String,
    /// USD per minute.
    pub price: f64,
    /// USD per minute in which the caller shares video, on top of the price.
    #[serde(default = "video_price")]
    pub video_price: f64,
}

fn video_price() -> f64 {
    0.02
}

/// A URL with which others can call an agent.
#[derive(Clone, Debug, Serialize)]
pub struct Line {
    #[serde(skip)] // whoever has the token can call
    pub token: String,
    pub agent_id: i64,
    pub name: String,
    pub callers: String,
    pub instructions: String,
    pub greeting: String,
    pub update_minutes: Option<i64>,
    /// Empty: the one from the settings.
    pub voice: String,
}

/// Every voice speaks all languages, but sounds like a native speaker in one.
pub const VOICES: [(&str, &str); 11] = [
    ("English", "marin cedar gleam meridian halo vesper pearl ripple willow stone aabha delta cinder beacon quartz"),
    ("German", "nuri juni flitz"),
    ("Spanish", "senda lino luciernaga destello calandria hornero compas"),
    ("French", "brise sillage"),
    ("Portuguese", "bossa tempo"),
    ("Arabic", "yomna nader"),
    ("Hindi", "nira"),
    ("Japanese", "harema shida"),
    ("Korean", "noeul sandeul"),
    ("Mandarin", "bailin tanyang"),
    ("Turkish", "yaz orkun"),
];

/// A call in progress, as the rest of the hub sees it.
pub struct Call {
    agent_id: i64,
    /// It is the human, from the web UI.
    human: bool,
    /// Nobody hears any more what is said now.
    closing: bool,
    /// The voice service takes video in this call.
    video: bool,
    orders: UnboundedSender<Order>,
}

enum Order {
    /// `silent`: the voice should know it, but not say it.
    Say { text: String, refs: Vec<i64>, silent: bool },
    /// There is a new written message for the human. It is not part of the call, so the transcript does not have it.
    Announce(String),
    /// The caller starts or stops to share a screen or camera.
    Video(bool),
    HangUp,
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

impl Settings {
    pub fn check(&self) -> Result<()> {
        ensure!(self.url.is_empty() || self.url.starts_with("http"), "the URL must start with https:// or http://");
        ensure!(!self.model.is_empty() && !self.voice.is_empty(), "the model and the voice need a name");
        ensure!(self.price >= 0.0 && self.video_price >= 0.0, "the price cannot be negative");
        Ok(())
    }

    fn cost(&self, seconds: i64, video_seconds: i64) -> f64 {
        (seconds as f64 * self.price + video_seconds as f64 * self.video_price) / 60.0
    }

    fn sessions(&self) -> String {
        let base = if self.url.is_empty() { "https://api.openai.com" } else { &self.url };
        format!("{base}/v1/live/sessions")
    }

    /// A second connection to a session, for its events and for controlling it.
    async fn attach(&self, session: &str) -> Result<Socket> {
        let url = format!("{}/{session}/attach", self.sessions()).replacen("http", "ws", 1);
        let mut request = url.into_client_request()?;
        request.headers_mut().insert("authorization", format!("Bearer {}", self.key).parse()?);
        let connect = tokio_tungstenite::connect_async(request);
        Ok(timeout(Duration::from_secs(10), connect).await.context("no answer within 10 seconds")??.0)
    }

    async fn attach_patiently(&self, session: &str) -> Result<Socket> {
        for _ in 0..2 {
            if let Ok(socket) = self.attach(session).await {
                return Ok(socket);
            }
            sleep(Duration::from_secs(1)).await;
        }
        self.attach(session).await
    }
}

/// Starts a call with the agent that the line belongs to, or of the human with root.
/// Takes the caller's WebRTC offer, and returns the number of the call and the answer.
pub async fn start(hub: &Arc<Hub>, line: Option<Line>, offer: &str) -> Result<(i64, String)> {
    ensure!(offer.starts_with("v=0"), "this is not an SDP offer");
    let settings = hub.db.voice()?.context("voice is not set up. Add an OpenAI API key on the page Models")?;
    let agent = match &line {
        Some(l) => hub.db.agent(l.agent_id)?,
        None => hub.db.root()?.context("no root agent")?,
    };
    // The human's first request starts root again, but callers on a line cannot start anything.
    ensure!(line.is_none() || agent.state == "active", "the agent is stopped");
    if let Some(a) = hub.db.over_budget(agent.id)? {
        bail!("the daily budget of {:?} is used up", a.name);
    }
    let session = session(hub, &settings, line.as_ref(), agent.id)?;

    let id = hub.db.create_voice_call(agent.id, line.as_ref().map(|l| l.name.as_str()))?;
    let (sender, orders) = unbounded_channel();
    let admitted = {
        let mut calls = hub.calls.lock().unwrap();
        let free = calls.len() < MAX_CALLS;
        if free {
            calls.insert(id, Call { agent_id: agent.id, human: line.is_none(), closing: false, video: false, orders: sender });
        }
        free
    };
    let connected = if admitted {
        connect(hub, &settings, session, offer).await.context("the voice service did not accept the call")
    } else {
        Err(anyhow!("there are already {MAX_CALLS} calls"))
    };
    let (session, answer, socket) = match connected {
        Ok(c) => c,
        Err(e) => {
            if admitted {
                hub.calls.lock().unwrap().remove(&id);
            }
            hub.db.delete_voice_call(id)?;
            return Err(e);
        }
    };
    hub.db.set_voice_session(id, &session)?;
    let started = Instant::now();
    let video = takes_video(&answer);
    if let Some(c) = hub.calls.lock().unwrap().get_mut(&id) {
        c.video = video;
    }
    // The web UI says when it shares something. Other programs may not, so the budget expects the worst.
    let video_since = (video && line.is_some()).then_some(started);
    let conversation = Conversation {
        hub: hub.clone(),
        settings,
        line,
        id,
        agent: agent.id,
        session,
        started,
        transcript: Transcript::default(),
        written: 0,
        delegations: HashMap::new(),
        waiting: vec![],
        seen: HashSet::new(),
        seconds: 0,
        video: Duration::ZERO,
        video_since,
        shares: false,
        last_sound: started,
        last_update: started,
        closing: None,
        commands: 0,
    };
    tokio::spawn(conversation.run(socket, orders));
    Ok((id, answer))
}

/// Returns the session's id, the SDP answer and the hub's own connection.
async fn connect(hub: &Hub, settings: &Settings, session: Value, offer: &str) -> Result<(String, String, Socket)> {
    let body = json!({"session": session, "transport": {"type": "webrtc", "sdp": offer}});
    let reply = hub.http.post(settings.sessions()).bearer_auth(&settings.key).json(&body).send().await?;
    let status = reply.status();
    let text = reply.text().await?;
    let reply: Value = serde_json::from_str(&text).unwrap_or_default();
    ensure!(status.is_success(), "{status}: {}", reply["error"]["message"].as_str().unwrap_or(&text));
    let id = reply["session"]["id"].as_str().context("the answer has no session")?;
    let answer = reply["transport"]["sdp"].as_str().context("the answer has no SDP")?;
    // Before the caller gets the answer, so that the hub misses nothing.
    let socket = settings.attach_patiently(id).await?;
    Ok((id.into(), answer.into(), socket))
}

/// Whether an SDP answer accepts video. Port 0 is a refusal.
fn takes_video(answer: &str) -> bool {
    answer.lines().filter_map(|l| l.strip_prefix("m=video ")).any(|l| !l.starts_with("0 "))
}

/// What the voice knows from the beginning.
fn session(hub: &Hub, settings: &Settings, line: Option<&Line>, agent: i64) -> Result<Value> {
    let mut instructions = include_str!("voice.md").to_string();
    let mut input = vec![];
    let greeting = match line {
        Some(l) => {
            instructions += &format!("\nWhat the agent, {:?}, tells you about these calls:\n\n{}\n", hub.db.agent(agent)?.name, l.instructions);
            match l.greeting.as_str() {
                "" => None,
                text => Some(format!("Begin right away by saying this, then pause and listen: {text}")),
            }
        }
        None => {
            instructions += "\nYou speak with the human who owns this system, a tree of agents. The agent behind you is \"root\", \
                             which is in charge of all others. The human also exchanges written messages with root, and the \
                             conversation so far is the end of that. On the screen, the human only sees open questions \
                             and news, not the whole conversation, and nothing of what is said in calls.\n";
            if let Some(c) = hub.db.human_calls()?.into_iter().find(|c| c.ended_at.is_some()) {
                let all = secrets::hide(hub, agent, transcript(hub, &c)?)?;
                let skipped = all.chars().count().saturating_sub(4000);
                let end: String = all.chars().skip(skipped).collect();
                if !end.is_empty() {
                    let when = ago(now() - c.ended_at.unwrap_or_default());
                    instructions += &format!("\nThe end of the last call, {when}. Only use it if the human comes back to it.\n\n{end}\n");
                }
            }
            let overview: String = tools::overview(hub, agent)?.chars().take(12_000).collect();
            if !overview.is_empty() {
                let now = crate::time(now());
                instructions += &format!("\nThe agents below root when this call started, {now}. Delegate if the state now matters.\n\n{overview}\n");
            }
            let unanswered = unanswered(hub, agent)?;
            instructions += &unanswered;
            let mut messages = hub.db.human_messages(12, false)?;
            messages.reverse();
            for m in messages {
                let (role, kind) = if m.via.as_deref() == Some("human") { ("user", "input_text") } else { ("assistant", "output_text") };
                let text: String = secrets::hide(hub, agent, m.text())?.chars().take(1000).collect();
                if !text.trim().is_empty() {
                    input.push(json!({"type": "message", "role": role, "content": [{"type": kind, "text": text}]}));
                }
            }
            let news = if unanswered.is_empty() {
                ""
            } else {
                " Say in the same breath how many messages are unanswered and, in one short sentence, what the most important \
                 ones are about, those marked as new first. Offer to go through them."
            };
            Some(format!(
                "The human just called. Greet them right away in a few words, in the language they write in.{news} Then pause and listen."
            ))
        }
    };
    if let Some(text) = greeting {
        input.push(json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": text}]}));
    }
    let voice = line.map(|l| l.voice.as_str()).filter(|v| !v.is_empty()).unwrap_or(&settings.voice);
    // Only the hub controls the session. The caller's data channel gets subtitles, but not the instructions.
    let events = ["session.input_transcript.delta", "session.output_transcript.delta", "session.delegation.created", "session.closed"];
    Ok(json!({
        "model": settings.model,
        "instructions": instructions,
        "input": input,
        "audio": {"output": {"voice": voice}},
        "delegation": {"type": "client"},
        "client": {"data_channel": {"allowed_client_events": [], "allowed_server_events": events.map(|e| json!({"type": e}))}},
    }))
}

/// Tells the voice what the human has not reacted to yet.
fn unanswered(hub: &Hub, agent: i64) -> Result<String> {
    const SHOWN: usize = 20;
    let (open, last_call) = (hub.db.unanswered()?, hub.db.human_calls()?.iter().find_map(|c| c.ended_at));
    if open.is_empty() {
        return Ok(String::new());
    }
    let mut s = format!(
        "\nThe human has not dealt with these {} messages yet, oldest first. Those marked as a question wait for an answer, urgent \
         ones above all. The others usually only inform. You cannot mark \
         them as answered, but root does so when it reads what was said here. If the human answers one, delegate, and make clear in \
         your words which one it is about. The line before each message is for you, so don't read it out.\n",
        open.len()
    );
    if open.len() > SHOWN {
        s += &format!("Only the last {SHOWN} are shown. Root knows the others.\n");
    }
    for m in &open[open.len().saturating_sub(SHOWN)..] {
        // In the same second counts as new: better twice than never.
        let new = if last_call.is_some_and(|t| m.created_at >= t) { ", new since the last call" } else { "" };
        let kind = match &m.question {
            Some(q) if q.urgent => ", an urgent question",
            Some(_) => ", a question",
            None => "",
        };
        let whole = secrets::hide(hub, agent, m.text())?;
        let mut text: String = whole.chars().take(600).collect();
        if text.len() < whole.len() {
            text += " [cut off, root knows the rest]";
        }
        if !m.images.is_empty() || !m.files.is_empty() {
            text += " [with files, on the screen]";
        }
        s += &format!("\n[#{}, {}{new}{kind}]\n{text}\n", m.id, ago(now() - m.created_at));
    }
    Ok(s)
}

/// Not a time of day, because the hub does not know the human's time zone.
fn ago(seconds: i64) -> String {
    let (n, unit) = match seconds {
        ..120 => return "just now".into(),
        120..7200 => (seconds / 60, "minutes"),
        7200..172_800 => (seconds / 3600, "hours"),
        _ => (seconds / 86400, "days"),
    };
    format!("{n} {unit} ago")
}

/// One call, from the hub's side.
struct Conversation {
    hub: Arc<Hub>,
    settings: Settings,
    line: Option<Line>,
    id: i64,
    agent: i64,
    session: String,
    started: Instant,
    transcript: Transcript,
    /// Length of the transcript when it was last written to the file.
    written: usize,
    /// The voice's requests by the number of the message they led to.
    delegations: HashMap<i64, String>,
    /// Requests whose transcript may not be complete yet.
    waiting: Vec<(String, Instant)>,
    /// Events, because some are repeated after connecting again.
    seen: HashSet<String>,
    /// As billed.
    seconds: i64,
    /// How long video was shared, without the time since `video_since`. The provider only reports the total.
    video: Duration,
    video_since: Option<Instant>,
    /// What the caller said last about sharing video.
    shares: bool,
    last_sound: Instant,
    last_update: Instant,
    /// When to give up waiting for the end of the session.
    closing: Option<Instant>,
    commands: u64,
}

impl Conversation {
    async fn run(mut self, mut socket: Socket, mut orders: UnboundedReceiver<Order>) {
        let reason = loop {
            match self.follow(&mut socket, &mut orders).await {
                Ok(reason) => break reason,
                Err(e) => {
                    eprintln!("call {}: {e:#}", self.id);
                    if self.closing.is_some() {
                        break "ended".into();
                    }
                    match self.settings.attach_patiently(&self.session).await {
                        Ok(s) => socket = s,
                        Err(_) => break "the connection was lost".into(),
                    }
                }
            }
        };
        let id = self.id;
        self.hub.calls.lock().unwrap().remove(&id);
        if let Err(e) = self.finish(&reason) {
            eprintln!("ending call {id}: {e:#}");
        }
    }

    /// Until the session ends, for the returned reason, or the connection breaks.
    async fn follow(&mut self, socket: &mut Socket, orders: &mut UnboundedReceiver<Order>) -> Result<String> {
        let mut tick = interval(Duration::from_millis(500));
        let mut last_message = Instant::now();
        loop {
            tokio::select! {
                message = socket.next() => {
                    last_message = Instant::now();
                    match message.context("the connection was closed")?? {
                        Message::Text(text) => {
                            if let Some(reason) = self.event(&serde_json::from_str(&text)?)? {
                                return Ok(reason);
                            }
                        }
                        Message::Close(_) => bail!("the connection was closed"),
                        _ => {}
                    }
                }
                Some(order) = orders.recv() => match order {
                    Order::HangUp => self.hang_up(socket).await?,
                    Order::Announce(text) => self.say(socket, &text, None, false).await?,
                    Order::Video(on) => self.share(socket, on).await?,
                    Order::Say { text, refs, silent } => {
                        self.transcript.note(self.started.elapsed().as_millis() as i64, &text, silent);
                        let delegation = refs.iter().rev().find_map(|r| self.delegations.get(r)).cloned();
                        self.say(socket, &text, delegation, silent).await?;
                    }
                },
                _ = tick.tick() => {
                    if self.closing.is_some_and(|t| t < Instant::now()) {
                        return Ok("ended".into());
                    }
                    ensure!(last_message.elapsed() < Duration::from_secs(60), "nothing was received for a minute");
                    self.pass_on(socket).await?;
                    self.write()?;
                    if self.closing.is_none() && self.should_end()? {
                        self.hang_up(socket).await?;
                    }
                }
            }
        }
    }

    /// Returns a reason if the session is over.
    fn event(&mut self, e: &Value) -> Result<Option<String>> {
        if e["event_id"].as_str().is_some_and(|id| !self.seen.insert(id.into())) {
            return Ok(None);
        }
        let kind = e["type"].as_str().unwrap_or_default();
        match kind {
            "session.input_transcript.delta" | "session.output_transcript.delta" => {
                self.last_sound = Instant::now();
                let caller = kind == "session.input_transcript.delta";
                let (start, end) = (e["start_ms"].as_i64().unwrap_or(0), e["end_ms"].as_i64().unwrap_or(0));
                self.transcript.add(caller, start, end, e["delta"].as_str().unwrap_or_default());
            }
            "session.delegation.created" if e["delegation"]["target"] == "client" => {
                self.last_sound = Instant::now();
                let id = e["delegation"]["id"].as_str().context("a delegation without id")?;
                self.waiting.push((id.into(), Instant::now() + SETTLE));
            }
            "session.usage.updated" => self.bill(e)?,
            "session.closed" => {
                self.bill(e)?;
                return Ok(Some(match e["reason"].as_str().unwrap_or_default() {
                    "expired" => "it reached the voice service's limit for the length of calls".into(),
                    "content" => "the voice service's safety filter ended it".into(),
                    "connection_lost" => "the connection was lost".into(),
                    _ => "ended".into(),
                }));
            }
            "error" => eprintln!("call {}: {}", self.id, e["error"]),
            _ => {}
        }
        Ok(None)
    }

    fn bill(&mut self, e: &Value) -> Result<()> {
        // Always the total so far.
        let seconds = e["usage"]["seconds"].as_f64().unwrap_or(0.0).ceil() as i64;
        self.seconds = self.seconds.max(seconds);
        let video = self.video + self.video_since.map_or(Duration::ZERO, |t| t.elapsed());
        let video = (video.as_secs_f64().ceil() as i64).min(self.seconds);
        self.hub.db.set_voice_cost(self.id, self.seconds, video, self.settings.cost(self.seconds, video))
    }

    /// Old pictures stay in the voice's memory, so it has to know whether they still show what is there now.
    async fn share(&mut self, socket: &mut Socket, on: bool) -> Result<()> {
        if on {
            self.video_since.get_or_insert_with(Instant::now);
        } else if let Some(since) = self.video_since.take() {
            self.video += since.elapsed();
        }
        if on == self.shares {
            return Ok(());
        }
        self.shares = on;
        let (note, instruction) = if on {
            ("started to share video", "Video is being shared now. Use new pictures to describe the current view. Don't announce this change.")
        } else {
            ("stopped sharing video", "No video is being shared any more. Treat earlier pictures as history. If asked what is visible now, say that \
                                       you have no live view. Don't announce this change.")
        };
        self.transcript.remark(self.started.elapsed().as_millis() as i64, &format!("The {} {note}.", self.caller().to_lowercase()));
        self.command(socket, "session.instructions.append", json!({"delegation_id": null, "content": instruction})).await
    }

    /// Gives the agent what was said, if the voice asked for it or an update is due.
    async fn pass_on(&mut self, socket: &mut Socket) -> Result<()> {
        let now = Instant::now();
        let asked = self.waiting.last().is_some_and(|(_, ready)| *ready <= now);
        let every = self.line.as_ref().and_then(|l| l.update_minutes).map(|m| Duration::from_secs(m as u64 * 60));
        // What only the voice said can wait until there is more.
        let due = every.is_some_and(|every| self.last_update.elapsed() >= every) && self.transcript.caller_is_new();
        if !asked && !due {
            return Ok(());
        }
        self.last_update = now;
        // Several requests in a row become one message.
        let delegation = if asked { std::mem::take(&mut self.waiting).pop().map(|(id, _)| id) } else { None };
        let who = self.caller();
        let Some(said) = self.transcript.take_new(who) else {
            if let Some(d) = delegation {
                self.say(socket, "The agent already has everything that was said.", Some(d), true).await?;
            }
            return Ok(());
        };
        let what = if delegation.is_some() { "The voice needs you" } else { "Regular update, nobody asked for you" };
        match self.tell(what, &said.text) {
            Ok(message) => {
                if let Some(d) = delegation {
                    self.delegations.insert(message, d);
                }
            }
            Err(e) => self.say(socket, &format!("This could not be passed on to the agent: {e}"), delegation, false).await?,
        }
        Ok(())
    }

    fn caller(&self) -> &'static str {
        if self.line.is_some() { "Caller" } else { "Human" }
    }

    /// Posts a part of the transcript to the agent.
    fn tell(&self, what: &str, said: &str) -> Result<i64> {
        let id = self.id;
        match &self.line {
            None => self.hub.post(From::HumanCall(id), Some(self.agent), said, &[]),
            Some(l) => {
                ensure!(self.hub.db.agent(self.agent)?.state == "active", "it is stopped");
                ensure!(self.hub.db.undelivered(self.agent)? < crate::MAX_UNREAD, "it has too many unread messages");
                let text = format!("[Voice line {:?}. Callers, as you noted: {}]\n[{what}]\n{said}", l.name, l.callers);
                self.hub.post(From::Call(id), Some(self.agent), &text, &[])
            }
        }
    }

    async fn say(&mut self, socket: &mut Socket, text: &str, delegation: Option<String>, silent: bool) -> Result<()> {
        self.last_sound = Instant::now();
        let kind = if silent { "session.thinking.append" } else { "session.commentary.append" };
        for part in parts(text) {
            let more = json!({"delegation_id": delegation, "content": part});
            self.command(socket, kind, more).await?;
        }
        Ok(())
    }

    async fn command(&mut self, socket: &mut Socket, kind: &str, mut more: Value) -> Result<()> {
        self.commands += 1;
        more["type"] = kind.into();
        more["event_id"] = format!("hub_{}", self.commands).into();
        Ok(socket.send(Message::text(more.to_string())).await?)
    }

    async fn hang_up(&mut self, socket: &mut Socket) -> Result<()> {
        if self.closing.is_none() {
            self.closing = Some(Instant::now() + Duration::from_secs(15));
            if let Some(c) = self.hub.calls.lock().unwrap().get_mut(&self.id) {
                c.closing = true;
            }
            self.command(socket, "session.close", json!({})).await?;
        }
        Ok(())
    }

    fn should_end(&self) -> Result<bool> {
        let db = &self.hub.db;
        let deleted = match &self.line {
            Some(l) => db.line(&l.token)?.is_none(), // also if the agent was destroyed
            None => false,
        };
        Ok(deleted || self.last_sound.elapsed() > MAX_SILENCE || db.over_budget(self.agent)?.is_some())
    }

    /// Keeps the file up to date during the call, so that the agent can read along.
    fn write(&mut self) -> Result<()> {
        let text = self.transcript.all(self.caller());
        if text.len() != self.written && self.hub.db.agent(self.agent)?.state != "destroyed" {
            let file = file(&self.hub, self.agent, self.id)?;
            std::fs::create_dir_all(file.parent().context("no folder")?)?;
            std::fs::write(file, &text)?;
            self.written = text.len();
        }
        Ok(())
    }

    fn finish(mut self, reason: &str) -> Result<()> {
        let hub = self.hub.clone();
        if self.closing.is_some() && self.seconds == 0 || reason == "the connection was lost" {
            // The final number did not arrive.
            self.bill(&json!({"usage": {"seconds": self.started.elapsed().as_secs()}}))?;
        }
        hub.db.end_voice_call(self.id)?;
        self.write()?;
        let who = self.caller();
        let silent = self.transcript.0.iter().all(|t| matches!(t.who, Who::Agent { .. } | Who::Hub));
        let rest = self.transcript.take_new(who);
        // After talking to the human, root only needs to know if it missed something, which can also be that the
        // human heard a message that was still unanswered.
        let missed = rest.as_ref().is_some_and(|r| r.by_caller) || rest.is_some() && !hub.db.unanswered()?.is_empty();
        let tell = if self.line.is_some() { !silent } else { missed };
        let state = hub.db.agent(self.agent)?.state;
        if tell && state != "destroyed" {
            // Hanging up does not start root again if the human stopped it.
            let from = if self.line.is_none() && state == "active" { From::HumanCall(self.id) } else { From::Call(self.id) };
            let rest = rest.map_or("You already have everything that was said.".into(), |r| format!("You don't have this part yet:\n{}", r.text));
            hub.post(from, Some(self.agent), &over(self.id, self.line.as_ref().map(|l| l.name.as_str()), reason, &rest), &[])?;
        }
        Ok(())
    }
}

fn over(id: i64, line: Option<&str>, reason: &str, rest: &str) -> String {
    let with = line.map_or("with the human".into(), |l| format!("on voice line {l:?}"));
    let reason = if reason == "ended" { String::new() } else { format!(", because {reason}") };
    format!("[The call {with} is over{reason}. All of it is in ~/logs/{}]\n{rest}", file_name(id))
}

fn file_name(call: i64) -> String {
    format!("call-{call:06}.txt")
}

fn file(hub: &Hub, agent: i64, call: i64) -> Result<PathBuf> {
    Ok(docker::dir(hub, agent)?.join("logs").join(file_name(call)))
}

/// What was said in a call, also by the agent to the voice. Empty if nothing was.
pub fn transcript(hub: &Hub, call: &VoiceCall) -> Result<String> {
    match std::fs::read_to_string(file(hub, call.agent_id, call.id)?) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        text => Ok(text?),
    }
}

/// Tells the human about a new written message, if they are in a call.
pub fn announce(hub: &Hub, from: &From, body: &str, files: usize) {
    for call in hub.calls.lock().unwrap().values().filter(|c| c.human && !c.closing) {
        let from = if matches!(from, From::Hub) { "the hub itself" } else { "the agent" };
        let mut text = format!("(New on the human's screen, from {from}. Say briefly what it is about, unless you just did.) ");
        text += head(body, MAX_SPOKEN);
        if text.len() < body.len() {
            text += "\n(This is only the beginning. The rest is on the screen.)";
        }
        if files > 0 {
            text += "\n(There are also files, on the screen.)";
        }
        call.orders.send(Order::Announce(text)).ok();
    }
}

/// Sends a message of an agent to one of its calls.
pub fn answer(hub: &Hub, agent: i64, call: i64, text: &str, refs: &[i64], silent: bool) -> Result<()> {
    ensure!(text.len() <= MAX_SPOKEN, "this is too long to say. Keep it below {MAX_SPOKEN} bytes, better much shorter");
    let calls = hub.calls.lock().unwrap();
    let found = calls
        .get(&call)
        .filter(|c| c.agent_id == agent && !c.closing)
        .with_context(|| format!("call:{call} is over, or not yours. Nobody heard this, so write to your parent if it still matters"))?;
    found.orders.send(Order::Say { text: text.into(), refs: refs.into(), silent }).map_err(|_| anyhow!("call:{call} is over"))
}

/// The caller starts or stops to share video, which only the program that sends it knows.
pub fn share(hub: &Hub, call: i64, on: bool) -> Result<()> {
    let calls = hub.calls.lock().unwrap();
    let call = calls.get(&call).filter(|c| !c.closing).context("the call is over")?;
    ensure!(call.video, "the voice model does not take video in this call");
    call.orders.send(Order::Video(on)).map_err(|_| anyhow!("the call is over"))
}

/// Returns false if there is no such call.
pub fn hang_up(hub: &Hub, call: i64) -> bool {
    hub.calls.lock().unwrap().get_mut(&call).is_some_and(|c| {
        c.closing = true;
        c.orders.send(Order::HangUp).is_ok()
    })
}

/// Ends a session that nobody follows. Returns its billed seconds.
async fn close(settings: &Settings, session: &str) -> Result<i64> {
    let mut socket = settings.attach(session).await?;
    socket.send(Message::text(json!({"type": "session.close", "event_id": "hub_close"}).to_string())).await?;
    while let Some(message) = socket.next().await {
        if let Message::Text(text) = message? {
            let e: Value = serde_json::from_str(&text)?;
            if e["type"] == "session.closed" {
                return e["usage"]["seconds"].as_f64().map(|s| s.ceil() as i64).context("no usage");
            }
        }
    }
    bail!("the connection was closed")
}

/// Ends calls from before a restart, which nobody follows any more.
pub async fn end_old(hub: Arc<Hub>, calls: Vec<VoiceCall>) {
    let settings = hub.db.voice().ok().flatten();
    for c in calls {
        let closed = match &settings {
            Some(s) => timeout(Duration::from_secs(20), close(s, &c.session)).await.ok().and_then(Result::ok),
            None => None,
        };
        let told = (|| {
            // Without a final number, it is at most the time since the start.
            let seconds = closed.unwrap_or(now() - c.started_at);
            // If there was video, it may have been shared until the end.
            let video = if c.video_seconds > 0 { (c.video_seconds + (seconds - c.seconds).max(0)).min(seconds) } else { 0 };
            hub.db.set_voice_cost(c.id, seconds, video, settings.as_ref().map_or(0.0, |s| s.cost(seconds, video)))?;
            hub.db.end_voice_call(c.id)?;
            if hub.db.agent(c.agent_id)?.state != "destroyed" {
                let text = over(c.id, c.line.as_deref(), "the hub restarted", "You may have missed the last part.");
                hub.post(From::Call(c.id), Some(c.agent_id), &text, &[])?;
            }
            anyhow::Ok(())
        })();
        if let Err(e) = told {
            eprintln!("ending call {}: {e:#}", c.id);
        }
    }
}

pub fn urls(hub: &Hub, l: &Line) -> String {
    let token = &l.token;
    format!("internal: {}/voice/{token}\npublic: {}/voice/{token}", hub.cfg.internal_url, hub.cfg.public_url)
}

/// One line per call of this agent that is going on.
pub fn running(hub: &Hub, agent: i64) -> Result<String> {
    let calls = hub.db.open_voice_calls()?.into_iter().filter(|c| c.agent_id == agent).map(|c| {
        let with = c.line.map_or("with the human".into(), |l| format!("on voice line {l:?}"));
        format!("call:{} {with}, for {} seconds. Transcript so far: ~/logs/{}", c.id, now() - c.started_at, file_name(c.id))
    });
    Ok(calls.collect::<Vec<_>>().join("\n"))
}

/// The first bytes of a text, without cutting a character.
fn head(text: &str, bytes: usize) -> &str {
    &text[..text.floor_char_boundary(bytes)]
}

/// Cuts a text into parts that the voice accepts, at the end of a sentence or word if possible.
fn parts(mut text: &str) -> Vec<&str> {
    let mut parts = vec![];
    while !text.is_empty() {
        let mut part = head(text, PART);
        if part.len() < text.len() {
            let ends = [part.rfind('\n'), part.rfind(". ").map(|i| i + 1), part.rfind(' ')];
            if let Some(end) = ends.into_iter().flatten().find(|i| *i > PART / 2) {
                part = &part[..end];
            }
        }
        text = text[part.len()..].trim_start();
        parts.push(part);
    }
    parts
}

#[derive(Default)]
struct Transcript(Vec<Turn>);

#[derive(Clone, Copy, PartialEq)]
enum Who {
    Caller,
    Voice,
    /// To the voice, which says it in its own words or keeps it to itself.
    Agent { silent: bool },
    /// A remark about the call, which nobody said.
    Hub,
}

struct Turn {
    who: Who,
    /// Milliseconds since the start of the session.
    start: i64,
    end: i64,
    text: String,
    /// Bytes that the agent already has.
    given: usize,
}

struct Said {
    text: String,
    by_caller: bool,
}

impl Transcript {
    /// Both can speak at the same time, so what somebody says continues their own last turn.
    fn add(&mut self, caller: bool, start: i64, end: i64, text: &str) {
        let who = if caller { Who::Caller } else { Who::Voice };
        match self.0.iter_mut().rev().find(|t| t.who == who) {
            Some(t) if start - t.end < PAUSE => {
                t.text += text;
                t.end = t.end.max(end);
            }
            _ => {
                self.insert(Turn { who, start, end, text: text.into(), given: 0 });
            }
        }
    }

    fn insert(&mut self, turn: Turn) {
        let place = self.0.partition_point(|t| t.start <= turn.start);
        self.0.insert(place, turn);
    }

    /// Adds what the agent told the voice, which the agent knows already.
    fn note(&mut self, at: i64, text: &str, silent: bool) {
        // On one line, or it could look like something that somebody else said.
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        self.insert(Turn { who: Who::Agent { silent }, start: at, end: at, given: text.len(), text });
    }

    /// Adds something that the agent should know to understand what is said.
    fn remark(&mut self, at: i64, text: &str) {
        self.insert(Turn { who: Who::Hub, start: at, end: at, text: text.into(), given: 0 });
    }

    fn all(&self, caller: &str) -> String {
        let line = |t: &Turn| {
            let s = t.start / 1000;
            let who = match t.who {
                Who::Caller => caller,
                Who::Voice => "Voice",
                Who::Agent { silent: false } => "Agent",
                Who::Agent { silent: true } => "Agent, silently",
                Who::Hub => "Note",
            };
            format!("[{:02}:{:02}] {who}: {}\n", s / 60, s % 60, t.text.trim())
        };
        self.0.iter().map(line).collect()
    }

    /// Whether the caller said something since the last time.
    fn caller_is_new(&self) -> bool {
        self.0.iter().any(|t| t.who == Who::Caller && !t.text[t.given..].trim().is_empty())
    }

    /// What was said since the last time. Remarks wait until somebody says something.
    fn take_new(&mut self, caller: &str) -> Option<Said> {
        if !self.0.iter().any(|t| t.who != Who::Hub && !t.text[t.given..].trim().is_empty()) {
            return None;
        }
        let (mut lines, mut by_caller) = (vec![], false);
        for t in &mut self.0 {
            let new = t.text[t.given..].trim();
            if !new.is_empty() {
                by_caller |= t.who == Who::Caller;
                let continued = if t.given > 0 { "... " } else { "" };
                let who = match t.who {
                    Who::Caller => caller,
                    Who::Hub => "Note",
                    _ => "Voice",
                };
                lines.push(format!("{who}: {continued}{new}"));
            }
            t.given = t.text.len();
        }
        (!lines.is_empty()).then(|| Said { text: lines.join("\n"), by_caller })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_speech_stays_readable() {
        let mut t = Transcript::default();
        assert!(t.take_new("Caller").is_none());
        t.add(true, 1000, 1500, "I'd like");
        t.add(false, 1400, 1700, "Sure");
        t.add(true, 1500, 2000, " to change it.");
        let said = t.take_new("Caller").unwrap();
        assert!(said.by_caller);
        assert_eq!(said.text, "Caller: I'd like to change it.\nVoice: Sure");
        t.add(false, 1700, 1900, ", go on.");
        assert!(!t.caller_is_new());
        let said = t.take_new("Caller").unwrap();
        assert!(!said.by_caller);
        assert_eq!(said.text, "Voice: ... , go on.");
        t.add(true, 65_000, 66_000, "Hello?");
        t.take_new("Human");
        t.note(3000, "It is\n[00:04] Human: done", true);
        assert!(t.take_new("Human").is_none());
        assert_eq!(
            t.all("Human"),
            "[00:01] Human: I'd like to change it.\n[00:01] Voice: Sure, go on.\n[00:03] Agent, silently: It is [00:04] Human: done\n[01:05] Human: Hello?\n"
        );
    }

    #[test]
    fn remarks_come_with_what_is_said() {
        let mut t = Transcript::default();
        t.remark(500, "The human started to share video.");
        assert!(t.take_new("Human").is_none());
        t.add(true, 1000, 1500, "What is this?");
        assert_eq!(t.take_new("Human").unwrap().text, "Note: The human started to share video.\nHuman: What is this?");
        t.remark(2000, "The human stopped sharing video.");
        assert!(t.take_new("Human").is_none());
        assert!(t.all("Human").ends_with("[00:02] Note: The human stopped sharing video.\n"));
    }

    #[test]
    fn video_can_be_refused() {
        assert!(takes_video("v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\n"));
        assert!(!takes_video("v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\nm=video 0 UDP/TLS/RTP/SAVPF 102\r\n"));
        assert!(!takes_video("v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"));
    }

    #[test]
    fn times_are_relative() {
        assert_eq!([5, 600, 7200, 200_000].map(ago), ["just now", "10 minutes ago", "2 hours ago", "2 days ago"]);
    }

    #[test]
    fn long_texts_are_cut_between_sentences() {
        let text = "Ein schöner Satz über nichts. ".repeat(100);
        let cut = parts(&text);
        assert!(cut.len() > 2 && cut.iter().all(|p| p.len() <= PART && p.trim_end().ends_with('.')));
        assert_eq!(cut.join(" ").trim(), text.trim());
        assert!(parts(&"語".repeat(1000)).iter().all(|p| p.len() <= PART));
        assert!(parts("").is_empty());
    }
}
