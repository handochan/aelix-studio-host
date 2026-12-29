//! A turn that fails after the agent had its messages is over. The agent may
//! have run commands for them, so another delivery would run those twice. Only
//! a message that the agent certainly never got is delivered again.

#[path = "common/stage.rs"]
mod stage;

use std::slice::from_ref;

use aionui_db::init_database;
use aionui_team::ports::AgentTurnInput;
use stage::*;

const TOLD: &str = "They will not be sent again, because part of the work may be done already.";
const PAUSED: &str = "so it is now paused";

#[tokio::test(flavor = "multi_thread")]
async fn message_of_a_failed_turn_is_not_delivered_again() {
    for slot_id in [LEAD, MEMBER] {
        for input in [AgentTurnInput::Kept, AgentTurnInput::Uncertain] {
            let mut stage = Stage::new().await;
            let (failed, turn) = stage.work_on(slot_id, "run the command").await;
            turn.fail(input);
            stage.wait_until_read(&failed).await;
            stage.expect_quiet(slot_id).await;
            assert_eq!(stage.read_events(&failed), 1, "the window hears of it once");

            // The agent is not stuck. It takes the next message, and only that.
            let next = stage.send(slot_id, "something else").await;
            let content = stage.expect_turn(slot_id, &[&next]).await;
            assert!(!content.contains("run the command"));
            assert_eq!(content.contains(RULES), input == AgentTurnInput::Uncertain);
            stage.expect_quiet(slot_id).await;
            stage.session.stop();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn message_of_a_failed_turn_stays_over_after_a_restart() {
    for slot_id in [LEAD, MEMBER] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host.db");
        let mut stage = Stage::create(init_database(&path).await.unwrap()).await;
        let (failed, turn) = stage.work_on(slot_id, "run the command").await;
        turn.fail(AgentTurnInput::Kept);
        stage.wait_until_read(&failed).await;
        stage.session.stop();
        stage.db.close().await;

        let mut stage = Stage::open(init_database(&path).await.unwrap()).await;
        stage.session.event_loops().notify(slot_id);
        stage.expect_quiet(slot_id).await;
        stage.session.stop();
    }
}

/// The lead hears of it once, and that the teammate can go on.
#[tokio::test(flavor = "multi_thread")]
async fn lead_is_told_once_that_a_turn_failed() {
    let mut stage = Stage::new().await;
    let (_, turn) = stage.work_on(MEMBER, "run the command").await;
    turn.fail(AgentTurnInput::Kept);

    let is_complete = |notices: &str| notices.contains(TOLD) && notices.contains("[idle_notification]: idle");
    let notices = stage.notices_until(is_complete).await;
    assert_eq!(notices.matches(TOLD).count(), 1);
    assert!(notices.contains("Teammate worker-1 had 1 message(s) when its turn failed with an error."));
    assert!(notices.contains("It can take new work.") && !notices.contains(PAUSED));
    stage.expect_quiet(LEAD).await;
    stage.expect_quiet(MEMBER).await;
    stage.session.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn messages_behind_a_failed_turn_go_on() {
    let mut stage = Stage::new().await;
    let (_, turn) = stage.work_on(MEMBER, "run the command").await;
    let waiting = stage.send(MEMBER, "then this").await;
    turn.fail(AgentTurnInput::Kept);
    stage.expect_turn(MEMBER, &[&waiting]).await;
    stage.expect_quiet(MEMBER).await;
    assert!(stage.unread(MEMBER).await.is_empty());
    stage.session.stop();
}

/// A lead can assign the work again and again. A teammate that never succeeds
/// is paused after its third failure, and what waits then is not lost.
#[tokio::test(flavor = "multi_thread")]
async fn three_failed_turns_in_a_row_pause_the_agent() {
    let mut stage = Stage::new().await;
    // A success in between starts the count again.
    for fails in [true, true, false, true, true, true] {
        let (message, turn) = stage.work_on(MEMBER, "try it").await;
        if fails {
            turn.fail(AgentTurnInput::Kept);
        } else {
            turn.complete();
        }
        stage.wait_until_read(&message).await;
    }
    let from_lead = stage.leave_in_mailbox(MEMBER, "try it again").await;
    stage.session.event_loops().notify(MEMBER);
    stage.expect_quiet(MEMBER).await;
    assert_eq!(stage.unread(MEMBER).await, from_ref(&from_lead));

    let notices = stage.notices_until(|notices| notices.contains(PAUSED)).await;
    assert_eq!(notices.matches(TOLD).count(), 5);
    assert_eq!(notices.matches(PAUSED).count(), 1);
    assert!(notices.contains("interrupt it with team_interrupt_agent or the user intervenes"));

    // The user's message resumes it.
    let next = stage.send(MEMBER, "the key is right now").await;
    stage.expect_turn(MEMBER, &[&next]).await;
    stage.expect_turn(MEMBER, &[&from_lead]).await;
    stage.session.stop();
}

/// Aelix refuses a message until it has a model. Nothing has run for it yet.
#[tokio::test(flavor = "multi_thread")]
async fn message_that_the_agent_never_got_is_tried_three_times() {
    let mut stage = Stage::new().await;
    let files = vec!["/tmp/plan.md".to_owned()];
    let sent = stage
        .session
        .send_message_to_agent(MEMBER, "run the command", Some(files.clone()));
    let refused = sent.await.unwrap().message_id;
    for attempt in 1..=3 {
        let mut turn = stage.turn(MEMBER).await;
        assert_eq!(stage.unread(MEMBER).await, from_ref(&refused), "attempt {attempt}");
        assert_eq!(turn.message_ids, from_ref(&refused));
        assert_eq!(turn.files, files);
        assert!(turn.content.contains(RULES), "the agent has none yet");
        turn.run().await;
        turn.fail(AgentTurnInput::Undelivered);
    }
    stage.wait_until_read(&refused).await;
    stage.expect_quiet(MEMBER).await;
    assert_eq!(stage.read_events(&refused), 1);

    let notices = stage
        .notices_until(|notices| notices.contains("after 3 delivery attempts"))
        .await;
    assert!(!notices.contains(TOLD));
    stage.session.stop();
}

/// The database refuses the mark, for example because the disk is full. A turn
/// that has ended is not run again and again because of that.
#[tokio::test(flavor = "multi_thread")]
async fn message_that_cannot_be_marked_read_is_not_delivered_again() {
    for (from_the_start, fails) in [(true, false), (true, true), (false, false), (false, true)] {
        let mut stage = Stage::new().await;
        let refuse_marks = "CREATE TRIGGER refuse_marks BEFORE UPDATE ON mailbox \
                            BEGIN SELECT RAISE(ABORT, 'forced failure'); END";
        if from_the_start {
            sqlx::query(refuse_marks).execute(stage.db.pool()).await.unwrap();
        }
        let (done, turn) = stage.work_on(MEMBER, "run the command").await;
        if !from_the_start {
            sqlx::query(refuse_marks).execute(stage.db.pool()).await.unwrap();
        }
        if fails {
            turn.fail(AgentTurnInput::Kept);
        } else {
            turn.complete();
        }
        stage.expect_quiet(MEMBER).await;
        assert_eq!(stage.read_state(&done).await, if from_the_start { 0 } else { 2 });

        let accept_marks = "DROP TRIGGER refuse_marks";
        sqlx::query(accept_marks).execute(stage.db.pool()).await.unwrap();
        let next = stage.send(MEMBER, "something else").await;
        stage.expect_turn(MEMBER, &[&next]).await;
        stage.wait_until_read(&done).await;
        assert_eq!(stage.read_events(&done), 1);
        stage.session.stop();
    }
}

/// The Host is killed, or the user signs out, in the middle of the work.
/// Nothing is written at that moment. Only what has not begun goes on by itself.
#[tokio::test(flavor = "multi_thread")]
async fn messages_in_work_are_over_when_the_session_is_interrupted() {
    for slot_id in [LEAD, MEMBER] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("host.db");
        let mut stage = Stage::create(init_database(&path).await.unwrap()).await;
        let (working, _turn) = stage.work_on(slot_id, "run the command").await;
        assert_eq!(stage.read_state(&working).await, 2);
        assert_eq!(stage.read_events(&working), 0);
        let waiting = stage.send(slot_id, "then this").await;
        stage.session.stop();
        stage.db.close().await;

        let mut stage = Stage::open(init_database(&path).await.unwrap()).await;
        assert_eq!(stage.read_state(&working).await, 1);
        assert_eq!(stage.read_events(&working), 1);
        stage.session.event_loops().notify(slot_id);
        stage.expect_turn(slot_id, &[&waiting]).await;
        stage.expect_quiet(slot_id).await;
        if slot_id == MEMBER {
            stage.session.event_loops().notify(LEAD);
            let is_told = |notices: &str| notices.contains("[idle_notification]: idle") && notices.contains(TOLD);
            let notices = stage.notices_until(is_told).await;
            let interrupted = "Teammate worker-1 was working on 1 message(s) when the team session was interrupted.";
            assert_eq!(notices.matches(interrupted).count(), 1);
        } else {
            assert!(stage.unread(LEAD).await.is_empty(), "the user sees the lead's own chat");
        }
        stage.session.stop();
        stage.db.close().await;

        // It was settled once and for all.
        let mut stage = Stage::open(init_database(&path).await.unwrap()).await;
        stage.session.event_loops().notify(slot_id);
        stage.expect_quiet(slot_id).await;
        assert_eq!(stage.read_events(&working), 0);
        stage.session.stop();
    }
}

/// The loop had asked for a turn, but the turn had not begun.
#[tokio::test(flavor = "multi_thread")]
async fn message_whose_turn_has_not_begun_goes_on_in_the_next_session() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("host.db");
    let mut stage = Stage::create(init_database(&path).await.unwrap()).await;
    let waiting = stage.send(MEMBER, "run the command").await;
    let _not_begun = stage.turn(MEMBER).await;
    stage.session.stop();
    stage.db.close().await;

    let mut stage = Stage::open(init_database(&path).await.unwrap()).await;
    stage.session.event_loops().notify(MEMBER);
    stage.expect_turn(MEMBER, &[&waiting]).await;
    assert!(stage.unread(LEAD).await.is_empty());
    stage.session.stop();
}

/// The lead gets two rows at once: its member has failed, which belongs to the
/// run, and it is idle, which belongs to none. The user cancels the run. The
/// second row goes back into the queue, but only for a lead that never got it.
#[tokio::test(flavor = "multi_thread")]
async fn work_that_was_put_back_is_not_delivered_twice() {
    for was_delivered in [true, false] {
        let mut stage = Stage::new().await;
        let (_, busy) = stage.work_on(LEAD, "wait for your member").await;
        let (_, turn) = stage.work_on(MEMBER, "run the command").await;
        turn.fail(AgentTurnInput::Kept);
        while stage.unread(LEAD).await.len() < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        busy.complete();
        let mut turn = stage.turn(LEAD).await;
        turn.run().await;
        let [failed, idle] = <[String; 2]>::try_from(turn.message_ids.clone()).unwrap();

        let session = stage.session.clone();
        let run_id = session.team_run_manager().current_active_run_id().unwrap();
        let cancelled = tokio::spawn(async move { session.cancel_run(&run_id, None, None).await });
        stage.cancel().await.accept();
        cancelled.await.unwrap().unwrap();
        assert_eq!(stage.read_state(&failed).await, 1);
        assert_eq!(stage.read_state(&idle).await, 2);

        if was_delivered {
            turn.complete();
            stage.wait_until_read(&idle).await;
        } else {
            turn.fail(AgentTurnInput::Undelivered);
            stage.expect_turn(LEAD, &[&idle]).await;
        }
        stage.expect_quiet(LEAD).await;
        assert_eq!((stage.read_events(&failed), stage.read_events(&idle)), (1, 1));
        stage.session.stop();
    }
}
