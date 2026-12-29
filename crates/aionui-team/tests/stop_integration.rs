//! The user's Stop in a team: what the stopped agent was working on is done.
//! It is marked read once and never delivered again, neither with the next
//! message nor in a new session.
//!
//! Real SQLite mailbox and real event loops. The test decides when a turn
//! starts, how it ends and when the agent answers the Stop.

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
use aionui_db::{Database, ITeamRepository, SqliteTeamRepository, init_database, init_database_memory};
use aionui_realtime::EventBroadcaster;
use aionui_team::event_loop::AgentLoopContext;
use aionui_team::ports::{
    AgentTurnCancellationPort, AgentTurnExecutionError, AgentTurnExecutionPort, AgentTurnOutcome, AgentTurnRequest,
    AgentTurnSource, AgentTurnStarted, AgentTurnStatus,
};
use aionui_team::service::TeamSessionService;
use aionui_team::types::Team;
use aionui_team::{MailboxMessageType, TeamAgent, TeamError, TeamProjectionMessageStore, TeamSession, TeammateRole};
use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

const TEAM: &str = "team-stop";
const USER: &str = "user-stop";
const LEAD: &str = "lead-1";
const MEMBER: &str = "worker-1";
/// Long enough for a loop that has work: it takes a few milliseconds.
const QUIET: Duration = Duration::from_millis(250);
const PATIENCE: Duration = Duration::from_secs(5);

type TurnEnd = Result<AgentTurnStatus, AgentTurnExecutionError>;

/// The first heading of the rules that come with an agent's first message.
const RULES: &str = "## Team Governance";

/// One turn that the event loop asked for.
struct Turn {
    id: String,
    content: String,
    message_ids: Vec<String>,
    start: Option<oneshot::Sender<()>>,
    started: Option<oneshot::Receiver<()>>,
    /// How the turn ends, and whether the agent then still has its message.
    end: oneshot::Sender<(TurnEnd, bool)>,
}

impl Turn {
    fn begin(&mut self) {
        self.start.take().unwrap().send(()).unwrap();
    }

    async fn has_started(&mut self) {
        let started = self.started.take().unwrap();
        tokio::time::timeout(PATIENCE, started).await.unwrap().unwrap();
    }

    async fn run(&mut self) {
        self.begin();
        self.has_started().await;
    }

    fn end(self, end: TurnEnd) {
        self.end.send((end, true)).unwrap();
    }

    fn complete(self) {
        self.end(Ok(AgentTurnStatus::Completed));
    }

    /// As Aelix ends a turn that is stopped before its first answer.
    fn forget(self) {
        self.end.send((Ok(AgentTurnStatus::Completed), false)).unwrap();
    }
}

/// A cancellation that waits for the agent's answer.
struct Cancel {
    turn_id: String,
    answer: oneshot::Sender<Result<(), AgentTurnExecutionError>>,
}

impl Cancel {
    fn accept(self) {
        self.answer.send(Ok(())).unwrap();
    }

    fn refuse(self) {
        self.answer.send(Err(failed("agent is gone"))).unwrap();
    }
}

fn failed(reason: &str) -> AgentTurnExecutionError {
    AgentTurnExecutionError::Failed { reason: reason.into() }
}

