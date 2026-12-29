//! A Team on a real SQLite mailbox with real event loops. The test decides when
//! a turn starts, how it ends and when the agent answers a Stop.

// Each test crate that includes this file uses a part of it.
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::slice::from_ref;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use aionui_ai_agent::agent_task::AgentInstance;
use aionui_ai_agent::types::BuildTaskOptions;
use aionui_ai_agent::{AgentError, IWorkerTaskManager};
use aionui_api_types::{TeamPauseOutcome, WebSocketMessage};
use aionui_common::{AgentKillReason, TimestampMs, now_ms};
use aionui_db::models::{MessageRow, TeamRow};
use aionui_db::{Database, ITeamRepository, SqliteTeamRepository, init_database_memory};
use aionui_realtime::EventBroadcaster;
use aionui_team::event_loop::AgentLoopContext;
use aionui_team::ports::{
    AgentTurnCancellationPort, AgentTurnExecutionError, AgentTurnExecutionPort, AgentTurnInput, AgentTurnOutcome,
    AgentTurnRequest, AgentTurnSource, AgentTurnStarted, AgentTurnStatus,
};
use aionui_team::service::TeamSessionService;
use aionui_team::types::Team;
use aionui_team::{MailboxMessageType, TeamAgent, TeamError, TeamProjectionMessageStore, TeamSession, TeammateRole};
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

pub const TEAM: &str = "team-stop";
pub const USER: &str = "user-stop";
pub const LEAD: &str = "lead-1";
pub const MEMBER: &str = "worker-1";
/// Long enough for a loop that has work: it takes a few milliseconds.
pub const QUIET: Duration = Duration::from_millis(250);
pub const PATIENCE: Duration = Duration::from_secs(5);

pub type TurnEnd = Result<AgentTurnStatus, AgentTurnExecutionError>;

/// The first heading of the rules that come with an agent's first message.
pub const RULES: &str = "## Team Governance";

/// One turn that the event loop asked for.
pub struct Turn {
    pub id: String,
    pub content: String,
    pub message_ids: Vec<String>,
    pub files: Vec<String>,
    start: Option<oneshot::Sender<()>>,
    started: Option<oneshot::Receiver<()>>,
    /// How the turn ends, and what then became of its messages.
    end: oneshot::Sender<(TurnEnd, AgentTurnInput)>,
}

impl Turn {
    pub fn begin(&mut self) {
        self.start.take().unwrap().send(()).unwrap();
    }

    pub async fn has_started(&mut self) {
        let started = self.started.take().unwrap();
        tokio::time::timeout(PATIENCE, started).await.unwrap().unwrap();
    }

    pub async fn run(&mut self) {
        self.begin();
        self.has_started().await;
    }

    pub fn end(self, end: TurnEnd) {
        self.end.send((end, AgentTurnInput::Kept)).unwrap();
    }

    pub fn complete(self) {
        self.end(Ok(AgentTurnStatus::Completed));
    }

    /// As Aelix ends a turn that is stopped before its first answer.
    pub fn forget(self) {
        let end = (Ok(AgentTurnStatus::Completed), AgentTurnInput::Uncertain);
        self.end.send(end).unwrap();
    }

    /// The turn fails by itself, for example because of the model provider.
    pub fn fail(self, input: AgentTurnInput) {
        self.end.send((Ok(AgentTurnStatus::Failed), input)).unwrap();
    }
}

/// A cancellation that waits for the agent's answer.
pub struct Cancel {
    pub turn_id: String,
    answer: oneshot::Sender<Result<(), AgentTurnExecutionError>>,
}

impl Cancel {
    pub fn accept(self) {
        self.answer.send(Ok(())).unwrap();
    }

    pub fn refuse(self) {
        self.answer.send(Err(failed("agent is gone"))).unwrap();
    }
}

pub fn failed(reason: &str) -> AgentTurnExecutionError {
    AgentTurnExecutionError::Failed { reason: reason.into() }
}

