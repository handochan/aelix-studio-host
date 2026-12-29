//! The user's Stop in a team: what the stopped agent was working on is done.
//! It is marked read once and never delivered again, neither with the next
//! message nor in a new session.

#[path = "common/stage.rs"]
mod stage;

use std::slice::from_ref;

use aionui_api_types::TeamPauseOutcome;
use aionui_db::init_database;
use aionui_team::ports::{AgentTurnExecutionError, AgentTurnStatus};
use stage::*;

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