struct Ports {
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
        let (end, kept_input) = end_rx.await.unwrap_or((Ok(AgentTurnStatus::Completed), true));
        Ok(AgentTurnOutcome {
            conversation_id: request.conversation_id,
            turn_id,
            status: end?,
            runtime: None,
            kept_input,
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

struct NoTasks;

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

struct NoProjections;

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
struct Events(Mutex<Vec<WebSocketMessage<Value>>>);

impl EventBroadcaster for Events {
    fn broadcast(&self, event: WebSocketMessage<Value>) {
        self.0.lock().unwrap().push(event);
    }
}

fn agent(slot_id: &str, role: TeammateRole) -> TeamAgent {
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
struct Stage {
    db: Database,
    session: Arc<TeamSession>,
    events: Arc<Events>,
    turns: HashMap<String, mpsc::UnboundedReceiver<Turn>>,
    cancels: mpsc::UnboundedReceiver<Cancel>,
}

impl Stage {
    async fn new() -> Self {
        Self::create(init_database_memory().await.unwrap()).await
    }

    async fn create(db: Database) -> Self {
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

    async fn open(db: Database) -> Self {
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

    async fn send(&self, slot_id: &str, content: &str) -> String {
        let sent = self.session.send_message_to_agent(slot_id, content, None).await;
        sent.unwrap().message_id
    }

    /// A message of the lead that nobody has enqueued, as after a restart.
    async fn leave_in_mailbox(&self, slot_id: &str, content: &str) -> String {
        let mailbox = self.session.mailbox();
        let message = mailbox.write(TEAM, slot_id, LEAD, MailboxMessageType::Message, content, None);
        message.await.unwrap().id
    }

    async fn turn(&mut self, slot_id: &str) -> Turn {
        let turns = self.turns.get_mut(slot_id).unwrap();
        let turn = tokio::time::timeout(PATIENCE, turns.recv()).await;
        turn.unwrap_or_else(|_| panic!("{slot_id} got no turn")).unwrap()
    }

    /// Sends a message and lets the agent begin with it.
    async fn work_on(&mut self, slot_id: &str, content: &str) -> (String, Turn) {
        let message_id = self.send(slot_id, content).await;
        let mut turn = self.turn(slot_id).await;
        assert_eq!(turn.message_ids, from_ref(&message_id));
        turn.run().await;
        (message_id, turn)
    }

    /// Completes the next turn, which must deliver exactly `message_ids`.
    async fn expect_turn(&mut self, slot_id: &str, message_ids: &[&String]) -> String {
        let mut turn = self.turn(slot_id).await;
        assert_eq!(turn.message_ids.iter().collect::<Vec<_>>(), message_ids);
        turn.run().await;
        let content = turn.content.clone();
        turn.complete();
        content
    }

    async fn expect_quiet(&mut self, slot_id: &str) {
        let turns = self.turns.get_mut(slot_id).unwrap();
        if let Ok(turn) = tokio::time::timeout(QUIET, turns.recv()).await {
            panic!("{slot_id} got a turn that nobody asked for: {}", turn.unwrap().content);
        }
    }

    /// Presses Stop. The result comes when the test has answered the cancel.
    fn stop(&self, slot_id: &str) -> JoinHandle<Result<TeamPauseOutcome, TeamError>> {
        let session = self.session.clone();
        let slot_id = slot_id.to_owned();
        tokio::spawn(async move { session.pause_agent(&slot_id, None, Some("user_stop".into())).await })
    }

    async fn cancel(&mut self) -> Cancel {
        let cancel = tokio::time::timeout(PATIENCE, self.cancels.recv()).await;
        cancel.expect("the agent got no cancellation").unwrap()
    }

    /// Stops a running turn as the agent usually takes it.
    async fn stop_running(&mut self, slot_id: &str, turn: Turn) {
        let stop = self.stop(slot_id);
        let cancel = self.cancel().await;
        assert_eq!(cancel.turn_id, turn.id);
        cancel.accept();
        assert_eq!(stop.await.unwrap().unwrap(), TeamPauseOutcome::Stopped);
        turn.complete();
    }

    async fn unread(&self, slot_id: &str) -> Vec<String> {
        let unread = self.session.mailbox().peek_unread(TEAM, slot_id).await.unwrap();
        unread.into_iter().map(|message| message.id).collect()
    }

    async fn wait_until_read(&self, slot_id: &str, message_id: &String) {
        let read = async {
            while self.unread(slot_id).await.contains(message_id) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let read = tokio::time::timeout(PATIENCE, read).await;
        read.expect("the message stays unread");
    }

    /// How often the window was told that this message is read.
    fn read_events(&self, message_id: &str) -> usize {
        let events = self.events.0.lock().unwrap();
        events
            .iter()
            .filter(|event| event.name == "team.mailboxChanged")
            .filter(|event| event.data["change"] == "read" && event.data["message"]["id"] == message_id)
            .count()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stopped_message_is_not_delivered_again_with_the_next_one() {
    for slot_id in [LEAD, MEMBER] {
        let mut stage = Stage::new().await;
        let (stopped, turn) = stage.work_on(slot_id, "run the command").await;

        stage.stop_running(slot_id, turn).await;
        assert!(!stage.unread(slot_id).await.contains(&stopped));
        stage.expect_quiet(slot_id).await;

        let next = stage.send(slot_id, "something else").await;
        let content = stage.expect_turn(slot_id, &[&next]).await;
        assert!(content.contains("something else") && !content.contains("run the command"));
        stage.expect_quiet(slot_id).await;
        assert_eq!(stage.read_events(&stopped), 1, "the window hears of it once");
        stage.session.stop();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stopped_message_stays_done_after_a_restart() {
    for slot_id in [LEAD, MEMBER] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host.db");
        let mut stage = Stage::create(init_database(&path).await.unwrap()).await;
        let (_, turn) = stage.work_on(slot_id, "run the command").await;
        stage.stop_running(slot_id, turn).await;
        stage.session.stop();
        stage.db.close().await;

        let mut stage = Stage::open(init_database(&path).await.unwrap()).await;
        stage.session.event_loops().notify(slot_id);
        let next = stage.send(slot_id, "something else").await;
        stage.expect_turn(slot_id, &[&next]).await;
        stage.expect_quiet(slot_id).await;
        stage.session.stop();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_before_the_turn_starts_ends_the_message_too() {
    let mut stage = Stage::new().await;
    let stopped = stage.send(MEMBER, "run the command").await;
    let mut turn = stage.turn(MEMBER).await;

    assert_eq!(stage.stop(MEMBER).await.unwrap().unwrap(), TeamPauseOutcome::Stopped);
    assert!(stage.unread(MEMBER).await.is_empty());

    // The turn begins all the same, so the agent is stopped now.
    turn.begin();
    let cancel = stage.cancel().await;
    assert_eq!(cancel.turn_id, turn.id);
    cancel.accept();
    turn.has_started().await;
    turn.complete();

    let next = stage.send(MEMBER, "something else").await;
    stage.expect_turn(MEMBER, &[&next]).await;
    stage.expect_quiet(MEMBER).await;
    assert_eq!(stage.read_events(&stopped), 1);
    stage.session.stop();
}

/// The cancelled turn may end in any way and before the agent has answered.
#[tokio::test(flavor = "multi_thread")]
async fn turn_that_ends_during_the_stop_is_not_repeated() {
    let ends: [(TurnEnd, bool); 3] = [
        (Ok(AgentTurnStatus::Completed), true),
        (Ok(AgentTurnStatus::Failed), true),
        // The turn is over, so a refusal no longer matters.
        (Err(failed("connection closed")), false),
    ];
    for (end, is_accepted) in ends {
        let mut stage = Stage::new().await;
        let (stopped, turn) = stage.work_on(MEMBER, "run the command").await;
        let stop = stage.stop(MEMBER);
        let cancel = stage.cancel().await;

        turn.end(end);
        stage.wait_until_read(MEMBER, &stopped).await;
        if is_accepted {
            cancel.accept();
        } else {
            cancel.refuse();
        }
        assert_eq!(stop.await.unwrap().unwrap(), TeamPauseOutcome::Stopped);

        let next = stage.send(MEMBER, "something else").await;
        stage.expect_turn(MEMBER, &[&next]).await;
        stage.expect_quiet(MEMBER).await;
        assert_eq!(stage.read_events(&stopped), 1);
        stage.session.stop();
    }
}

/// The turn ends by itself, and the next message begins before Stop arrives.
#[tokio::test(flavor = "multi_thread")]
async fn stop_of_an_ended_turn_spares_the_next_message() {
    let mut stage = Stage::new().await;
    let (_, turn) = stage.work_on(MEMBER, "a short task").await;
    let ended = turn.id.clone();
    let next = stage.send(MEMBER, "then this").await;
    turn.complete();

    let mut turn = stage.turn(MEMBER).await;
    assert_eq!(turn.message_ids, from_ref(&next));
    let late_stop = stage.session.pause_agent(MEMBER, Some(&ended), None);
    assert_eq!(late_stop.await.unwrap(), TeamPauseOutcome::TurnEnded);
    turn.run().await;
    let late_stop = stage.session.pause_agent(MEMBER, Some(&ended), None);
    assert_eq!(late_stop.await.unwrap(), TeamPauseOutcome::TurnEnded);
    assert_eq!(stage.unread(MEMBER).await, from_ref(&next));
    turn.complete();
    stage.wait_until_read(MEMBER, &next).await;

    // Nothing runs now. The agent is not paused, so it takes what comes.
    let late_stop = stage.session.pause_agent(MEMBER, Some(&ended), None);
    assert_eq!(late_stop.await.unwrap(), TeamPauseOutcome::TurnEnded);
    let from_lead = stage.leave_in_mailbox(MEMBER, "from the lead").await;
    stage.session.event_loops().notify(MEMBER);
    stage.expect_turn(MEMBER, &[&from_lead]).await;

    let (_, turn) = stage.work_on(MEMBER, "run the command").await;
    let (session, turn_id) = (stage.session.clone(), turn.id.clone());
    let stop = tokio::spawn(async move { session.pause_agent(MEMBER, Some(&turn_id), None).await });
    stage.cancel().await.accept();
    assert_eq!(stop.await.unwrap().unwrap(), TeamPauseOutcome::Stopped);
    turn.complete();
    stage.session.stop();
}

/// An agent that has lost its first message gets the rules of the team again,
/// once. One that still has the message does not.
#[tokio::test(flavor = "multi_thread")]
async fn rules_of_the_team_come_again_only_to_an_agent_that_has_lost_them() {
    for slot_id in [LEAD, MEMBER] {
        for is_kept in [false, true] {
            let mut stage = Stage::new().await;
            let (_, turn) = stage.work_on(slot_id, "run the command").await;
            assert_eq!(turn.content.matches(RULES).count(), 1);
            let stop = stage.stop(slot_id);
            stage.cancel().await.accept();
            stop.await.unwrap().unwrap();
            if is_kept {
                turn.complete();
            } else {
                turn.forget();
            }

            let next = stage.send(slot_id, "something else").await;
            let content = stage.expect_turn(slot_id, &[&next]).await;
            assert_eq!(content.matches(RULES).count(), usize::from(!is_kept), "{slot_id}");
            let last = stage.send(slot_id, "and that").await;
            let content = stage.expect_turn(slot_id, &[&last]).await;
            assert_eq!(content.matches(RULES).count(), 0, "{slot_id}");
            stage.session.stop();
        }
    }
}

/// A first start that fails has not brought the rules to the agent either.
#[tokio::test(flavor = "multi_thread")]
async fn rules_of_the_team_come_again_after_a_start_that_failed() {
    let mut stage = Stage::new().await;
    let message = stage.send(MEMBER, "run the command").await;
    let turn = stage.turn(MEMBER).await;
    assert!(turn.content.contains(RULES));
    turn.end(Err(failed("agent did not start")));

    let content = stage.expect_turn(MEMBER, &[&message]).await;
    assert!(content.contains(RULES));
    stage.session.stop();
}

/// One of them is refused. The other one still ends the message for good.
#[tokio::test(flavor = "multi_thread")]
async fn refused_stop_does_not_undo_another_one() {
    for is_first_refused in [true, false] {
        let mut stage = Stage::new().await;
        let (stopped, turn) = stage.work_on(LEAD, "run the command").await;
        let first = stage.stop(LEAD);
        let first_cancel = stage.cancel().await;
        let second = stage.stop(LEAD);
        let second_cancel = stage.cancel().await;
        let (refused, refused_cancel, accepted, accepted_cancel) = if is_first_refused {
            (first, first_cancel, second, second_cancel)
        } else {
            (second, second_cancel, first, first_cancel)
        };

        refused_cancel.refuse();
        assert!(refused.await.unwrap().is_err());
        turn.end(Ok(AgentTurnStatus::Failed));
        stage.wait_until_read(LEAD, &stopped).await;
        accepted_cancel.accept();
        assert_eq!(accepted.await.unwrap().unwrap(), TeamPauseOutcome::Stopped);

        let next = stage.send(LEAD, "something else").await;
        stage.expect_turn(LEAD, &[&next]).await;
        stage.expect_quiet(LEAD).await;
        stage.session.stop();
    }
}

/// Two windows can stop the same agent.
#[tokio::test(flavor = "multi_thread")]
async fn two_stops_at_the_same_time_are_one() {
    let mut stage = Stage::new().await;
    let (stopped, turn) = stage.work_on(LEAD, "run the command").await;
    let session = stage.session.clone();
    let both = tokio::spawn(async move {
        tokio::join!(
            session.pause_agent(LEAD, None, None),
            session.pause_agent(LEAD, None, None)
        )
    });
    let cancels = [stage.cancel().await, stage.cancel().await];
    cancels.into_iter().for_each(Cancel::accept);

    let (first, second) = both.await.unwrap();
    assert_eq!(
        (first.unwrap(), second.unwrap()),
        (TeamPauseOutcome::Stopped, TeamPauseOutcome::Stopped)
    );
    turn.complete();
    stage.expect_quiet(LEAD).await;
    assert_eq!(stage.read_events(&stopped), 1);
    stage.session.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn message_sent_during_the_stop_is_the_only_next_work() {
    let mut stage = Stage::new().await;
    let (stopped, turn) = stage.work_on(MEMBER, "run the command").await;
    let stop = stage.stop(MEMBER);
    let cancel = stage.cancel().await;

    let next = stage.send(MEMBER, "something else").await;
    cancel.accept();
    assert_eq!(stop.await.unwrap().unwrap(), TeamPauseOutcome::Stopped);
    turn.complete();

    stage.expect_turn(MEMBER, &[&next]).await;
    stage.expect_quiet(MEMBER).await;
    assert_eq!(stage.read_events(&stopped), 1);
    stage.session.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn messages_behind_the_stopped_one_wait_for_the_user() {
    let mut stage = Stage::new().await;
    let (_, turn) = stage.work_on(MEMBER, "run the command").await;
    let waiting = stage.send(MEMBER, "then this").await;

    stage.stop_running(MEMBER, turn).await;
    stage.expect_quiet(MEMBER).await;
    assert_eq!(stage.unread(MEMBER).await, from_ref(&waiting));
    // Another Stop finds nothing running and keeps them waiting.
    assert_eq!(
        stage.stop(MEMBER).await.unwrap().unwrap(),
        TeamPauseOutcome::NothingToStop
    );
    stage.expect_quiet(MEMBER).await;

    let next = stage.send(MEMBER, "something else").await;
    stage.expect_turn(MEMBER, &[&waiting, &next]).await;
    stage.expect_quiet(MEMBER).await;
    stage.session.stop();
}

/// A message that was only recovered from the mailbox belongs to no team run.
#[tokio::test(flavor = "multi_thread")]
async fn work_without_a_team_run_can_be_stopped() {
    let mut stage = Stage::new().await;
    let left_over = stage.leave_in_mailbox(MEMBER, "left over").await;
    stage.session.event_loops().notify(MEMBER);
    let mut turn = stage.turn(MEMBER).await;
    assert_eq!(turn.message_ids, from_ref(&left_over));
    turn.run().await;
    assert_eq!(stage.session.team_run_manager().current_active_run_id(), None);
    let error = stage.session.pause_slot_work("ended-run", MEMBER, None, None).await;
    assert_eq!(
        error.unwrap_err().to_string(),
        "Invalid request: team run ended-run is not active"
    );

    stage.stop_running(MEMBER, turn).await;
    assert!(stage.unread(MEMBER).await.is_empty());
    let next = stage.send(MEMBER, "something else").await;
    stage.expect_turn(MEMBER, &[&next]).await;
    stage.expect_quiet(MEMBER).await;
    assert_eq!(stage.read_events(&left_over), 1);
    let error = stage.session.pause_agent("nobody", None, None).await;
    assert_eq!(error.unwrap_err().to_string(), "Agent not found: nobody");
    stage.session.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_child_turn_is_done_and_its_slot_goes_on() {
    let mut stage = Stage::new().await;
    let (stopped, turn) = stage.work_on(MEMBER, "run the command").await;
    let waiting = stage.send(MEMBER, "then this").await;

    let session = stage.session.clone();
    let run_id = session.team_run_manager().current_active_run_id().unwrap();
    let cancelled = tokio::spawn(async move { session.cancel_child_turn(&run_id, MEMBER, None).await });
    stage.cancel().await.accept();
    cancelled.await.unwrap().unwrap();
    turn.complete();

    stage.expect_turn(MEMBER, &[&waiting]).await;
    stage.expect_quiet(MEMBER).await;
    assert!(stage.unread(MEMBER).await.is_empty());
    assert_eq!(stage.read_events(&stopped), 1);
    stage.session.stop();
}

/// The loop does not repeat a stopped start and still finds what waits behind.
#[tokio::test(flavor = "multi_thread")]
async fn child_cancelled_before_a_skipped_start_does_not_hold_up_its_slot() {
    let mut stage = Stage::new().await;
    // In the background lane, so the user's message does not take it along.
    let waiting = stage.leave_in_mailbox(MEMBER, "then this").await;
    let stopped = stage.send(MEMBER, "run the command").await;
    let turn = stage.turn(MEMBER).await;
    assert_eq!(turn.message_ids, from_ref(&stopped));
    let run_id = stage.session.team_run_manager().current_active_run_id().unwrap();

    let cancelled = stage.session.cancel_child_turn(&run_id, MEMBER, None).await;
    cancelled.unwrap();
    turn.end(Err(AgentTurnExecutionError::Skipped {
        reason: "conversation is already running".into(),
    }));

    stage.expect_turn(MEMBER, &[&waiting]).await;
    stage.expect_quiet(MEMBER).await;
    assert!(stage.unread(MEMBER).await.is_empty());
    stage.session.stop();
}

/// The agent goes on after a refused Stop, so its message is still in work.
#[tokio::test(flavor = "multi_thread")]
async fn refused_stop_reports_the_error_and_another_one_can_follow() {
    let mut stage = Stage::new().await;
    let (message, turn) = stage.work_on(MEMBER, "run the command").await;
    let stop = stage.stop(MEMBER);
    stage.cancel().await.refuse();
    let error = stop.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "Invalid request: agent turn failed: agent is gone");
    assert_eq!(stage.unread(MEMBER).await, from_ref(&message));

    stage.stop_running(MEMBER, turn).await;
    assert!(stage.unread(MEMBER).await.is_empty());
    let next = stage.send(MEMBER, "something else").await;
    stage.expect_turn(MEMBER, &[&next]).await;
    stage.expect_quiet(MEMBER).await;
    assert_eq!(stage.read_events(&message), 1);
    stage.session.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_read_mark_neither_blocks_the_slot_nor_repeats_the_message() {
    let mut stage = Stage::new().await;
    let (stopped, turn) = stage.work_on(MEMBER, "run the command").await;
    let refuse_marks = "CREATE TRIGGER refuse_marks BEFORE UPDATE ON mailbox \
                        BEGIN SELECT RAISE(ABORT, 'forced failure'); END";
    sqlx::query(refuse_marks).execute(stage.db.pool()).await.unwrap();

    stage.stop_running(MEMBER, turn).await;
    let next = stage.send(MEMBER, "something else").await;
    let mut turn = stage.turn(MEMBER).await;
    assert_eq!(turn.message_ids, from_ref(&next));
    assert_eq!(stage.unread(MEMBER).await, [stopped.clone(), next]);
    assert_eq!(stage.read_events(&stopped), 0);

    let accept_marks = "DROP TRIGGER refuse_marks";
    sqlx::query(accept_marks).execute(stage.db.pool()).await.unwrap();
    turn.run().await;
    turn.complete();
    stage.wait_until_read(MEMBER, &stopped).await;
    stage.expect_quiet(MEMBER).await;
    assert_eq!(stage.read_events(&stopped), 1);
    stage.session.stop();
}

/// The lead hears that its member was stopped and that it is idle. Its own
/// stopped message does not come back with that, so it hands nothing out again.
#[tokio::test(flavor = "multi_thread")]
async fn lead_gets_the_notice_without_its_own_stopped_message() {
    let mut stage = Stage::new().await;
    let (_, lead_turn) = stage.work_on(LEAD, "let the member do it").await;
    let (_, member_turn) = stage.work_on(MEMBER, "run the command").await;
    stage.stop_running(LEAD, lead_turn).await;
    stage.stop_running(MEMBER, member_turn).await;
    stage.expect_quiet(LEAD).await;

    let mut notices = stage.unread(LEAD).await;
    let next = stage.send(LEAD, "how is it going").await;
    stage.expect_turn(LEAD, &[&next]).await;
    let mut turn = stage.turn(LEAD).await;
    assert_eq!(turn.message_ids.len(), 2);
    assert!(
        turn.content
            .contains("[idle_notification]: user_stop\n  Summary: Interrupted by user\n")
    );
    assert!(turn.content.contains("[idle_notification]: idle\n"));
    notices.sort();
    turn.message_ids.sort();
    assert_eq!(turn.message_ids, notices);
    turn.run().await;
    turn.complete();
    stage.expect_quiet(LEAD).await;
    stage.expect_quiet(MEMBER).await;
    stage.session.stop();
}