pub struct Ports {
    turns: HashMap<String, mpsc::UnboundedSender<Turn>>,
    cancels: mpsc::UnboundedSender<Cancel>,
    turn_count: AtomicUsize,
}

#[async_trait]
impl AgentTurnExecutionPort for Ports {
    async fn run_agent_turn(&self, request: AgentTurnRequest) -> Result<AgentTurnOutcome, AgentTurnExecutionError> {
        let turn_id = format!("turn-{}", self.turn_count.fetch_add(1, Ordering::SeqCst) + 1);
        let (start_tx, start_rx) = oneshot::channel();
        let (started_tx, started_rx) = oneshot::channel();
        let (end_tx, end_rx) = oneshot::channel();
        let AgentTurnSource::Mailbox { unread_message_ids, .. } = request.source;
        self.turns[&request.slot_id]
            .send(Turn {
                id: turn_id.clone(),
                content: request.content,
                message_ids: unread_message_ids,
                files: request.files,
                start: Some(start_tx),
                started: Some(started_rx),
                end: end_tx,
            })
            .ok();
        if start_rx.await.is_ok() {
            let on_started = request.on_started.unwrap();
            on_started(AgentTurnStarted {
                team_run_id: request.team_run_id,
                slot_id: request.slot_id,
                role: request.role,
                conversation_id: request.conversation_id.clone(),
                turn_id: turn_id.clone(),
            })
            .await;
            started_tx.send(()).ok();
        }
        let completed = (Ok(AgentTurnStatus::Completed), AgentTurnInput::Kept);
        let (end, input) = end_rx.await.unwrap_or(completed);
        Ok(AgentTurnOutcome {
            conversation_id: request.conversation_id,
            turn_id,
            status: end?,
            runtime: None,
            input,
        })
    }
}

#[async_trait]
impl AgentTurnCancellationPort for Ports {
    async fn cancel_agent_turn(&self, _: &str, _: &str, turn_id: &str) -> Result<(), AgentTurnExecutionError> {
        let (answer, answered) = oneshot::channel();
        self.cancels
            .send(Cancel {
                turn_id: turn_id.into(),
                answer,
            })
            .ok();
        answered.await.unwrap()
    }
}

pub struct NoTasks;

#[async_trait]
impl IWorkerTaskManager for NoTasks {
    fn get_task(&self, _: &str) -> Option<AgentInstance> {
        None
    }
    async fn get_or_build_task(&self, _: &str, _: BuildTaskOptions) -> Result<AgentInstance, AgentError> {
        Err(AgentError::internal("no agents in this test"))
    }
    fn kill(&self, _: &str, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
    fn kill_and_wait(
        &self,
        _: &str,
        _: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }
    async fn clear(&self) {}
    fn active_count(&self) -> usize {
        0
    }
    fn collect_idle(&self, _: TimestampMs) -> Vec<String> {
        Vec::new()
    }
}

pub struct NoProjections;

#[async_trait]
impl TeamProjectionMessageStore for NoProjections {
    fn mint_message_id(&self) -> String {
        aionui_common::generate_id()
    }
    async fn find_projected_message(&self, _: &str, _: &str, _: &str) -> Result<Option<MessageRow>, TeamError> {
        Ok(None)
    }
    async fn insert_projected_message(&self, _: &MessageRow) -> Result<(), TeamError> {
        Ok(())
    }
}

#[derive(Default)]
pub struct Events(Mutex<Vec<WebSocketMessage<Value>>>);

impl EventBroadcaster for Events {
    fn broadcast(&self, event: WebSocketMessage<Value>) {
        self.0.lock().unwrap().push(event);
    }
}

pub fn agent(slot_id: &str, role: TeammateRole) -> TeamAgent {
    TeamAgent {
        slot_id: slot_id.into(),
        name: slot_id.into(),
        role,
        conversation_id: format!("conv-{slot_id}"),
        backend: "acp".into(),
        model: "default".into(),
        assistant_id: None,
        status: None,
        conversation_type: None,
        cli_path: None,
    }
}

/// A running team whose turns and cancellations the test answers.
pub struct Stage {
    pub db: Database,
    pub session: Arc<TeamSession>,
    events: Arc<Events>,
    turns: HashMap<String, mpsc::UnboundedReceiver<Turn>>,
    cancels: mpsc::UnboundedReceiver<Cancel>,
}

impl Stage {
    pub async fn new() -> Self {
        Self::create(init_database_memory().await.unwrap()).await
    }

    pub async fn create(db: Database) -> Self {
        SqliteTeamRepository::new(db.pool().clone())
            .create_team(&TeamRow {
                id: TEAM.into(),
                user_id: USER.into(),
                name: "Stop".into(),
                workspace: String::new(),
                workspace_mode: "shared".into(),
                agents: "[]".into(),
                lead_agent_id: Some(LEAD.into()),
                session_mode: None,
                aelix_permission_mode: None,
                agents_version: "1.0.1".into(),
                created_at: now_ms(),
                updated_at: now_ms(),
                project_id: None,
                folder_id: None,
            })
            .await
            .unwrap();
        Self::open(db).await
    }

    pub async fn open(db: Database) -> Self {
        let agents = vec![agent(LEAD, TeammateRole::Lead), agent(MEMBER, TeammateRole::Teammate)];
        let events = Arc::new(Events::default());
        let (cancel_tx, cancels) = mpsc::unbounded_channel();
        let (senders, turns): (HashMap<_, _>, HashMap<_, _>) = agents
            .iter()
            .map(|agent| {
                let (tx, rx) = mpsc::unbounded_channel();
                ((agent.slot_id.clone(), tx), (agent.slot_id.clone(), rx))
            })
            .unzip();
        let ports = Arc::new(Ports {
            turns: senders,
            cancels: cancel_tx,
            turn_count: AtomicUsize::new(0),
        });
        let session = TeamSession::start(
            Team {
                id: TEAM.into(),
                name: "Stop".into(),
                workspace: String::new(),
                agents: agents.clone(),
                lead_agent_id: Some(LEAD.into()),
                created_at: 1,
                updated_at: 1,
            },
            Arc::new(SqliteTeamRepository::new(db.pool().clone())),
            events.clone(),
            Arc::new(PathBuf::from("unused")),
            Arc::new(NoTasks),
            ports.clone(),
            ports,
            Arc::new(NoProjections),
            USER.into(),
            Weak::<TeamSessionService>::new(),
        )
        .await
        .unwrap();
        let session = Arc::new(session);
        for agent in &agents {
            let context = AgentLoopContext {
                team_id: TEAM.into(),
                slot_id: agent.slot_id.clone(),
                user_id: USER.into(),
                session: session.clone(),
                scheduler: session.scheduler().clone(),
                mailbox: session.mailbox().clone(),
                turn_port: session.turn_port().clone(),
                registry: session.event_loops().clone(),
            };
            session.event_loops().spawn(&agent.slot_id, context).unwrap();
        }
        Self {
            db,
            session,
            events,
            turns,
            cancels,
        }
    }

    pub async fn send(&self, slot_id: &str, content: &str) -> String {
        let sent = self.session.send_message_to_agent(slot_id, content, None).await;
        sent.unwrap().message_id
    }

    /// A message of the lead that nobody has enqueued, as after a restart.
    pub async fn leave_in_mailbox(&self, slot_id: &str, content: &str) -> String {
        let mailbox = self.session.mailbox();
        let message = mailbox.write(TEAM, slot_id, LEAD, MailboxMessageType::Message, content, None);
        message.await.unwrap().id
    }

    pub async fn turn(&mut self, slot_id: &str) -> Turn {
        let turns = self.turns.get_mut(slot_id).unwrap();
        let turn = tokio::time::timeout(PATIENCE, turns.recv()).await;
        turn.unwrap_or_else(|_| panic!("{slot_id} got no turn")).unwrap()
    }

    /// Sends a message and lets the agent begin with it.
    pub async fn work_on(&mut self, slot_id: &str, content: &str) -> (String, Turn) {
        let message_id = self.send(slot_id, content).await;
        let mut turn = self.turn(slot_id).await;
        assert_eq!(turn.message_ids, from_ref(&message_id));
        turn.run().await;
        (message_id, turn)
    }

    /// Completes the next turn, which must deliver exactly `message_ids`.
    pub async fn expect_turn(&mut self, slot_id: &str, message_ids: &[&String]) -> String {
        let mut turn = self.turn(slot_id).await;
        assert_eq!(turn.message_ids.iter().collect::<Vec<_>>(), message_ids);
        turn.run().await;
        let content = turn.content.clone();
        turn.complete();
        content
    }

    /// Completes the lead's turns until it has heard enough. Returns all of it.
    pub async fn notices_until(&mut self, is_complete: impl Fn(&str) -> bool) -> String {
        let mut notices = String::new();
        while !is_complete(&notices) {
            let mut turn = self.turn(LEAD).await;
            turn.run().await;
            notices.push_str(&turn.content);
            turn.complete();
        }
        notices
    }

    pub async fn expect_quiet(&mut self, slot_id: &str) {
        let turns = self.turns.get_mut(slot_id).unwrap();
        if let Ok(turn) = tokio::time::timeout(QUIET, turns.recv()).await {
            panic!("{slot_id} got a turn that nobody asked for: {}", turn.unwrap().content);
        }
    }

    /// Presses Stop. The result comes when the test has answered the cancel.
    pub fn stop(&self, slot_id: &str) -> JoinHandle<Result<TeamPauseOutcome, TeamError>> {
        let session = self.session.clone();
        let slot_id = slot_id.to_owned();
        tokio::spawn(async move { session.pause_agent(&slot_id, None, Some("user_stop".into())).await })
    }

    pub async fn cancel(&mut self) -> Cancel {
        let cancel = tokio::time::timeout(PATIENCE, self.cancels.recv()).await;
        cancel.expect("the agent got no cancellation").unwrap()
    }

    /// Stops a running turn as the agent usually takes it.
    pub async fn stop_running(&mut self, slot_id: &str, turn: Turn) {
        let stop = self.stop(slot_id);
        let cancel = self.cancel().await;
        assert_eq!(cancel.turn_id, turn.id);
        cancel.accept();
        assert_eq!(stop.await.unwrap().unwrap(), TeamPauseOutcome::Stopped);
        turn.complete();
    }

    pub async fn unread(&self, slot_id: &str) -> Vec<String> {
        let unread = self.session.mailbox().peek_unread(TEAM, slot_id).await.unwrap();
        unread.into_iter().map(|message| message.id).collect()
    }

    /// The value of the `read` column: 0 for unread, 2 in a turn, 1 after it.
    pub async fn read_state(&self, message_id: &str) -> i64 {
        let state = sqlx::query_scalar("SELECT read FROM mailbox WHERE id = ?");
        state.bind(message_id).fetch_one(self.db.pool()).await.unwrap()
    }

    pub async fn wait_until_read(&self, message_id: &str) {
        let read = async {
            while self.read_state(message_id).await != 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let read = tokio::time::timeout(PATIENCE, read).await;
        read.expect("the message is not marked read");
    }

    /// How often the window was told that this message is read.
    pub fn read_events(&self, message_id: &str) -> usize {
        let events = self.events.0.lock().unwrap();
        events
            .iter()
            .filter(|event| event.name == "team.mailboxChanged")
            .filter(|event| event.data["change"] == "read" && event.data["message"]["id"] == message_id)
            .count()
    }
}
